//! Five simulated PCs with two lines each, managed from one place. Each "PC" is an agent with its
//! own directories; everything runs on localhost with builtin nodes.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct World {
    dir: PathBuf,
    children: Vec<Child>,
}

impl World {
    fn command(&self, pc: &str, args: &[&str]) -> Command {
        let home = self.dir.join(pc);
        let mut c = Command::new(env!("CARGO_BIN_EXE_mvf"));
        c.args(args)
            .current_dir(&self.dir)
            .env_remove("MVF_PYTHON")
            .env("MVF_DEPLOY_DIR", home.join("lines"))
            .env("MVF_RUNTIME_DIR", home.join("run"))
            .env("MVF_AGENT_DIR", home.join("agent"))
            .env(
                "MVF_AGENT_NAME",
                format!("mvf-fleet-{pc}-{}", std::process::id()),
            );
        c
    }

    fn ok(&self, pc: &str, args: &[&str]) -> String {
        let out = self.command(pc, args).output().expect("mvf");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{pc}: mvf {args:?}:\n{text}");
        text
    }

    fn spawn(&mut self, pc: &str, args: &[&str]) {
        let child = self
            .command(pc, args)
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
        for i in 1..=5 {
            let _ = self
                .command(&format!("pc-{i}"), &["agent", "stop", "--all"])
                .output();
        }
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(300);
    while !done() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn bundle(world: &World, name: &str, version: &str, extra: &str) -> String {
    let source = world.dir.join(format!("src-{name}-{version}"));
    std::fs::create_dir_all(&source).expect("dir");
    let wired = if extra.is_empty() {
        ""
    } else {
        "  - cam -> bad\n"
    };
    std::fs::write(
        source.join("mvf.yaml"),
        format!("name: {name}\nversion: {version}\nnodes:\n  cam: {{ builtin: synthetic-source, config: {{ frames: 1000000, intervalMs: 50 }} }}\n  sink: {{ builtin: record }}\n{extra}flow:\n  - cam -> sink\n{wired}"),
    )
    .expect("yaml");
    std::fs::write(source.join("model.bin"), vec![7u8; 200_000]).expect("model");
    let file = world
        .dir
        .join(format!("{name}-{version}.mvf"))
        .display()
        .to_string();
    world.ok(
        "admin",
        &["bundle", source.to_str().expect("path"), "--out", &file],
    );
    file
}

fn running(world: &World, line: &str, version: &str) -> usize {
    (1..=5)
        .filter(|i| {
            let text = world.ok(&format!("pc-{i}"), &["agent", "status"]);
            text.lines()
                .any(|l| l.starts_with(&format!("{line}: running; version {version};")))
        })
        .count()
}

#[test]
fn five_pcs_are_rolled_out_one_at_a_time_and_a_bad_version_stops_at_the_first() {
    let dir = std::env::temp_dir().join(format!("mvf-fleet-{}", std::process::id()));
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
    for i in 1..=5 {
        let pc = format!("pc-{i}");
        world.ok("admin", &["fleet", "enrol", "fleet", &pc, "--site", "test"]);
        let lines = dir.join(&pc).join("lines");
        std::fs::create_dir_all(&lines).expect("dir");
        std::fs::write(
            lines.join("agent.json"),
            serde_json::json!({"device": pc, "server": server, "serverPki": dir.join("fleet/pki"), "allowUnsignedFromNetwork": true})
                .to_string(),
        )
        .expect("settings");
    }
    let listen = format!("127.0.0.1:{port}");
    world.spawn("admin", &["fleet", "serve", "fleet", "--listen", &listen]);
    for i in 1..=5 {
        world.spawn(&format!("pc-{i}"), &["agent", "run"]);
    }
    std::thread::sleep(Duration::from_secs(2));
    let all = "pc-1,pc-2,pc-3,pc-4,pc-5";
    let at = ["--server", &server, "--pki", "fleet/pki"];
    let rollout = |world: &World, file: &str| {
        let mut args = vec!["fleet", "rollout", file, "--to", all];
        args.extend(at);
        world.ok("admin", &args)
    };
    let status = |world: &World| {
        let mut args = vec!["fleet", "status"];
        args.extend(at);
        world.ok("admin", &args)
    };

    for name in ["first", "second"] {
        rollout(&world, &bundle(&world, name, "1.0.0", ""));
        until(&format!("{name} on five PCs"), || {
            running(&world, name, "1.0.0") == 5
        });
        until("the rollout is done", || status(&world).contains("5 done"));
    }
    let screen = status(&world);
    for i in 1..=5 {
        assert!(screen.contains(&format!("pc-{i}")), "{screen}");
    }

    // A version that cannot start stops at the first PC.
    let broken = bundle(
        &world,
        "first",
        "2.0.0",
        "  bad: { builtin: fault, config: { failStart: true } }\n",
    );
    rollout(&world, &broken);
    until("the rollout stops", || {
        status(&world).contains("STOPPED: pc-1")
    });
    std::thread::sleep(Duration::from_secs(10));
    assert_eq!(running(&world, "first", "1.0.0"), 5, "{}", status(&world));
    assert!(status(&world).contains("4 waiting"));

    // A setting sent from the server is applied once: what is changed on the PC afterwards stays.
    let site = dir.join("site.yaml");
    std::fs::write(&site, "nodes:\n  cam: { config: { intervalMs: 60 } }\n").expect("site");
    let ask = |world: &World, args: &[&str]| {
        let mut args = args.to_vec();
        args.extend(at);
        world.ok("admin", &args)
    };
    let interval = |world: &World, value: u32| {
        world
            .ok("pc-2", &["agent", "config", "get", "second"])
            .contains(&format!("\"intervalMs\": {value}"))
    };
    let site = site.to_str().expect("path");
    ask(&world, &["fleet", "config", "pc-2", "second", site]);
    until("the sent setting on pc-2", || interval(&world, 60));
    world.ok(
        "pc-2",
        &["agent", "config", "set", "second", "cam.intervalMs", "70"],
    );
    ask(&world, &["fleet", "stop", "pc-2", "second"]);
    until("second stops", || running(&world, "second", "1.0.0") == 4);
    ask(&world, &["fleet", "start", "pc-2", "second"]);
    until("second runs again", || {
        running(&world, "second", "1.0.0") == 5
    });
    assert!(
        interval(&world, 70),
        "{}",
        world.ok("pc-2", &["agent", "config", "get", "second"])
    );

    // A PC keeps reporting while an update takes long: here it waits for the line's lock, which
    // the test holds.
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .open(dir.join("pc-3/lines/second/lock"))
        .expect("lock");
    lock.lock().expect("held");
    ask(&world, &["fleet", "config", "pc-3", "second", site]);
    let seen = || {
        let state = std::fs::read(dir.join("fleet/fleet.json")).expect("fleet.json");
        let state: serde_json::Value = serde_json::from_slice(&state).unwrap_or_default();
        state["devices"]["pc-3"]["seenMs"].as_u64().unwrap_or(0)
    };
    // The PC has the change after one report; from then on it is busy with it.
    std::thread::sleep(Duration::from_secs(8));
    let before = seen();
    std::thread::sleep(Duration::from_secs(12));
    assert!(seen() > before, "pc-3 stopped reporting while it applied");
    assert!(status(&world).contains("pending"), "{}", status(&world));
    lock.unlock().expect("released");
    until("the sent setting on pc-3", || {
        world
            .ok("pc-3", &["agent", "config", "get", "second"])
            .contains("\"intervalMs\": 60")
    });

    // An update is downloaded without what the PC has.
    let newer = bundle(&world, "second", "1.1.0", "");
    let mut args = vec!["fleet", "rollout", &newer, "--to", "pc-4"];
    args.extend(at);
    world.ok("admin", &args);
    until("the newer version on pc-4", || {
        running(&world, "second", "1.1.0") == 1
    });
    let deltas = std::fs::read_dir(dir.join("fleet/bundles/deltas"))
        .expect("reduced bundles")
        .count();
    assert!(deltas > 0);

    // Going back to a kept version downloads nothing: the server does not even have it any more.
    std::fs::remove_dir_all(dir.join("fleet/bundles")).expect("bundles");
    ask(&world, &["fleet", "rollback", "pc-4", "second"]);
    until("pc-4 is back without a download", || {
        running(&world, "second", "1.0.0") == 5
    });

    // Without the server every line carries on.
    let mut server_process = world.children.remove(0);
    server_process.kill().expect("kill");
    let _ = server_process.wait();
    std::thread::sleep(Duration::from_secs(10));
    assert_eq!(running(&world, "first", "1.0.0"), 5);
    assert_eq!(running(&world, "second", "1.0.0"), 5);
    let _ = Path::new("");
}
