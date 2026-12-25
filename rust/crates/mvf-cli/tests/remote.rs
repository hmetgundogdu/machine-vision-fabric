//! The agent from another machine's side: roles, revocation, config change and revert, a failed
//! update, and collected results reaching S3 once. Everything runs on localhost.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

struct Pc {
    dir: PathBuf,
    name: String,
    agent: Option<Child>,
}

impl Pc {
    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mvf"));
        c.args(args)
            .current_dir(&self.dir)
            .env_remove("MVF_PYTHON")
            .env("MVF_DEPLOY_DIR", self.dir.join("lines"))
            .env("MVF_RUNTIME_DIR", self.dir.join("run"))
            .env("MVF_AGENT_DIR", self.dir.join("agent"))
            .env("MVF_AGENT_NAME", &self.name);
        c
    }

    fn run(&self, args: &[&str]) -> (bool, String) {
        let out = self.command(args).output().expect("mvf");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (out.status.success(), text)
    }

    fn ok(&self, args: &[&str]) -> String {
        let (ok, text) = self.run(args);
        assert!(ok, "mvf {args:?}:\n{text}");
        text
    }
}

impl Drop for Pc {
    fn drop(&mut self) {
        if self.dir.is_dir() {
            let _ = self.command(&["agent", "stop", "--all"]).output();
        }
        if let Some(mut agent) = self.agent.take() {
            let _ = agent.kill();
            let _ = agent.wait();
        }
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port()
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(90);
    while !done() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// Accepts signed PUTs and remembers the object keys.
fn fake_s3(seen: std::sync::Arc<std::sync::Mutex<Vec<String>>>) -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream);
            let (mut first, mut length, mut signed) = (String::new(), 0usize, false);
            reader.read_line(&mut first).expect("request");
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).expect("header");
                let header = header.to_ascii_lowercase();
                if let Some(v) = header.strip_prefix("content-length:") {
                    length = v.trim().parse().expect("length");
                }
                signed |= header.starts_with("authorization: aws4-hmac-sha256");
                if header.starts_with("expect:") {
                    let _ = reader.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
                }
                if header == "\r\n" {
                    break;
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).expect("body");
            if signed && let Some(path) = first.split_whitespace().nth(1) {
                seen.lock().expect("lock").push(path.to_string());
            }
            let _ = reader
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
    });
    port
}

fn bundle(pc: &Pc, name: &str, version: &str, extra: &str) -> String {
    let source = pc.dir.join(format!("src-{name}-{version}"));
    std::fs::create_dir_all(&source).expect("dir");
    let wired = if extra.is_empty() {
        ""
    } else {
        "  - cam -> bad\n"
    };
    std::fs::write(
        source.join("mvf.yaml"),
        format!("name: {name}\nversion: {version}\nnodes:\n  cam: {{ builtin: synthetic-source, config: {{ frames: 1000000, intervalMs: 20 }} }}\n  sink: {{ builtin: record }}\n{extra}flow:\n  - cam -> sink\n{wired}"),
    )
    .expect("yaml");
    std::fs::write(source.join("model.bin"), vec![7u8; 200_000]).expect("model");
    let file = pc
        .dir
        .join(format!("{name}-{version}.mvf"))
        .display()
        .to_string();
    pc.ok(&["bundle", source.to_str().expect("path"), "--out", &file]);
    file
}

#[test]
fn another_machine_configures_updates_and_is_refused_by_role() {
    let dir = std::env::temp_dir().join(format!("mvf-remote-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("lines")).expect("dir");
    let mut pc = Pc {
        dir: dir.clone(),
        name: format!("mvf-agent-remote-{}", std::process::id()),
        agent: None,
    };
    pc.ok(&["agent", "pki", "init", "pki", "--name", "localhost"]);
    pc.ok(&[
        "agent", "pki", "issue", "pki", "operator", "--role", "operator",
    ]);
    pc.ok(&[
        "agent", "pki", "issue", "pki", "viewer", "--role", "observer",
    ]);
    let port = free_port();
    std::fs::write(
        dir.join("lines/agent.json"),
        serde_json::json!({"listen": format!("127.0.0.1:{port}"), "pki": dir.join("pki")})
            .to_string(),
    )
    .expect("settings");
    pc.agent = Some(
        pc.command(&["agent", "run"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("agent"),
    );
    std::thread::sleep(Duration::from_secs(1));
    let host = format!("localhost:{port}");
    let remote = |who: &str, args: &[&str]| {
        let mut all = vec!["agent", "--host", &host, "--pki", "pki", "--as", who];
        all.extend(args);
        pc.run(&all)
    };
    let operator = |args: &[&str]| {
        let (ok, text) = remote("operator", args);
        assert!(ok, "{args:?}: {text}");
        text
    };

    operator(&["add", &bundle(&pc, "first", "1.0.0", "")]);
    operator(&["add", &bundle(&pc, "second", "1.0.0", "")]);
    let second = pc.ok(&["agent", "status", "second", "--json"]);

    // An update of an installed line travels without what the PC has, and says how far it is.
    let text = operator(&["add", &bundle(&pc, "second", "1.1.0", "")]);
    for said in ["the PC has 1 of the files", "sending: 100%", "start: "] {
        assert!(text.contains(said), "{said}: {text}");
    }
    let text = operator(&["rollback", "second"]);
    assert!(
        text.contains("start: ") && text.contains("1.0.0 running"),
        "{text}"
    );

    // Change a config value, then revert it.
    operator(&["config", "set", "first", "cam.intervalMs", "10"]);
    let config = operator(&["config", "get", "first"]);
    assert!(
        config.contains("\"configVersion\": 1") && config.contains("\"who\": \"operator\""),
        "{config}"
    );
    operator(&["config", "revert", "first"]);
    assert!(operator(&["config", "get", "first"]).contains("\"configVersion\": 2"));

    // An update that fails rolls back; the other line is not touched.
    let broken = bundle(
        &pc,
        "first",
        "2.0.0",
        "  bad: { builtin: fault, config: { failStart: true } }\n",
    );
    let (accepted, text) = remote("operator", &["add", &broken]);
    assert!(!accepted && text.contains("rolled back"), "{text}");
    assert!(operator(&["status", "first"]).contains("running; version 1.0.0"));
    assert!(
        pc.ok(&["agent", "status", "second", "--json"])
            .contains("\"running\""),
        "{second}"
    );

    // An observer reads and changes nothing.
    let (ok, text) = remote("viewer", &["status"]);
    assert!(ok, "{text}");
    let (ok, text) = remote("viewer", &["stop", "first"]);
    assert!(!ok && text.contains("operator role"), "{text}");

    // A revoked client is refused.
    pc.ok(&["agent", "pki", "revoke", "pki", "viewer"]);
    let (ok, text) = remote("viewer", &["status"]);
    assert!(!ok && text.contains("refused"), "{text}");
}

#[test]
fn collected_results_wait_out_an_outage_and_arrive_once() {
    let dir = std::env::temp_dir().join(format!("mvf-collect-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("lines")).expect("dir");
    let mut pc = Pc {
        dir: dir.clone(),
        name: format!("mvf-agent-collect-{}", std::process::id()),
        agent: None,
    };
    let settings = |endpoint: String| {
        serde_json::json!({
            "site": "plant", "device": "pc-1",
            "collect": {
                "spoolMib": 1,
                "s3": {"endpoint": endpoint, "bucket": "b", "accessKey": "test", "secretKey": "test"},
                "lines": {"first": {"nodes": ["cam"], "sampleEvery": 10}}
            }
        })
        .to_string()
    };
    let spool = || {
        std::fs::read_dir(dir.join("lines/.spool"))
            .map(|d| d.flatten().count())
            .unwrap_or(0)
    };
    let start = |pc: &Pc| {
        pc.command(&["agent", "run"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("agent")
    };
    // The storage is not there.
    let closed = format!("http://127.0.0.1:{}", free_port());
    std::fs::write(dir.join("lines/agent.json"), settings(closed)).expect("settings");
    pc.agent = Some(start(&pc));
    let file = bundle(&pc, "first", "1.0.0", "");
    pc.ok(&["agent", "add", &file]);
    until("records wait in the spool", || spool() >= 3);
    let status = pc.ok(&["agent", "status", "first"]);
    assert!(
        status.contains("running"),
        "the line does not stall: {status}"
    );

    // It comes back; the backlog arrives, each object once.
    pc.ok(&["agent", "stop", "first"]);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let port = fake_s3(seen.clone());
    let mut agent = pc.agent.take().expect("agent");
    let _ = agent.kill();
    let _ = agent.wait();
    std::fs::write(
        dir.join("lines/agent.json"),
        settings(format!("http://127.0.0.1:{port}")),
    )
    .expect("settings");
    pc.agent = Some(start(&pc));
    until("the spool is empty", || spool() == 0);
    let keys = seen.lock().expect("lock").clone();
    assert!(
        keys.iter()
            .any(|k| k.starts_with("/b/plant/pc-1/first/") && k.ends_with("record.json")),
        "{keys:?}"
    );
    let mut unique = keys.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), keys.len());
    let _ = Path::new("");
}
