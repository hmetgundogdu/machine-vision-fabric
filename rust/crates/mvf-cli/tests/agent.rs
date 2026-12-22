//! `mvf agent`: lines outlive the agent, a new agent takes them over, and a dead line is restarted.
//! The nodes are builtins; no administrator rights and no download are needed.

use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant};

struct Pc {
    dir: PathBuf,
    name: String,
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

    fn ok(&self, args: &[&str]) -> String {
        let out = self.command(args).output().expect("mvf");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "mvf {args:?}:\n{text}");
        text
    }

    fn until(&self, what: &str, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while !done() {
            assert!(Instant::now() < deadline, "never: {what}");
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn agent(&self) -> Child {
        self.command(&["agent", "run"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("agent")
    }

    /// The pid recorded for a line.
    fn pid(&self, line: &str) -> Option<u64> {
        let state = std::fs::read(self.dir.join("lines").join(line).join("state.json")).ok()?;
        serde_json::from_slice::<serde_json::Value>(&state).ok()?["pid"].as_u64()
    }
}

impl Drop for Pc {
    fn drop(&mut self) {
        if self.dir.is_dir() {
            let _ = self.command(&["agent", "stop", "--all"]).output();
        }
    }
}

fn kill(pid: u64) {
    let pid = pid.to_string();
    let status = if cfg!(windows) {
        Command::new("taskkill").args(["/F", "/PID", &pid]).output()
    } else {
        Command::new("kill").args(["-9", &pid]).output()
    };
    assert!(status.expect("kill").status.success());
}

fn bundle(pc: &Pc, name: &str) -> PathBuf {
    let source = pc.dir.join(format!("src-{name}"));
    std::fs::create_dir_all(&source).expect("dir");
    std::fs::write(
        source.join("mvf.yaml"),
        format!("name: {name}\nversion: 1.0.0\nnodes:\n  cam: {{ builtin: synthetic-source, config: {{ frames: 1000000, intervalMs: 5 }} }}\n  sink: {{ builtin: record }}\nflow:\n  - cam -> sink\n"),
    )
    .expect("yaml");
    let file = pc.dir.join(format!("{name}.mvf"));
    let path: &Path = &file;
    pc.ok(&[
        "bundle",
        source.to_str().expect("path"),
        "--out",
        path.to_str().expect("path"),
    ]);
    file
}

#[test]
fn lines_outlive_the_agent_and_a_dead_line_is_started_again() {
    let dir = std::env::temp_dir().join(format!("mvf-agent-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    let pc = Pc {
        dir,
        name: format!("mvf-agent-test-{}", std::process::id()),
    };
    let (a, b) = (bundle(&pc, "first"), bundle(&pc, "second"));
    let mut agent = pc.agent();
    std::thread::sleep(Duration::from_millis(500));
    pc.ok(&["agent", "add", a.to_str().expect("path")]);
    pc.ok(&[
        "agent",
        "add",
        b.to_str().expect("path"),
        "--priority",
        "low",
    ]);
    let status = pc.ok(&["agent", "status"]);
    assert_eq!(status.matches(": running").count(), 2, "{status}");

    // Killing the agent stops no line, and the new one takes them over.
    agent.kill().expect("kill agent");
    let _ = agent.wait();
    let before = (pc.pid("first"), pc.pid("second"));
    std::thread::sleep(Duration::from_secs(1));
    let mut agent = pc.agent();
    pc.until("the new agent answers", || {
        pc.ok(&["agent", "status"]).matches(": running").count() == 2
    });
    assert_eq!((pc.pid("first"), pc.pid("second")), before);

    // A line that dies is started again; the other is not touched.
    kill(before.0.expect("pid"));
    pc.until("first runs again", || {
        pc.pid("first") != before.0 && pc.ok(&["agent", "status", "first"]).contains(": running")
    });
    assert_eq!(pc.pid("second"), before.1);

    // Stopped on purpose stays stopped.
    pc.ok(&["agent", "stop", "first"]);
    std::thread::sleep(Duration::from_secs(3));
    assert!(pc.ok(&["agent", "status", "first"]).contains("stopped"));
    agent.kill().expect("kill agent");
    let _ = agent.wait();
}
