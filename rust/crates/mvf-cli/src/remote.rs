//! The one door to a PC: mutual TLS 1.3, one address for every line. A request is the same JSON as
//! on the local endpoint; the certificate says who asks and with which role.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant};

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
/// Connections the endpoint serves at a time; more are closed at once.
const MAX_CONNECTIONS: usize = 128;
/// The longest a caller may take to show its certificate.
pub const HANDSHAKE: Duration = Duration::from_secs(10);
/// How often a running `watch` looks at the access list again.
const RECHECK: Duration = Duration::from_secs(5);
/// A certificate with this many days left or fewer is warned about.
const WARN_DAYS: i64 = 30;

/// One of a server's connections; dropping it frees the place.
pub struct Slot(Arc<AtomicUsize>);

/// Connections one address may hold at once: a PC needs a few, a person fewer.
pub const PER_SOURCE: usize = 64;

/// How many connections each address holds.
#[derive(Clone, Default)]
pub struct Sources(Arc<Mutex<std::collections::HashMap<IpAddr, usize>>>);

/// One of an address's connections, given back when dropped.
pub struct Source(Sources, IpAddr);

impl Sources {
    pub fn take(&self, from: IpAddr) -> Option<Source> {
        let mut held = self.0.lock().ok()?;
        let n = held.entry(from).or_insert(0);
        (*n < PER_SOURCE).then(|| {
            *n += 1;
            Source(self.clone(), from)
        })
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        if let Ok(mut held) = self.0.0.lock()
            && let Some(n) = held.get_mut(&self.1)
        {
            *n -= 1;
            if *n == 0 {
                held.remove(&self.1);
            }
        }
    }
}

impl Slot {
    /// A place among `open`, unless `max` are taken.
    pub fn take(open: &Arc<AtomicUsize>, max: usize) -> Option<Self> {
        open.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
            (n < max).then_some(n + 1)
        })
        .ok()
        .map(|_| Self(open.clone()))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Completes the TLS handshake within `within`, however slowly the other end sends. The caller sets
/// the read timeout it wants afterwards.
pub fn handshake(
    connection: &mut ServerConnection,
    tcp: &mut TcpStream,
    within: Duration,
) -> std::io::Result<()> {
    let deadline = Instant::now() + within;
    tcp.set_read_timeout(Some(within))?;
    while connection.is_handshaking() || connection.wants_write() {
        if Instant::now() >= deadline {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        if connection.wants_write() {
            connection.write_tls(tcp)?;
        } else if connection.read_tls(tcp)? == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        } else if let Err(e) = connection.process_new_packets() {
            // The alert that says why.
            let _ = connection.write_tls(tcp);
            return Err(std::io::Error::other(e));
        }
    }
    Ok(())
}

/// The days left of a certificate that ends at `until` (seconds since the epoch), as `status`
/// shows them.
pub fn certificate_left(what: &str, until: i64) -> String {
    let seconds = until - i64::try_from(super::line::now_ms() / 1000).unwrap_or(i64::MAX);
    if seconds <= 0 {
        return format!("certificate {what}: EXPIRED - renew it (`mvf agent pki`)");
    }
    let days = seconds / 86_400;
    let warning = if days <= WARN_DAYS {
        " - WARNING: renew it soon (`mvf agent pki`)"
    } else {
        ""
    };
    format!("certificate {what}: {days} days left{warning}")
}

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
            | "version"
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
        // A node may log what it sees: like a watched line's data, not for observers.
        if op == "logs" && role < Role::Previewer {
            self.audit
                .record(json!({"event": "refused", "who": who, "op": op}));
            return json!({"ok": false, "text": "`logs` needs the previewer role"});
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
        // A bundle from the network is code for this PC: its own list of signers decides.
        let refused = (op == "add")
            .then(agent::network_trust)
            .and_then(Result::err);
        let reply = match refused {
            Some(why) => json!({"ok": false, "text": why}),
            None => agent::answer(request),
        };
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

    /// Copies the records of a running line (`protocol/egress-v2.md`) to the caller. What a node
    /// produced goes only to a previewer or an operator: an observer sees that it ran.
    fn watch(
        &self,
        name: &str,
        mut role: Role,
        out: &mut StreamOwned<ServerConnection, TcpStream>,
    ) -> std::io::Result<()> {
        let endpoint = super::line::Line::installed(name)
            .ok()
            .and_then(|l| l.endpoint());
        let stream = endpoint
            .ok_or_else(|| std::io::Error::other("not running"))
            .and_then(|e| Client::connect(&e, "mvf-watch")?.egress());
        let records = match stream {
            Err(e) => return send(out, &json!({"ok": false, "text": format!("{name}: {e}")})),
            Ok(records) => records,
        };
        send(out, &json!({"ok": true, "text": "watching"}))?;
        let mut checked = Instant::now();
        for record in records {
            let mut record = record?;
            // A revoked certificate or a lowered role counts for a stream that already runs.
            if checked.elapsed() >= RECHECK {
                let Ok((_, now)) = self.admit(&out.conn) else {
                    break;
                };
                role = now;
                checked = Instant::now();
            }
            if role < Role::Previewer {
                record = record.without_payload();
            }
            out.write_all(record.framed())?;
            out.flush()?;
        }
        Ok(())
    }

    fn serve(&self, tls: Arc<rustls::ServerConfig>, mut tcp: TcpStream) -> std::io::Result<()> {
        tcp.set_write_timeout(Some(Duration::from_secs(10)))?;
        let mut connection = ServerConnection::new(tls).map_err(std::io::Error::other)?;
        handshake(&mut connection, &mut tcp, HANDSHAKE)?;
        tcp.set_read_timeout(Some(IDLE))?;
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
                self.audit
                    .record(json!({"event": "watch", "who": who, "name": name}));
                return self.watch(name, role, stream.get_mut());
            }
            let reply = self.handle(&who, role, request);
            send(stream.get_mut(), &reply)?;
        }
        Ok(())
    }
}

/// Renews the certificate of this endpoint before it ends, if the CA key is on this PC; else says
/// that it ends. A renewed file copied there is picked up without a restart either way.
fn keep_renewed(pki: PathBuf) {
    std::thread::spawn(move || {
        loop {
            match mvf_remote::renew::server(&pki) {
                Ok(false) => {}
                Ok(true) => eprintln!("mvf-agent: the certificate of the endpoint was renewed"),
                Err(e) => eprintln!("mvf-agent: {e}"),
            }
            std::thread::sleep(Duration::from_secs(60 * 60));
        }
    });
}

/// Listens on `address` with the certificates of `pki` for as long as the process runs.
pub fn serve(address: &str, pki: &Path) -> Result<(), String> {
    let tls =
        mvf_remote::renew::Reloading::new(pki).map_err(|e| format!("{}: {e}", pki.display()))?;
    keep_renewed(pki.to_path_buf());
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
    let open = Arc::new(AtomicUsize::new(0));
    let sources = Sources::default();
    for tcp in listener.incoming() {
        let Ok(tcp) = tcp else { continue };
        let Ok(from) = tcp.peer_addr() else { continue };
        let Some(source) = sources.take(from.ip()) else {
            continue;
        };
        let Some(slot) = Slot::take(&open, MAX_CONNECTIONS) else {
            continue;
        };
        let (server, tls) = (server.clone(), tls.get());
        std::thread::spawn(move || {
            let _slot = (slot, source);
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
        if let Ok(until) = mvf_remote::pki::expires(&clients.join(format!("{name}.pem")))
            && until - i64::try_from(super::line::now_ms() / 1000).unwrap_or(0)
                <= WARN_DAYS * 86_400
        {
            static WARNED: Once = Once::new();
            WARNED.call_once(|| eprintln!("{}", certificate_left(name, until)));
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_address_holds_only_its_share_of_connections() {
        let sources = Sources::default();
        let one: IpAddr = "192.0.2.1".parse().expect("ip");
        let held: Vec<_> = (0..PER_SOURCE).filter_map(|_| sources.take(one)).collect();
        assert_eq!(held.len(), PER_SOURCE);
        assert!(sources.take(one).is_none());
        assert!(sources.take("192.0.2.2".parse().expect("ip")).is_some());
        drop(held);
        assert!(sources.take(one).is_some());
    }

    #[test]
    fn connections_are_counted_and_freed() {
        let open = Arc::new(AtomicUsize::new(0));
        let first = Slot::take(&open, 2).expect("first");
        let _second = Slot::take(&open, 2).expect("second");
        assert!(Slot::take(&open, 2).is_none());
        drop(first);
        assert!(Slot::take(&open, 2).is_some());
    }

    #[test]
    fn a_silent_caller_does_not_hold_a_connection() {
        let dir = std::env::temp_dir().join(format!("mvf-handshake-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        pki::init(&dir, &["localhost".into()]).expect("pki");
        let tls = mvf_remote::tls::server(
            &dir.join("ca.pem"),
            &dir.join("server.pem"),
            &dir.join("server.key"),
        )
        .expect("tls");
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let _caller = TcpStream::connect(listener.local_addr().expect("addr")).expect("connect");
        let (mut tcp, _) = listener.accept().expect("accept");
        let mut connection = ServerConnection::new(tls).expect("connection");
        let started = Instant::now();
        assert!(handshake(&mut connection, &mut tcp, Duration::from_millis(300)).is_err());
        assert!(started.elapsed() < Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_certificate_close_to_its_end_is_warned_about() {
        let now = i64::try_from(super::super::line::now_ms() / 1000).expect("time");
        let far = certificate_left("pc", now + 200 * 86_400 + 60);
        assert_eq!(far, "certificate pc: 200 days left");
        assert!(certificate_left("pc", now + 3 * 86_400 + 60).contains("WARNING"));
        assert!(certificate_left("pc", now - 1).contains("EXPIRED"));
    }
}
