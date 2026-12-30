//! Updating the agent itself, on a PC that opted in (`selfUpdate` in `agent.json`).
//!
//! The installed `mvf` is never replaced. `mvf agent run` then only watches over the agent: it
//! starts the newest update that this PC's signers signed, as a child of its own, and itself
//! when there is none. An update is tried at most [`TRIES`] times; one that does not come up and
//! stay up is dropped and the agent that ran before is started again. Whatever goes wrong, a
//! power cut included, the next start finds the installed program where it was.
//!
//! ```text
//! <lines>/.update/update.json        what runs, what is being tried, and how often
//! <lines>/.update/mvf-<version>-<digest>[.exe]
//! ```
//!
//! Lines are processes of their own: none is stopped for any of this.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

use mvf_storage::Digest;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::line;

/// Set on the agent that the watching process starts.
pub const SUPERVISED: &str = "MVF_AGENT_SUPERVISED";
/// The exit code by which that agent asks to be started again, as the state then says.
const RESTART: i32 = 75;
/// How often a new version is started before it is given up.
const TRIES: u32 = 2;
/// How long a new agent may take to answer.
const HEALTH: Duration = Duration::from_secs(60);
/// How long it must then go on answering.
const SETTLE: Duration = Duration::from_secs(30);
/// An update that ran well and dies this often within [`CRASH_WINDOW`] is given up too.
const CRASHES: usize = 3;
const CRASH_WINDOW: Duration = Duration::from_secs(10 * 60);

/// The `<binary>.sig` of a release: what was signed, and by whom.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Signed {
    pub version: String,
    /// `win-x64`, `linux-arm64`, …
    pub platform: String,
    pub sha256: String,
    pub key: String,
    pub sig: String,
}

/// An update kept in `<lines>/update`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Candidate {
    pub file: String,
    pub signed: Signed,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    /// The update that has proved itself.
    pub current: Option<Candidate>,
    /// The one being tried.
    pub next: Option<Candidate>,
    /// Starts of `next` so far.
    pub tries: u32,
    /// Why the last update was given up.
    pub rejected: Option<String>,
}

pub fn supervised() -> bool {
    std::env::var_os(SUPERVISED).is_some()
}

fn dir() -> PathBuf {
    line::root().join(".update")
}

impl State {
    pub fn load() -> Self {
        // A damaged file means no update: the installed program runs.
        std::fs::read(dir().join("update.json"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }

    fn save(&self) -> Result<(), String> {
        let file = dir().join("update.json");
        let part = dir().join("update.json.part");
        let bytes = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(dir())
            .and_then(|()| std::fs::write(&part, bytes))
            .and_then(|()| std::fs::rename(&part, &file))
            .map_err(|e| format!("{}: {e}", file.display()))
    }
}

/// A test build may pretend to be older, and settle quickly; a release build cannot.
fn test_setting(name: &str) -> Option<String> {
    cfg!(debug_assertions)
        .then(|| std::env::var(name).ok())
        .flatten()
}

fn own_version() -> String {
    test_setting("MVF_TEST_AGENT_VERSION").unwrap_or_else(|| env!("CARGO_PKG_VERSION").into())
}

fn settle() -> Duration {
    test_setting("MVF_TEST_UPDATE_SETTLE_MS")
        .and_then(|v| v.parse().ok())
        .map_or(SETTLE, Duration::from_millis)
}

/// A test build may play a new version that does not come up: the file names the version.
pub fn break_for_test() {
    let broken = test_setting("MVF_TEST_BROKEN_UPDATE")
        .and_then(|flag| std::fs::read_to_string(flag).ok())
        .zip(std::env::current_exe().ok())
        .is_some_and(|(version, exe)| {
            exe.file_name().is_some_and(|name| {
                name.to_string_lossy()
                    .starts_with(&format!("mvf-{}-", version.trim()))
            })
        });
    if broken {
        std::process::exit(1);
    }
}

/// Whether release `a` is later than `b`. A version that cannot be read is not.
fn later(a: &str, b: &str) -> bool {
    let parts = |v: &str| -> Option<[u64; 3]> {
        let mut numbers = v.split(['-', '+']).next()?.split('.').map(str::parse);
        let parts = [
            numbers.next()?.ok()?,
            numbers.next()?.ok()?,
            numbers.next()?.ok()?,
        ];
        numbers.next().is_none().then_some(parts)
    };
    matches!((parts(a), parts(b)), (Some(a), Some(b)) if a > b)
}

fn platform() -> String {
    let (os, arch) = super::bundle::platform();
    format!("{os}-{arch}")
}

fn subject(signed: &Signed) -> (String, Map<String, Value>) {
    let mut files = Map::new();
    files.insert("mvf".into(), json!(signed.sha256));
    (
        format!("mvf-agent {} {}", signed.version, signed.platform),
        files,
    )
}

/// Signs `binary` as the release `version` for `platform` and writes `<binary>.sig`.
pub fn sign(
    binary: &Path,
    key: &Path,
    version: Option<String>,
    target: Option<String>,
) -> Result<String, String> {
    let bytes = std::fs::read(binary).map_err(|e| format!("{}: {e}", binary.display()))?;
    let mut signed = Signed {
        version: version.unwrap_or_else(|| env!("CARGO_PKG_VERSION").into()),
        platform: target.unwrap_or_else(platform),
        sha256: Digest::of(&bytes).to_string(),
        ..Signed::default()
    };
    let (name, files) = subject(&signed);
    let signature = mvf_management::signing::sign(key, &name, &files)
        .map_err(|e| format!("{}: {e}", key.display()))?;
    signed.key = signature["key"].as_str().unwrap_or_default().into();
    signed.sig = signature["sig"].as_str().unwrap_or_default().into();
    let file = super::bundle::signature_of(binary);
    let text = serde_json::to_string_pretty(&signed).map_err(|e| e.to_string())?;
    std::fs::write(&file, text).map_err(|e| format!("{}: {e}", file.display()))?;
    Ok(format!(
        "{}: mvf {} for {}",
        file.display(),
        signed.version,
        signed.platform
    ))
}

/// That `bytes` are the release `signed` names, for this kind of PC, signed by one of `trusted`.
fn check(bytes: &[u8], signed: &Signed, trusted: &[String]) -> Result<(), String> {
    // Whatever `allowUnsignedFromNetwork` says: this replaces the agent.
    if trusted.is_empty() {
        return Err("this PC trusts no signer, so it takes no new agent".into());
    }
    if signed.platform != platform() {
        return Err(format!(
            "it is for {}, this PC is {}",
            signed.platform,
            platform()
        ));
    }
    if Digest::of(bytes).to_string() != signed.sha256 {
        return Err("the file is not the one that was signed".into());
    }
    let (name, files) = subject(signed);
    let signature = json!({"key": signed.key, "sig": signed.sig});
    mvf_management::signing::verify(trusted, &signature, &name, &files).map(|_| ())
}

/// The path of a kept candidate that is still what its signature says.
fn usable(candidate: &Candidate, trusted: &[String]) -> Result<PathBuf, String> {
    // A name, not a path: nothing outside the update folder is started.
    if candidate.file.contains(['/', '\\']) || candidate.file.starts_with('.') {
        return Err("its file name is not one".into());
    }
    let path = dir().join(&candidate.file);
    let bytes = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    check(&bytes, &candidate.signed, trusted)?;
    if !later(&candidate.signed.version, &own_version()) {
        return Err(format!(
            "the installed mvf ({}) is not older",
            own_version()
        ));
    }
    Ok(path)
}

/// Keeps `binary` as the next agent, when this PC takes it. The caller then asks to be started
/// again ([`restart`]).
pub fn stage(binary: &Path, signature: &str, trusted: &[String]) -> Result<String, String> {
    if !supervised() {
        return Err(
            "this PC has not opted in: set \"selfUpdate\": true in its agent.json and restart \
             the agent"
                .into(),
        );
    }
    let signed: Signed =
        serde_json::from_str(signature).map_err(|e| format!("the signature: {e}"))?;
    let bytes = std::fs::read(binary).map_err(|e| format!("{}: {e}", binary.display()))?;
    check(&bytes, &signed, trusted)?;
    let running = own_version_here();
    if !later(&signed.version, &running) {
        return Err(format!(
            "it is {}, and {running} runs: only a later version is taken",
            signed.version
        ));
    }
    let mut state = State::load();
    if state.next.is_some() {
        return Err("an update is still being tried".into());
    }
    let digest = signed.sha256.trim_start_matches("sha256:");
    let file = format!(
        "mvf-{}-{}{}",
        signed.version,
        digest.get(..12).unwrap_or(digest),
        std::env::consts::EXE_SUFFIX
    );
    // The version is part of the name, and it was parsed as three numbers and a suffix.
    if file.contains(['/', '\\']) {
        return Err("the version is not one".into());
    }
    let path = dir().join(&file);
    std::fs::create_dir_all(dir()).map_err(|e| e.to_string())?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o755);
    options
        .open(&path)
        .and_then(|mut f| f.write_all(&bytes).and_then(|()| f.sync_all()))
        .map_err(|e| format!("{}: {e}", path.display()))?;
    // Before anything changes: that it starts here at all (a damaged file, a missing library,
    // something that forbids running it).
    let mut command = Command::new(&path);
    command.arg("--version").stdin(Stdio::null());
    let mut tries = 0;
    let answered = loop {
        match command.output() {
            // A process started just now may still hold the file open for writing (Unix).
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 20 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(100));
            }
            other => {
                break other.map_err(|e| format!("{} does not start: {e}", path.display()))?;
            }
        }
    };
    if !answered.status.success() {
        let _ = std::fs::remove_file(&path);
        return Err("it does not start on this PC".into());
    }
    state.next = Some(Candidate {
        file,
        signed: signed.clone(),
    });
    state.tries = 0;
    state.rejected = None;
    state.save()?;
    Ok(format!(
        "mvf {} is taken; the agent restarts with it, and goes back to {running} if it does not \
         come up. Lines keep running (`mvf agent version`)",
        signed.version
    ))
}

/// The version of the agent that answers: an update's own, or what the test says.
fn own_version_here() -> String {
    let state = State::load();
    let this = std::env::current_exe().ok();
    let name = this.as_deref().and_then(Path::file_name);
    [state.next, state.current]
        .into_iter()
        .flatten()
        .find(|c| name == Some(std::ffi::OsStr::new(&c.file)))
        .map_or_else(own_version, |c| c.signed.version)
}

/// Forgets every update: the installed program runs again.
pub fn revert() -> Result<String, String> {
    if !supervised() {
        return Err("this PC has not opted in to agent updates".into());
    }
    State::default().save()?;
    Ok(format!(
        "the agent restarts with the installed mvf {}",
        own_version()
    ))
}

/// What the running agent is.
pub fn version() -> Value {
    let state = State::load();
    json!({
        "version": own_version_here(),
        "pid": std::process::id(),
        "selfUpdate": supervised(),
        "trying": state.next.map(|c| c.signed.version),
        "rejected": state.rejected,
    })
}

/// Ends this agent shortly, once the reply is away, for the watching process to start the next.
pub fn restart() {
    std::thread::spawn(|| {
        std::thread::sleep(Duration::from_secs(1));
        std::process::exit(RESTART);
    });
}

/// An agent below this process. Its standard input stays open for as long as this process lives:
/// it ends when this one does, however that happens.
struct Below {
    child: Child,
    /// Apart from the child, because waiting for it would close it and so end it.
    _stdin: Option<ChildStdin>,
}

fn start(exe: &Path) -> std::io::Result<Below> {
    let mut command = Command::new(exe);
    command
        .args(["agent", "run", "--attached"])
        .env(SUPERVISED, "1")
        .stdin(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW
        command.creation_flags(0x0800_0000);
    }
    let mut child = command.spawn()?;
    Ok(Below {
        _stdin: child.stdin.take(),
        child,
    })
}

/// Whether `child` answers on the agent's endpoint, and is the one that does.
fn answers(child: &Child, endpoint: &str) -> bool {
    mvf_management::local::call(endpoint, &json!({"op": "version"}))
        .ok()
        .and_then(|reply| serde_json::from_str::<Value>(reply["text"].as_str()?).ok())
        .is_some_and(|v| v["pid"] == child.id())
}

/// Waits for a new agent to answer and to go on doing so.
fn healthy(child: &mut Child, endpoint: &str) -> Result<(), String> {
    let gone = |child: &mut Child| match child.try_wait() {
        Ok(None) => None,
        Ok(Some(status)) => Some(format!("it ended ({status})")),
        Err(e) => Some(e.to_string()),
    };
    let deadline = Instant::now() + HEALTH;
    while !answers(child, endpoint) {
        if let Some(why) = gone(child) {
            return Err(why);
        }
        if Instant::now() >= deadline {
            return Err(format!("it did not answer within {} s", HEALTH.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    let settled = Instant::now() + settle();
    while Instant::now() < settled {
        std::thread::sleep(Duration::from_millis(500));
        if let Some(why) = gone(child) {
            return Err(why);
        }
    }
    if answers(child, endpoint) {
        Ok(())
    } else {
        Err("it stopped answering".into())
    }
}

/// Gives up the update being tried or, with `current`, the one that ran.
fn reject(state: &mut State, current: bool, why: &str) {
    let candidate = if current {
        state.current.take()
    } else {
        state.next.take()
    };
    state.tries = 0;
    let version = candidate.map_or_else(String::new, |c| c.signed.version);
    let text = format!("the update to {version} was given up: {why}");
    eprintln!("mvf-agent: {text}");
    state.rejected = Some(text);
}

/// Runs the agent below this process for as long as the service lives: the update being tried,
/// else the one that proved itself, else this program.
pub fn supervise(endpoint: &str, trusted: impl Fn() -> Vec<String>) -> Result<(), String> {
    let installed = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut crashes: Vec<Instant> = Vec::new();
    loop {
        let mut state = State::load();
        if let Some(next) = state.next.clone() {
            let path = match usable(&next, &trusted()) {
                Ok(path) if state.tries < TRIES => path,
                Ok(_) => {
                    reject(&mut state, false, "it was started twice without coming up");
                    state.save()?;
                    continue;
                }
                Err(why) => {
                    reject(&mut state, false, &why);
                    state.save()?;
                    continue;
                }
            };
            // Counted before it starts, so that a start that takes the PC down counts too.
            state.tries += 1;
            state.save()?;
            let mut below = match start(&path) {
                Ok(below) => below,
                Err(e) => {
                    reject(&mut state, false, &format!("it does not start: {e}"));
                    state.save()?;
                    continue;
                }
            };
            let result = healthy(&mut below.child, endpoint);
            // The agent may have changed the state meanwhile (`update --revert`).
            let mut state = State::load();
            if state.next.as_ref() != Some(&next) {
                end(&mut below.child);
                continue;
            }
            match result {
                Ok(()) => {
                    remove_others(&[&next, state.current.as_ref().unwrap_or(&next)]);
                    state.current = state.next.take();
                    state.tries = 0;
                    state.save()?;
                    eprintln!("mvf-agent: now mvf {}", next.signed.version);
                    crashes.clear();
                    let status = below.child.wait().map_err(|e| e.to_string())?;
                    if status.code() != Some(RESTART) {
                        crashes.push(Instant::now());
                    }
                }
                Err(why) => {
                    end(&mut below.child);
                    reject(&mut state, false, &why);
                    state.save()?;
                }
            }
            continue;
        }
        let mut updated = false;
        let path = match state.current.clone() {
            Some(current) => match usable(&current, &trusted()) {
                Ok(path) => {
                    updated = true;
                    path
                }
                Err(why) => {
                    reject(&mut state, true, &why);
                    state.save()?;
                    continue;
                }
            },
            None => installed.clone(),
        };
        let started = start(&path).map_err(|e| format!("{}: {e}", path.display()));
        let mut below = match started {
            Ok(below) => below,
            Err(why) if updated => {
                reject(&mut state, true, &why);
                state.save()?;
                continue;
            }
            Err(why) => return Err(why),
        };
        let status = below.child.wait().map_err(|e| e.to_string())?;
        if status.code() == Some(RESTART) {
            continue;
        }
        if !updated {
            // The installed agent ended: so does the service, which its manager starts again.
            std::process::exit(status.code().unwrap_or(1));
        }
        crashes.retain(|t| t.elapsed() < CRASH_WINDOW);
        crashes.push(Instant::now());
        if crashes.len() >= CRASHES {
            let mut state = State::load();
            reject(&mut state, true, "it keeps ending");
            state.save()?;
            crashes.clear();
        }
        std::thread::sleep(Duration::from_secs(2));
    }
}

/// Removes the binaries of updates before the two named: what runs and what ran before it. One
/// a line still runs from stays where the system does not let it go.
fn remove_others(keep: &[&Candidate]) {
    for entry in std::fs::read_dir(dir()).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let kept = keep.iter().any(|c| name == std::ffi::OsStr::new(&c.file));
        if !kept && name.to_string_lossy().starts_with("mvf-") {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn end(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_later_release_counts_as_later() {
        assert!(later("2.2.0", "2.1.9"));
        assert!(later("10.0.0", "9.9.9"));
        for (a, b) in [
            ("2.1.0", "2.1.0"),
            ("2.0.9", "2.1.0"),
            ("2.1", "2.0.0"),
            ("x", "2.0.0"),
            ("2.1.0.1", "2.0.0"),
        ] {
            assert!(!later(a, b), "{a} {b}");
        }
    }

    #[test]
    fn a_release_is_taken_only_from_a_signer_this_pc_trusts() {
        let dir = std::env::temp_dir().join(format!("mvf-update-sign-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mine = mvf_management::signing::keygen(&dir.join("mine")).expect("key");
        let other = mvf_management::signing::keygen(&dir.join("other")).expect("key");
        let binary = dir.join("mvf");
        std::fs::write(&binary, b"a program").expect("write");
        sign(
            &binary,
            &dir.join("mine/signer.pk8"),
            Some("9.0.0".into()),
            None,
        )
        .expect("sign");
        let signature = std::fs::read(super::super::bundle::signature_of(&binary)).expect("sig");
        let signed: Signed = serde_json::from_slice(&signature).expect("json");

        check(b"a program", &signed, std::slice::from_ref(&mine)).expect("taken");
        assert!(check(b"a program", &signed, &[]).is_err(), "no signer");
        assert!(
            check(b"a program", &signed, &[other]).is_err(),
            "not trusted"
        );
        assert!(check(b"another", &signed, std::slice::from_ref(&mine)).is_err());
        let mut newer = signed.clone();
        newer.version = "9.9.9".into();
        assert!(
            check(b"a program", &newer, std::slice::from_ref(&mine)).is_err(),
            "the version is signed"
        );
        let mut elsewhere = signed;
        elsewhere.platform = "plan9-mips".into();
        assert!(check(b"a program", &elsewhere, &[mine]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
