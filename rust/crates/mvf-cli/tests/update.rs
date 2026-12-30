//! The agent updates itself on a PC that opted in: a signed release takes over, one that does not
//! come up is put back, and a running line is left alone. The "releases" are this build with
//! bytes added, told by a test setting that the installed one is older.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct World {
    dir: PathBuf,
    agent: Option<Child>,
}

impl World {
    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_mvf"));
        c.args(args)
            .current_dir(&self.dir)
            .env("MVF_DEPLOY_DIR", self.dir.join("lines"))
            .env("MVF_RUNTIME_DIR", self.dir.join("run"))
            .env("MVF_AGENT_DIR", self.dir.join("agent"))
            .env(
                "MVF_AGENT_NAME",
                format!("mvf-update-{}", std::process::id()),
            )
            .env("MVF_TEST_AGENT_VERSION", "0.5.0")
            .env("MVF_TEST_UPDATE_SETTLE_MS", "3000")
            .env("MVF_TEST_BROKEN_UPDATE", self.dir.join("broken"));
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().expect("mvf")
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "mvf {args:?}:\n{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        text
    }

    fn refused(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(!out.status.success(), "mvf {args:?} should fail");
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    fn start_agent(&mut self) {
        let log = std::fs::File::options()
            .create(true)
            .append(true)
            .open(self.dir.join("agent.log"))
            .expect("log");
        let child = self
            .command(&["agent", "run"])
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .expect("spawn");
        self.agent = Some(child);
    }

    fn stop_agent(&mut self) {
        if let Some(mut agent) = self.agent.take() {
            let _ = agent.kill();
            let _ = agent.wait();
        }
    }

    /// What the agent says it is; null while none answers.
    fn version(&self) -> Value {
        let out = self.run(&["agent", "version"]);
        let value: Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
        // Without an agent the command answers for itself.
        if value["selfUpdate"] == true {
            value
        } else {
            Value::Null
        }
    }

    fn until_version(&self, version: &str) {
        until(&format!("version {version}"), || {
            let v = self.version();
            v["version"] == version && v["trying"].is_null()
        });
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.join("agent.log")).unwrap_or_default()
    }

    /// The process of the line.
    fn line_pid(&self) -> u64 {
        let state = std::fs::read(self.dir.join("lines/seen/state.json")).expect("state");
        let state: Value = serde_json::from_slice(&state).expect("json");
        state["pid"].as_u64().expect("pid")
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.stop_agent();
        // Its own child ends with it, a moment later.
        std::thread::sleep(Duration::from_secs(1));
        let _ = self.command(&["agent", "stop", "--all"]).output();
    }
}

fn until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(120);
    while !done() {
        assert!(Instant::now() < deadline, "never: {what}");
        std::thread::sleep(Duration::from_millis(500));
    }
}

/// A copy of this build that is another file, signed as `version` with the key of `keys`.
fn release(world: &World, name: &str, version: &str, keys: &str) -> String {
    let file = world
        .dir
        .join(format!("{name}{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(env!("CARGO_BIN_EXE_mvf"), &file).expect("copy");
    let mut out = std::fs::File::options()
        .append(true)
        .open(&file)
        .expect("open");
    std::io::Write::write_all(&mut out, name.as_bytes()).expect("append");
    drop(out);
    let file = file.display().to_string();
    let key = format!("{keys}/signer.pk8");
    world.ok(&[
        "agent",
        "update-sign",
        &file,
        "--key",
        &key,
        "--version",
        version,
    ]);
    file
}

fn keys(dir: &Path, name: &str) -> String {
    mvf_management::signing::keygen(&dir.join(name)).expect("key")
}

#[test]
// Bytes added to a program break its code signature there, and the service is not for macOS.
#[cfg_attr(
    target_os = "macos",
    ignore = "the stand-in releases do not run on macOS"
)]
fn an_agent_is_updated_rolled_back_and_reverted_while_its_line_runs() {
    let dir = std::env::temp_dir().join(format!("mvf-update-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let lines = dir.join("lines");
    let source = dir.join("source");
    std::fs::create_dir_all(&lines).expect("dir");
    std::fs::create_dir_all(&source).expect("dir");
    let trusted = keys(&dir, "trusted");
    keys(&dir, "other");
    std::fs::write(lines.join("trusted-signers"), format!("{trusted}\n")).expect("signers");
    std::fs::write(
        lines.join("agent.json"),
        json!({"selfUpdate": true}).to_string(),
    )
    .expect("settings");
    std::fs::write(
        source.join("mvf.yaml"),
        "name: seen\nversion: 1.0.0\nnodes:\n  cam: { builtin: synthetic-source, config: { intervalMs: 100 } }\n  sink: { builtin: record }\nflow:\n  - cam -> sink\n",
    )
    .expect("yaml");
    let mut world = World {
        dir: dir.clone(),
        agent: None,
    };
    let bundle = dir.join("seen.mvf").display().to_string();
    world.ok(&[
        "bundle",
        source.to_str().expect("path"),
        "--out",
        &bundle,
        "--sign",
        "trusted/signer.pk8",
    ]);
    world.start_agent();
    until("the agent answers", || !world.version().is_null());
    assert_eq!(world.version()["version"], "0.5.0");
    world.ok(&["agent", "add", &bundle]);
    let line = world.line_pid();
    let running = |world: &World| world.ok(&["agent", "status"]).contains("seen: running");
    assert!(running(&world));

    // Only a signer this PC trusts, and only forward.
    let stranger = release(&world, "stranger", "9.0.0", "other");
    let why = world.refused(&["agent", "update", &stranger]);
    assert!(why.contains("not a trusted signer"), "{why}");
    let old = release(&world, "old", "0.4.0", "trusted");
    let why = world.refused(&["agent", "update", &old]);
    assert!(why.contains("only a later version"), "{why}");

    let first = release(&world, "first", "1.0.0", "trusted");
    // Not while a line is being changed, a first install that has no state yet included.
    std::fs::create_dir_all(lines.join("fresh")).expect("dir");
    let held = std::fs::File::create(lines.join("fresh/lock")).expect("lock");
    held.lock().expect("held");
    let why = world.refused(&["agent", "update", &first]);
    assert!(why.contains("fresh is being changed"), "{why}");
    drop(held);
    world.ok(&["agent", "update", &first]);
    until("the new agent has proved itself", || {
        let v = world.version();
        v["version"] == "1.0.0" && v["trying"].is_null()
    });
    assert!(running(&world));
    assert_eq!(world.line_pid(), line, "the line was not touched");

    // One that does not come up is put back.
    std::fs::write(dir.join("broken"), "2.0.0").expect("flag");
    let second = release(&world, "second", "2.0.0", "trusted");
    world.ok(&["agent", "update", &second]);
    until("it is given up", || {
        world.version()["rejected"]
            .as_str()
            .is_some_and(|r| r.contains("2.0.0"))
    });
    world.until_version("1.0.0");
    assert!(running(&world), "{}", world.log());
    assert_eq!(world.line_pid(), line);
    std::fs::remove_file(dir.join("broken")).expect("flag");

    // A restart of the whole service comes back to the update.
    world.stop_agent();
    until("its agent ends with it", || world.version().is_null());
    world.start_agent();
    until("the update again", || world.version()["version"] == "1.0.0");
    assert_eq!(world.line_pid(), line);

    world.ok(&["agent", "update", "--revert"]);
    world.until_version("0.5.0");
    assert!(running(&world));
    assert_eq!(world.line_pid(), line);
    drop(world);
    let _ = std::fs::remove_dir_all(dir);
}
