//! Certificates that are about to end are renewed by themselves: the fleet server's own, and a
//! PC's over its connection. Everything runs on localhost.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use mvf_management::Role;
use mvf_remote::{AccessList, pki};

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
            .env("MVF_DEPLOY_DIR", home.join("lines"))
            .env("MVF_RUNTIME_DIR", home.join("run"))
            .env("MVF_AGENT_DIR", home.join("agent"))
            .env(
                "MVF_AGENT_NAME",
                format!("mvf-renew-{who}-{}", std::process::id()),
            );
        c
    }

    fn ok(&self, who: &str, args: &[&str]) -> String {
        let out = self.command(who, args).output().expect("mvf");
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "{who}: mvf {args:?}:\n{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        text
    }

    fn spawn(&mut self, who: &str, args: &[&str]) {
        let child = self
            .command(who, args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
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
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[test]
fn certificates_near_their_end_are_renewed_and_revocation_still_holds() {
    let dir = std::env::temp_dir().join(format!("mvf-renewal-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let mut world = World {
        dir: dir.clone(),
        children: Vec::new(),
    };
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .expect("bind")
        .local_addr()
        .expect("addr")
        .port();
    let server = format!("localhost:{port}");
    world.ok("admin", &["fleet", "init", "fleet", "--name", "localhost"]);
    world.ok(
        "admin",
        &["fleet", "user", "fleet", "operator", "--role", "operator"],
    );
    world.ok("admin", &["fleet", "enrol", "fleet", "pc-1"]);
    // Ten days left, of the PC's certificate and of the server's.
    let authority = dir.join("fleet/pki");
    let (from, to) = pki::validity(10);
    pki::issue(&authority, "pc-1", Some(Role::Observer), from, to).expect("short");
    pki::renew_for(&authority, &["localhost".into()], 10).expect("short");

    let lines = dir.join("pc-1").join("lines");
    std::fs::create_dir_all(&lines).expect("dir");
    // The PC has its own copy, as a real one does.
    let own = dir.join("pc-1").join("pki");
    std::fs::create_dir_all(own.join("clients")).expect("dir");
    for file in ["ca.pem", "clients/pc-1.pem", "clients/pc-1.key"] {
        std::fs::copy(authority.join(file), own.join(file)).expect(file);
    }
    let settings = serde_json::json!({"device": "pc-1", "server": server, "serverPki": own});
    std::fs::write(lines.join("agent.json"), settings.to_string()).expect("settings");
    let listen = format!("127.0.0.1:{port}");
    world.spawn("admin", &["fleet", "serve", "fleet", "--listen", &listen]);
    until("the server renews its own", || {
        pki::expires(&authority.join("server.pem"))
            .is_ok_and(|until| !mvf_remote::renew::due(until))
    });
    world.spawn("pc-1", &["agent", "run"]);
    until("the PC renews its certificate", || {
        pki::expires(&own.join("clients/pc-1.pem"))
            .is_ok_and(|until| !mvf_remote::renew::due(until))
    });
    let status = |world: &World| {
        world.ok(
            "admin",
            &["fleet", "status", "--server", &server, "--pki", "fleet/pki"],
        )
    };
    // It goes on reporting, with the new certificate.
    until("the server sees the new one", || {
        status(&world).contains("certificate of pc-1: 39")
    });
    let access = AccessList::load(&authority.join("access.json")).expect("list");
    assert!(access.clients.iter().any(|c| c.renewed_from.is_some()));

    world.ok("admin", &["fleet", "revoke", "fleet", "pc-1"]);
    let access = AccessList::load(&authority.join("access.json")).expect("list");
    let new = access
        .clients
        .iter()
        .find(|c| c.renewed_from.is_some())
        .expect("renewed");
    assert!(access.revoked.contains(&new.fingerprint));
    let refused = std::fs::read_to_string(dir.join("fleet/audit.jsonl")).expect("audit");
    assert!(refused.contains("\"renewed\""), "{refused}");
    until("the revoked PC is refused", || {
        std::fs::read_to_string(dir.join("fleet/audit.jsonl"))
            .is_ok_and(|a| a.contains("\"why\":\"certificate\""))
    });
    drop(world);
    let _ = std::fs::remove_dir_all(dir);
}
