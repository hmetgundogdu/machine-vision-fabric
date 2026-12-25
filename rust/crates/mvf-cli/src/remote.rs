//! The one door to a PC: mutual TLS 1.3, one address for every line. A request is the same JSON as
//! on the local endpoint; the certificate says who asks and with which role.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mvf_management::{Audit, Client, Role};
use mvf_remote::{AccessList, pki};
use rustls::pki_types::ServerName;
use rustls::{ClientConnection, ServerConnection, StreamOwned};
use serde_json::{Value, json};

use super::agent;

/// The default port of the remote endpoint.
pub const PORT: u16 = 7443;
const MAX_LINE: u64 = 8 * 1024 * 1024;
const IDLE: Duration = Duration::from_secs(300);
/// Installing and switching versions answers only when done, which on a slow PC takes long.
const LONG: Duration = Duration::from_secs(2 * 60 * 60);
/// Replies kept so that a repeated command is answered, not run again.
const REMEMBERED: usize = 256;

/// What an observer may ask; everything else needs an operator.
fn read_only(op: &str) -> bool {
    matches!(
        op,
        "status"
            | "logs"
            | "metrics"
            | "resources"
            | "config-get"
            | "uploaded"
            | "watch"
            | "have"
            | "progress"
    )
}

#[derive(Default)]
struct Seen(Vec<(String, Value)>);

struct Server {
    pki: PathBuf,
    audit: Audit,
    seen: Mutex<Seen>,
}

fn line_of(reader: &mut impl BufRead) -> std::io::Result<Option<Value>> {
    let mut line = String::new();
    if reader.by_ref().take(MAX_LINE).read_line(&mut line)? == 0 {
        return Ok(None);
    }
    serde_json::from_str(&line)
        .map(Some)
        .map_err(std::io::Error::other)
}

fn send(writer: &mut impl Write, value: &Value) -> std::io::Result<()> {
    writer.write_all(format!("{value}\n").as_bytes())?;
    writer.flush()
}

impl Server {
    /// Who the certificate is, if the access list (read for every request) admits it.
    fn admit(&self, tls: &ServerConnection) -> Result<(String, Role), String> {
        let certificate = tls
            .peer_certificates()
            .and_then(|c| c.first())
            .ok_or("no client certificate")?;
        let list = AccessList::load(&self.pki.join("access.json")).map_err(|e| e.to_string())?;
        list.admit(&pki::fingerprint(certificate))
            .map_err(|refusal| format!("this certificate is refused: {refusal:?}"))
    }

    fn handle(&self, who: &str, role: Role, mut request: Value) -> Value {
        let op = request["op"].as_str().unwrap_or_default().to_string();
        let writes = !read_only(&op);
        if writes && role < Role::Operator {
            self.audit
                .record(json!({"event": "refused", "who": who, "op": op}));
            return json!({"ok": false, "text": format!("`{op}` needs the operator role")});
        }
        // Idempotent: the same id from the same caller gets the same reply.
        let id = request
            .as_object_mut()
            .and_then(|o| o.remove("id-once"))
            .and_then(|v| v.as_str().map(|s| format!("{who}/{s}")));
        if let Some(id) = &id
            && let Ok(seen) = self.seen.lock()
            && let Some((_, reply)) = seen.0.iter().find(|(k, _)| k == id)
        {
            return reply.clone();
        }
        // The caller's name is what the line's history records, whatever the request says.
        if request.get("who").is_some() {
            request["who"] = json!(who);
        }
        let reply = agent::answer(request);
        if writes && op != "upload" {
            let mut record = json!({"event": "command", "who": who, "role": role.as_str(), "op": op, "ok": reply["ok"]});
            if reply["ok"] != true {
                record["error"] = json!(
                    reply["text"]
                        .as_str()
                        .map(|t| { t.chars().take(500).collect::<String>() })
                );
            }
            self.audit.record(record);
        }
        if let Some(id) = id
            && let Ok(mut seen) = self.seen.lock()
        {
            seen.0.push((id, reply.clone()));
            if seen.0.len() > REMEMBERED {
                seen.0.remove(0);
            }
        }
        reply
    }

    fn serve(&self, tls: Arc<rustls::ServerConfig>, tcp: TcpStream) -> std::io::Result<()> {
        tcp.set_read_timeout(Some(IDLE))?;
        tcp.set_write_timeout(Some(Duration::from_secs(10)))?;
        let connection = ServerConnection::new(tls).map_err(std::io::Error::other)?;
        let mut stream = BufReader::new(StreamOwned::new(connection, tcp));
        while let Some(request) = line_of(&mut stream)? {
            let (who, role) = match self.admit(&stream.get_ref().conn) {
                Ok(admitted) => admitted,
                Err(why) => {
                    self.audit
                        .record(json!({"event": "connection-refused", "reason": why}));
                    return send(stream.get_mut(), &json!({"ok": false, "text": why}));
                }
            };
            // A live view turns the connection into the line's egress stream.
            if request["op"] == "watch" {
                let name = request["name"].as_str().unwrap_or_default();
                return watch(name, stream.get_mut());
            }
            let reply = self.handle(&who, role, request);
            send(stream.get_mut(), &reply)?;
        }
        Ok(())
    }
}

/// Copies the records of a running line (`protocol/egress-v2.md`) to the caller.
fn watch(name: &str, out: &mut impl Write) -> std::io::Result<()> {
    let endpoint = super::line::Line::installed(name)
        .ok()
        .and_then(|l| l.endpoint());
    let stream = endpoint
        .ok_or_else(|| std::io::Error::other("not running"))
        .and_then(|e| Client::connect(&e, "mvf-watch")?.egress());
    match stream {
        Err(e) => send(out, &json!({"ok": false, "text": format!("{name}: {e}")})),
        Ok(records) => {
            send(out, &json!({"ok": true, "text": "watching"}))?;
            for record in records {
                out.write_all(record?.framed())?;
                out.flush()?;
            }
            Ok(())
        }
    }
}

/// Listens on `address` with the certificates of `pki` for as long as the process runs.
pub fn serve(address: &str, pki: &Path) -> Result<(), String> {
    let tls = mvf_remote::tls::server(
        &pki.join("ca.pem"),
        &pki.join("server.pem"),
        &pki.join("server.key"),
    )
    .map_err(|e| format!("{}: {e}", pki.display()))?;
    let server = Arc::new(Server {
        pki: pki.to_path_buf(),
        audit: Audit::open(&super::line::root().join("audit.jsonl")).map_err(|e| e.to_string())?,
        seen: Mutex::default(),
    });
    let listener = TcpListener::bind(address).map_err(|e| format!("{address}: {e}"))?;
    eprintln!(
        "mvf-agent: remote endpoint on {}",
        listener.local_addr().map_err(|e| e.to_string())?
    );
    for tcp in listener.incoming() {
        let Ok(tcp) = tcp else { continue };
        let (server, tls) = (server.clone(), tls.clone());
        std::thread::spawn(move || {
            let _ = server.serve(tls, tcp);
        });
    }
    Ok(())
}

/// A connection to another PC's agent.
pub struct Remote {
    stream: Mutex<BufReader<StreamOwned<ClientConnection, TcpStream>>>,
}

impl Remote {
    /// Connects to `host[:port]` with the client certificate `name` of `pki`.
    pub fn connect(host: &str, pki: &Path, name: &str) -> Result<Self, String> {
        let address = if host
            .rsplit_once(':')
            .is_some_and(|(_, p)| p.parse::<u16>().is_ok())
        {
            host.to_string()
        } else {
            format!("{host}:{PORT}")
        };
        let server = address
            .rsplit_once(':')
            .map(|(h, _)| h.trim_matches(['[', ']']).to_string())
            .unwrap_or_default();
        let clients = pki.join("clients");
        let tls = mvf_remote::tls::client(
            &pki.join("ca.pem"),
            &clients.join(format!("{name}.pem")),
            &clients.join(format!("{name}.key")),
        )
        .map_err(|e| format!("{}: {e}", pki.display()))?;
        let server = ServerName::try_from(server).map_err(|e| format!("{host}: {e}"))?;
        let failed = |e: &dyn std::fmt::Display| format!("{address}: {e}");
        let tcp = TcpStream::connect(&address).map_err(|e| failed(&e))?;
        tcp.set_read_timeout(Some(IDLE)).map_err(|e| failed(&e))?;
        let connection = ClientConnection::new(tls, server).map_err(|e| failed(&e))?;
        Ok(Self {
            stream: Mutex::new(BufReader::new(StreamOwned::new(connection, tcp))),
        })
    }

    pub fn call(&self, request: &Value) -> Result<Value, String> {
        let mut stream = self.stream.lock().map_err(|e| e.to_string())?;
        let long = matches!(
            request["op"].as_str(),
            Some(
                "add"
                    | "rollback"
                    | "activate"
                    | "config-set"
                    | "config-revert"
                    | "start"
                    | "delta"
            )
        );
        stream
            .get_ref()
            .sock
            .set_read_timeout(Some(if long { LONG } else { IDLE }))
            .map_err(|e| e.to_string())?;
        send(stream.get_mut(), request).map_err(|e| e.to_string())?;
        line_of(&mut *stream)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "the agent closed the connection".into())
    }

    /// Asks for the live view and copies its records to `out` until the line ends.
    pub fn watch(&self, name: &str, out: &mut impl Write) -> Result<(), String> {
        let reply = self.call(&json!({"op": "watch", "name": name}))?;
        if reply["ok"] != true {
            return Err(reply["text"].as_str().unwrap_or("refused").to_string());
        }
        let mut stream = self.stream.lock().map_err(|e| e.to_string())?;
        std::io::copy(&mut *stream, out)
            .map(|_| ())
            .map_err(|e| e.to_string())
    }
}
