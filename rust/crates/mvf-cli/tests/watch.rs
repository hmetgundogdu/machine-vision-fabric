//! One simulated PC watched and restarted through the fleet server.

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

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
                format!("mvf-watch-{who}-{}", std::process::id()),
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
        let _ = self.command("pc-1", &["agent", "stop", "--all"]).output();
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(120);
    while !done() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[test]
fn a_line_is_watched_and_restarted_through_the_server() {
    let dir = std::env::temp_dir().join(format!("mvf-watch-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let source = dir.join("source");
    std::fs::create_dir_all(&source).expect("dir");
    std::fs::write(
        source.join("mvf.yaml"),
        "name: seen\nversion: 1.0.0\nnodes:\n  cam: { builtin: synthetic-source, config: { width: 64, height: 48, channels: 3, intervalMs: 100 } }\n  sink: { builtin: record }\nflow:\n  - cam -> sink\negress:\n  nodes: [cam]\n",
    )
    .expect("yaml");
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
    for role in ["operator", "observer"] {
        world.ok("admin", &["fleet", "user", "fleet", role, "--role", role]);
    }
    world.ok("admin", &["fleet", "enrol", "fleet", "pc-1"]);
    let lines = dir.join("pc-1").join("lines");
    std::fs::create_dir_all(&lines).expect("dir");
    let mut settings =
        serde_json::json!({"device": "pc-1", "server": server, "serverPki": dir.join("fleet/pki")});
    std::fs::write(lines.join("agent.json"), settings.to_string()).expect("settings");
    let listen = format!("127.0.0.1:{port}");
    world.spawn("admin", &["fleet", "serve", "fleet", "--listen", &listen]);
    world.spawn("pc-1", &["agent", "run"]);
    std::thread::sleep(Duration::from_secs(2));

    let bundle = dir.join("seen.mvf").display().to_string();
    world.ok(
        "admin",
        &["bundle", source.to_str().expect("path"), "--out", &bundle],
    );
    let ask = |world: &World, who: &str, args: &[&str]| {
        let mut args = args.to_vec();
        args.extend(["--server", &server, "--pki", "fleet/pki", "--as", who]);
        world.ok("admin", &args)
    };
    ask(
        &world,
        "operator",
        &["fleet", "rollout", &bundle, "--to", "pc-1"],
    );
    // The PC trusts no signer, so it takes no unsigned bundle from the server.
    until("the bundle is refused", || {
        ask(&world, "operator", &["fleet", "status"]).contains("trusts no signer")
    });
    let status = ask(&world, "operator", &["fleet", "status"]);
    assert!(
        status.contains("certificate of pc-1: 39") && status.contains("certificate of this server"),
        "{status}"
    );
    settings["allowUnsignedFromNetwork"] = true.into();
    std::fs::write(lines.join("agent.json"), settings.to_string()).expect("settings");
    ask(
        &world,
        "operator",
        &["fleet", "rollout", &bundle, "--to", "pc-1"],
    );
    let running = |world: &World| {
        world
            .ok("pc-1", &["agent", "status"])
            .contains("seen: running")
    };
    until("the line runs", || running(&world));

    // The graph, then cycles with what the published node produced.
    let watch = |world: &World, who: &str| -> Vec<Value> {
        ask(
            world,
            who,
            &["fleet", "watch", "pc-1", "seen", "--cycles", "2"],
        )
        .lines()
        .map(|l| serde_json::from_str(l).expect("json"))
        .collect()
    };
    let camera = |cycle: &Value| -> Value {
        cycle["nodes"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|n| n["node"] == "cam")
            .expect("cam")["output"]
            .clone()
    };
    let seen = watch(&world, "operator");
    assert_eq!(
        seen[0]["topology"]["edges"][0]["from"], "cam",
        "{}",
        seen[0]
    );
    let image = camera(&seen[1]);
    assert_eq!(image["type"], "image", "{}", seen[1]);
    assert_eq!(image["sourceWidth"], 64);
    assert!(image["data"].is_string());
    let observed = camera(&watch(&world, "observer")[1]);
    assert_eq!(observed["type"], "image");
    assert!(observed["data"].is_null(), "an observer sees no data");

    // A restarted line counts its cycles from the beginning again.
    std::thread::sleep(Duration::from_secs(15));
    let before = watch(&world, "operator")[1]["cycle"]
        .as_u64()
        .expect("cycle");
    ask(&world, "operator", &["fleet", "restart", "pc-1", "seen"]);
    // Until then the server may still hold cycles of the run before.
    std::thread::sleep(Duration::from_secs(15));
    let after = watch(&world, "operator")[1]["cycle"]
        .as_u64()
        .expect("cycle");
    assert!(after < before, "{after} after {before}");
    assert!(running(&world));
}
