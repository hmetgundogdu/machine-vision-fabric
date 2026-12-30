//! The fleet server's HTTPS API with one simulated PC on localhost: a bundle is rolled out and a
//! setting changed through it, a change made on the PC stays, and a secret value shows nowhere.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use mvf_storage::Digest;
use rustls::pki_types::ServerName;
use rustls::{ClientConnection, StreamOwned};
use serde_json::{Value, json};

struct World {
    dir: PathBuf,
    children: Vec<Child>,
}

impl World {
    fn command(&self, who: &str, args: &[&str]) -> Command {
        let home = self.dir.join(who);
        let mut c = Command::new(env!("CARGO_BIN_EXE_mvf"));
        c.args(args)
            .current_dir(&self.dir)
            .env_remove("MVF_PYTHON")
            .env("MVF_DEPLOY_DIR", home.join("lines"))
            .env("MVF_RUNTIME_DIR", home.join("run"))
            .env("MVF_AGENT_DIR", home.join("agent"))
            .env(
                "MVF_AGENT_NAME",
                format!("mvf-api-{who}-{}", std::process::id()),
            );
        c
    }

    fn ok(&self, who: &str, args: &[&str]) -> String {
        let out = self.command(who, args).output().expect("mvf");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{who}: mvf {args:?}:\n{text}");
        text
    }

    fn spawn(&mut self, who: &str, args: &[&str]) {
        let log = std::fs::File::create(self.dir.join(format!("{who}.log"))).expect("log");
        let child = self
            .command(who, args)
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("spawn");
        self.children.push(child);
    }
}

impl Drop for World {
    fn drop(&mut self) {
        for child in &mut self.children {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = self.command("pc-1", &["agent", "stop", "--all"]).output();
    }
}

/// One call with the certificate of `who`: the status and the body.
struct Api {
    pki: PathBuf,
    port: u16,
}

impl Api {
    fn call(&self, who: &str, method: &str, path: &str, kind: &str, body: &[u8]) -> (u16, String) {
        let clients = self.pki.join("clients");
        let tls = mvf_remote::tls::client(
            &self.pki.join("ca.pem"),
            &clients.join(format!("{who}.pem")),
            &clients.join(format!("{who}.key")),
        )
        .expect("tls");
        let name = ServerName::try_from("localhost").expect("name");
        let connection = ClientConnection::new(tls, name).expect("connection");
        let tcp = TcpStream::connect(("127.0.0.1", self.port)).expect("connect");
        let mut stream = StreamOwned::new(connection, tcp);
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: {kind}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .expect("head");
        stream.write_all(body).expect("body");
        let mut reader = BufReader::new(stream);
        let mut line = String::new();
        reader.read_line(&mut line).expect("status");
        let status = line.split(' ').nth(1).and_then(|s| s.parse().ok());
        let mut length = 0;
        loop {
            line.clear();
            reader.read_line(&mut line).expect("header");
            if line.trim().is_empty() {
                break;
            }
            if let Some(n) = line.strip_prefix("Content-Length: ") {
                length = n.trim().parse().expect("length");
            }
        }
        let mut body = vec![0; length];
        reader.read_exact(&mut body).expect("body");
        (
            status.expect("status"),
            String::from_utf8(body).expect("utf-8"),
        )
    }

    fn get(&self, path: &str) -> (u16, Value) {
        let (status, body) = self.call("operator", "GET", path, "application/json", b"");
        (status, serde_json::from_str(&body).expect("JSON"))
    }

    fn post(&self, who: &str, path: &str, body: &Value) -> (u16, Value) {
        let body = body.to_string();
        let (status, body) = self.call(who, "POST", path, "application/json", body.as_bytes());
        (status, serde_json::from_str(&body).expect("JSON"))
    }
}

const LINE: &str = "/v1/devices/pc-1/lines/seen";

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(120);
    while !done() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// Whether `number` stands in `text` as a number of its own.
fn has_number(text: &str, number: &str) -> bool {
    text.match_indices(number).any(|(at, _)| {
        let digit = |c: Option<char>| c.is_some_and(|c| c.is_ascii_hexdigit());
        !digit(text[..at].chars().next_back()) && !digit(text[at + number.len()..].chars().next())
    })
}

fn files(dir: &Path, names: &[&str], found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            files(&path, names, found);
        } else if path
            .file_name()
            .is_some_and(|f| names.iter().any(|n| f == *n))
        {
            found.push(path);
        }
    }
}

fn port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port()
}

#[test]
fn a_pc_is_managed_through_the_https_api() {
    let dir = std::env::temp_dir().join(format!("mvf-api-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let source = dir.join("source");
    std::fs::create_dir_all(&source).expect("dir");
    std::fs::write(
        source.join("mvf.yaml"),
        "name: seen\nversion: 1.0.0\nnodes:\n  cam: { builtin: synthetic-source, config: { width: 8, height: 8, intervalMs: 100 } }\n  sink: { builtin: record }\nflow:\n  - cam -> sink\n",
    )
    .expect("yaml");
    let mut world = World {
        dir: dir.clone(),
        children: Vec::new(),
    };
    let (tcp, https) = (port(), port());
    world.ok("admin", &["fleet", "init", "fleet", "--name", "localhost"]);
    for role in ["operator", "observer"] {
        world.ok("admin", &["fleet", "user", "fleet", role, "--role", role]);
    }
    world.ok("admin", &["fleet", "enrol", "fleet", "pc-1"]);
    let lines = dir.join("pc-1").join("lines");
    std::fs::create_dir_all(&lines).expect("dir");
    let settings = json!({"device": "pc-1", "server": format!("localhost:{tcp}"),
        "serverPki": dir.join("fleet/pki"), "allowUnsignedFromNetwork": true});
    std::fs::write(lines.join("agent.json"), settings.to_string()).expect("settings");
    let (listen, api) = (format!("127.0.0.1:{tcp}"), format!("127.0.0.1:{https}"));
    world.spawn(
        "admin",
        &[
            "fleet", "serve", "fleet", "--listen", &listen, "--api", &api,
        ],
    );
    world.spawn("pc-1", &["agent", "run"]);
    let api = Api {
        pki: dir.join("fleet/pki"),
        port: https,
    };
    until("the API listens", || {
        TcpStream::connect(("127.0.0.1", https)).is_ok()
    });

    // A bundle goes up in parts and is rolled out.
    let bundle = dir.join("seen.mvf").display().to_string();
    world.ok(
        "admin",
        &["bundle", source.to_str().expect("path"), "--out", &bundle],
    );
    let bytes = std::fs::read(&bundle).expect("bundle");
    let digest = Digest::of(&bytes).to_string();
    let (first, rest) = bytes.split_at(bytes.len() / 2);
    for (offset, part) in [(0, first), (first.len(), rest)] {
        let path = format!("/v1/bundles/{digest}?offset={offset}");
        let (status, body) = api.call("operator", "PUT", &path, "application/octet-stream", part);
        assert_eq!(status, 200, "{body}");
    }
    let rollout = json!({"bundle": digest, "devices": ["pc-1"]});
    let (status, body) = api.post("observer", "/v1/rollouts", &rollout);
    assert_eq!(status, 403, "{body}");
    until("the PC has reported", || {
        api.get("/v1/devices/pc-1").1["features"][0] == "set"
    });
    let (status, body) = api.post("operator", "/v1/rollouts", &rollout);
    assert_eq!(status, 202, "{body}");
    let line = || api.get(LINE).1;
    until("the line runs", || line()["reported"]["state"] == "running");

    // A PC's certificate reads nothing, and a web page's kind of request is not taken.
    let (status, _) = api.call("pc-1", "GET", "/v1/devices", "", b"");
    assert_eq!(status, 403);
    let (status, _) = api.call(
        "operator",
        "POST",
        &format!("{LINE}/stop"),
        "text/plain",
        b"",
    );
    assert_eq!(status, 415);
    let (status, document) = api.get("/v1/openapi.json");
    assert_eq!((status, &document["openapi"]), (200, &json!("3.1.0")));
    let (status, _) = api.get("/v1/devices/pc-9");
    assert_eq!(status, 404);

    let config = |world: &World| -> Value {
        let text = world.ok("pc-1", &["agent", "config", "get", "seen"]);
        serde_json::from_str(&text).expect("config")
    };
    let settings = format!("{LINE}/settings");
    let change = |value: u64, based_on: u64| json!({"field": "cam.intervalMs", "value": value, "basedOn": based_on});
    let (status, asked) = api.post("operator", &settings, &change(60, 0));
    assert_eq!(status, 202, "{asked}");
    until("the setting is applied", || {
        line()["lastSetting"]["id"] == asked["id"]
    });
    assert_eq!(line()["lastSetting"]["ok"], true, "{}", line());
    let now = config(&world);
    assert_eq!(now["nodes"]["cam"]["config"]["intervalMs"], 60);
    assert_eq!(now["history"][0]["who"], "fleet:operator");

    until("the new version is reported", || {
        line()["reported"]["configVersion"] == 1
    });
    let (status, body) = api.post("operator", &settings, &change(61, 0));
    assert_eq!(status, 409, "{body}");

    // Changed on the PC: a request made before that was known does not overwrite it.
    world.ok(
        "pc-1",
        &["agent", "config", "set", "seen", "cam.intervalMs", "70"],
    );
    let (status, asked) = api.post("operator", &settings, &change(80, 1));
    if status == 202 {
        until("the PC refuses it", || {
            line()["lastSetting"]["id"] == asked["id"]
        });
        assert!(
            line()["lastSetting"]["error"]
                .as_str()
                .is_some_and(|e| e.starts_with("conflict")),
            "{}",
            line()
        );
    } else {
        assert_eq!(status, 409, "{asked}");
    }
    assert_eq!(config(&world)["nodes"]["cam"]["config"]["intervalMs"], 70);

    // A secret value is applied and shows nowhere afterwards.
    until("version 2 is reported", || {
        line()["reported"]["configVersion"] == 2
    });
    let secret = json!({"field": "cam.intervalMs", "value": 31337, "basedOn": 2, "secret": true});
    let (status, asked) = api.post("operator", &settings, &secret);
    assert_eq!(status, 202, "{asked}");
    let (_, pending) = api.get(LINE);
    assert!(!has_number(&pending.to_string(), "31337"), "{pending}");
    until("the secret is applied", || {
        line()["lastSetting"]["id"] == asked["id"]
    });
    assert_eq!(line()["lastSetting"]["ok"], true, "{}", line());
    let (_, all) = api.get("/v1/devices");
    assert!(!has_number(&all.to_string(), "31337"), "{all}");
    let shown = world.ok("pc-1", &["agent", "config", "get", "seen"]);
    assert!(!has_number(&shown, "31337"), "{shown}");
    let mut written = Vec::new();
    let logs = [
        "fleet.json",
        "audit.jsonl",
        "admin.log",
        "pc-1.log",
        "line.log",
    ];
    files(&dir, &logs, &mut written);
    assert!(written.len() >= 4, "{written:?}");
    for file in written {
        let text = String::from_utf8_lossy(&std::fs::read(&file).expect("log")).into_owned();
        assert!(!has_number(&text, "31337"), "{}: {text}", file.display());
    }

    // The command line does the same, and start and stop leave the settings alone.
    let server = format!("localhost:{tcp}");
    let ask = |args: &[&str]| {
        let mut args = args.to_vec();
        args.extend(["--server", &server, "--pki", "fleet/pki"]);
        world.ok("admin", &args)
    };
    until("version 3 is reported", || {
        line()["reported"]["configVersion"] == 3
    });
    let text = ask(&[
        "fleet",
        "set",
        "pc-1",
        "seen",
        "cam.intervalMs",
        "90",
        "--based-on",
        "3",
    ]);
    assert!(text.contains("asked"), "{text}");
    until("set from the command line", || {
        line()["reported"]["configVersion"] == 4
    });
    let (status, body) = api.post("operator", &format!("{LINE}/stop"), &json!({}));
    assert_eq!(status, 202, "{body}");
    until("stopped", || line()["reported"]["state"] == "stopped");
    ask(&["fleet", "start", "pc-1", "seen"]);
    until("started", || line()["reported"]["state"] == "running");
    assert_eq!(line()["reported"]["configVersion"], 4);

    // A revoked certificate is refused at once.
    world.ok("admin", &["fleet", "revoke", "fleet", "observer"]);
    let (status, _) = api.call("observer", "GET", "/v1/devices", "", b"");
    assert_eq!(status, 401);
    drop(world);
    let _ = std::fs::remove_dir_all(dir);
}
