//! An installed line: its bundle versions side by side, which one is active, the site config that
//! stays across updates, and the engine process that runs it.
//!
//! ```text
//! <root>/<line>/state.json
//! <root>/<line>/versions/<version>-<digest>/     the unpacked bundle
//! <root>/<line>/versions/<version>-<digest>.files.json   its files and their digests
//! <root>/<line>/bindings.json  audit.jsonl  line.log
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use mvf_contract::validate::is_valid_id;
use mvf_management::detach::spawn_detached;
use mvf_management::{Client, Instance, list, runtime_dir};
use mvf_storage::Digest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::report::{self, Report};
use super::{bundle, project};

/// One installed version and the site config it runs with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Installed {
    /// Directory name under `versions/`.
    pub key: String,
    pub version: String,
    /// The text of the site file, if the line has one.
    #[serde(default)]
    pub site: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub limits: LineLimits,
    /// Restarts in a row that did not last.
    #[serde(default)]
    pub failures: u32,
    /// When the last start was tried, in milliseconds since the epoch.
    #[serde(default)]
    pub last_start_ms: u64,
    pub current: Option<Installed>,
    pub previous: Option<Installed>,
    /// Config changes, oldest first; its length is the config version.
    #[serde(default)]
    pub history: Vec<Change>,
    /// A version installed to be activated later, and when (milliseconds since the epoch).
    #[serde(default)]
    pub pending: Option<(Installed, u64)>,
    /// Whether the line should be running.
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub pid: Option<u32>,
    /// Why the last install failed, while nothing is installed.
    #[serde(default)]
    pub failure: Option<String>,
    /// Installed version of each bundle the fleet server sent, by the bundle's digest: going back
    /// to a kept one needs no download.
    #[serde(default)]
    pub bundles: BTreeMap<String, String>,
}

/// What a line may use; kept with the line, not with a version.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct LineLimits {
    pub memory_mib: Option<u64>,
    pub cpus: Option<u32>,
    pub priority: Option<String>,
    pub deadline_ms: Option<u64>,
    pub disk_quota_mib: Option<u64>,
}

/// Restarts in a row after which a line is reported failed and left alone.
const MAX_FAILURES: u32 = 5;
/// A line that ran this long had a good start.
const STABLE: Duration = Duration::from_secs(600);
const DEFAULT_QUOTA_MIB: u64 = 4096;

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// The digest of every file of a directory, by its path in it.
fn digests(dir: &Path) -> BTreeMap<String, String> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, out);
            } else if let Ok(bytes) = std::fs::read(&path)
                && let Ok(name) = path.strip_prefix(root)
            {
                let name = name.to_string_lossy().replace('\\', "/");
                out.insert(name, Digest::of(&bytes).to_string());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// Renames a folder that was just written. On Windows a virus scanner may still hold one of its
/// files for a while, which refuses the rename.
fn rename_patiently(from: &Path, to: &Path) -> Result<(), String> {
    let until = Instant::now() + Duration::from_secs(180);
    loop {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e)
                if Instant::now() < until && e.kind() == std::io::ErrorKind::PermissionDenied =>
            {
                std::thread::sleep(Duration::from_secs(2));
            }
            Err(e) => return Err(format!("{}: {e}", to.display())),
        }
    }
}

/// The size of a directory's files.
fn size_of(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => size_of(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

/// One config change: who, when, what, and the site config before it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    pub at_ms: u64,
    pub who: String,
    pub field: String,
    pub old: Value,
    pub new: Value,
    /// Never shown again once set.
    #[serde(default)]
    pub secret: bool,
    before: Option<String>,
}

const HIDDEN: &str = "(secret)";

/// A line's state, as `mvf agent status` reports it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub name: String,
    /// `running`, `starting`, `stopped`, `down` or `failed`.
    pub state: String,
    pub version: Option<String>,
    pub previous: Option<String>,
    pub config_version: usize,
    /// Frames per second the sources deliver.
    pub source_fps: Option<f64>,
    /// Results per second that reach the end of the graph.
    pub result_fps: Option<f64>,
    /// Slowest node's p99 latency, in microseconds.
    pub p99_us: Option<u64>,
    pub deadline_misses: u64,
    /// Cycles since the start in which a node's fallback stood in for a result.
    pub fallbacks: u64,
    pub disk_mib: u64,
    pub over_quota: bool,
    /// Why the last install failed.
    pub error: Option<String>,
    /// An install, rollback or activation that is running or failed, in one line.
    pub install: Option<String>,
    /// The last of those with its steps and how long each took ([`report::view`]).
    pub progress: Option<Value>,
    /// What each node did with each event topic since the line started.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<EventCount>,
}

/// One line of [`Status::events`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventCount {
    pub topic: String,
    pub node: String,
    pub published: u64,
    pub delivered: u64,
    pub refused: u64,
    pub dropped: u64,
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}: {}; version {}; previous {}",
            self.name,
            self.state,
            self.version.as_deref().unwrap_or("none"),
            self.previous.as_deref().unwrap_or("none")
        )?;
        if let (Some(source), Some(result)) = (self.source_fps, self.result_fps) {
            write!(f, "; camera {source:.1}/s, results {result:.1}/s")?;
        }
        if let Some(p99) = self.p99_us {
            write!(f, ", p99 {:.1} ms", p99 as f64 / 1000.0)?;
        }
        if self.deadline_misses > 0 {
            write!(f, ", {} deadlines missed", self.deadline_misses)?;
        }
        if self.fallbacks > 0 {
            write!(f, ", {} results stood in by a fallback", self.fallbacks)?;
        }
        let lost: u64 = self.events.iter().map(|e| e.refused + e.dropped).sum();
        if lost > 0 {
            write!(f, ", {lost} events refused or dropped")?;
        }
        if let Some(install) = &self.install {
            let first = install.lines().next().unwrap_or_default();
            write!(f, "; {first}")?;
        }
        if self.over_quota {
            write!(f, "; over its disk quota ({} MiB)", self.disk_mib)?;
        }
        if let Some(error) = &self.error {
            write!(
                f,
                "\n  the last install failed: {error}\n  read it with `mvf agent logs {0}`; drop the line with `mvf agent remove {0}`",
                self.name
            )?;
        }
        Ok(())
    }
}

/// What a Windows exit code of a crashed process means. A crash writes no log of its own.
fn crash_hint(code: Option<i32>) -> &'static str {
    match code.map(|c| c as u32) {
        Some(0xc000_0005) if cfg!(windows) => {
            ": the process crashed (access violation). The Windows Application event log names the module that failed"
        }
        Some(0xc000_0135) if cfg!(windows) => ": a DLL it needs was not found",
        _ => "",
    }
}

/// Where lines are installed: `MVF_DEPLOY_DIR`, else `~/.mvf/lines`.
pub fn home() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn root() -> PathBuf {
    std::env::var_os("MVF_DEPLOY_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            home.join(".mvf").join("lines")
        })
}

/// The registered runtime of process `pid`, if it answers.
fn registered(pid: u32) -> Option<(Instance, Value)> {
    let instance = list(&runtime_dir().ok()?)
        .into_iter()
        .find(|i| i.pid == pid)?;
    let (_, snapshot) = Client::connect(&instance.endpoint, "mvf-line")
        .and_then(|mut c| c.snapshot())
        .ok()?;
    Some((instance, snapshot))
}

pub struct Line {
    pub name: String,
    dir: PathBuf,
    pub state: State,
    /// Of the operation this value is carrying out, if it reports one.
    report: Option<Report>,
}

fn io(path: &Path) -> impl Fn(std::io::Error) -> String + '_ {
    move |e| format!("{}: {e}", path.display())
}

impl Line {
    /// The line `name`, installed or not yet.
    pub fn open(name: &str) -> Result<Self, String> {
        if !is_valid_id(name) {
            return Err(format!(
                "`{name}` is not a line name (lower-case letters, digits, `-`)"
            ));
        }
        let dir = root().join(name);
        let file = dir.join("state.json");
        let state = match std::fs::read(&file) {
            Ok(bytes) => {
                serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", file.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => State::default(),
            Err(e) => return Err(io(&file)(e)),
        };
        Ok(Self {
            name: name.into(),
            dir,
            state,
            report: None,
        })
    }

    /// Held while a command changes the line, across processes.
    pub fn lock(&self) -> Result<std::fs::File, String> {
        std::fs::create_dir_all(&self.dir).map_err(io(&self.dir))?;
        let path = self.dir.join("lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(io(&path))?;
        file.lock().map_err(io(&path))?;
        Ok(file)
    }

    /// Reads the state again, after waiting for the lock.
    pub fn reload(&mut self) -> Result<(), String> {
        self.state = Self::open(&self.name)?.state;
        Ok(())
    }

    pub fn installed(name: &str) -> Result<Self, String> {
        let line = Self::open(name)?;
        if line.state.current.is_none() {
            return Err(match &line.state.failure {
                Some(why) => format!(
                    "`{name}` is not installed: the last install failed: {why}\nread it with `mvf agent logs {name}`, then add it again"
                ),
                None => format!("`{name}` is not installed"),
            });
        }
        Ok(line)
    }

    /// The line `name` if anything of it is on this PC, installed or not: what a failed install
    /// leaves can still be seen, stopped and removed.
    pub fn present(name: &str) -> Result<Self, String> {
        let line = Self::open(name)?;
        if !line.dir.join("state.json").is_file() {
            return Err(format!("there is no line `{name}`"));
        }
        Ok(line)
    }

    fn save(&self) -> Result<(), String> {
        let file = self.dir.join("state.json");
        let partial = self.dir.join("state.json.part");
        let bytes = serde_json::to_vec_pretty(&self.state).map_err(|e| e.to_string())?;
        std::fs::write(&partial, bytes).map_err(io(&partial))?;
        std::fs::rename(&partial, &file).map_err(io(&file))
    }

    pub fn log_path(&self) -> PathBuf {
        self.dir.join("line.log")
    }

    fn version_dir(&self, key: &str) -> PathBuf {
        self.dir.join("versions").join(key)
    }

    /// Unpacks `file` beside the installed versions. Nothing that runs is touched; a failure or an
    /// interruption leaves only a directory that the next install removes.
    /// What counts against the line's quota: not the version kept for rollback, which the next
    /// update replaces, and not an install that is not finished.
    fn used_mib(&self) -> u64 {
        let spare = self
            .state
            .previous
            .as_ref()
            .filter(|p| self.state.current.as_ref().is_none_or(|c| c.key != p.key))
            .map_or(0, |p| size_of(&self.version_dir(&p.key)));
        let unfinished: u64 = self.unfinished().iter().map(|p| size_of(p)).sum();
        size_of(&self.dir).saturating_sub(spare + unfinished) / (1024 * 1024)
    }

    fn unfinished(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.dir.join("versions"))
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".part"))
            .map(|e| e.path())
            .collect()
    }

    /// Removes what an install that failed left behind. Only under the line's lock.
    fn drop_unfinished(&self) {
        for path in self.unfinished() {
            let _ = std::fs::remove_dir_all(path);
        }
    }

    /// Begins an install's report before its bundle is on this PC: the download is its first step.
    pub fn downloading(&mut self) {
        self.report = Some(Report::begin(&self.dir, "install"));
        self.step("download");
    }

    /// Bytes of the bundle that have arrived, of how many.
    pub fn downloaded(&mut self, bytes: u64, all: u64) {
        if let Some(report) = &mut self.report {
            report.advance(0, 0, bytes, all);
        }
    }

    pub fn download_failed(&mut self, error: &str) {
        if let Some(report) = self.report.take() {
            report.finish(Some(error));
        }
    }

    fn step(&mut self, name: &str) {
        if let Some(report) = &mut self.report {
            report.step(name);
        }
    }

    /// Runs `work`, keeping a report of its steps for `status`.
    fn reported(
        &mut self,
        action: &str,
        work: impl FnOnce(&mut Self) -> Result<String, String>,
    ) -> Result<String, String> {
        // A download may have begun it.
        if self.report.is_none() {
            self.report = Some(Report::begin(&self.dir, action));
        }
        let result = work(self);
        if let Some(report) = self.report.take() {
            report.finish(result.as_ref().err().map(String::as_str));
        }
        result
    }

    /// Reads the whole bundle once, reporting how far it is.
    fn read_reported(
        &mut self,
        file: &Path,
        into: Option<&Path>,
    ) -> Result<bundle::Manifest, String> {
        let base = self.have();
        let report = &mut self.report;
        bundle::read_counting(file, into, &base, &mut |done, all, read, bytes| {
            if let Some(report) = report {
                report.advance(done, all, read, bytes);
            }
        })
    }

    /// The current, previous and waiting versions.
    fn kept(&self) -> Vec<&Installed> {
        let pending = self.state.pending.as_ref().map(|p| &p.0);
        [
            self.state.current.as_ref(),
            self.state.previous.as_ref(),
            pending,
        ]
        .into_iter()
        .flatten()
        .collect()
    }

    fn files_list(&self, key: &str) -> PathBuf {
        self.dir.join("versions").join(format!("{key}.files.json"))
    }

    /// Where a file with each digest is, in the versions kept on this PC: an update need not bring
    /// those again. A version installed by an earlier `mvf` has no list, so it is read once.
    pub fn have(&self) -> BTreeMap<String, PathBuf> {
        let mut have = BTreeMap::new();
        for installed in self.kept() {
            let home = self.version_dir(&installed.key);
            if !home.is_dir() {
                continue;
            }
            let list = self.files_list(&installed.key);
            let files: BTreeMap<String, String> = std::fs::read(&list)
                .ok()
                .and_then(|b| serde_json::from_slice(&b).ok())
                .unwrap_or_else(|| {
                    let files = digests(&home);
                    if let Ok(text) = serde_json::to_vec(&files) {
                        // Only saves reading them again.
                        let _ = std::fs::write(&list, text);
                    }
                    files
                });
            for (name, digest) in files {
                have.entry(digest).or_insert_with(|| home.join(name));
            }
        }
        have
    }

    /// The digests of [`Line::have`], as a sender asks for them: hex, one a line.
    pub fn have_text(&self) -> String {
        self.have()
            .keys()
            .take(bundle::MOST_DIGESTS)
            .map(|d| d.trim_start_matches("sha256:"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Goes to the kept version that came from the fleet bundle `digest`, without its files being
    /// sent again. `None` when it is not on this PC.
    pub fn reinstate(
        &mut self,
        digest: &str,
        site: Option<&str>,
        start: bool,
    ) -> Option<Result<String, String>> {
        let key = self.state.bundles.get(digest)?;
        let mut next = self.kept().into_iter().find(|i| &i.key == key)?.clone();
        if !self.version_dir(key).is_dir() {
            return None;
        }
        // As after unpacking it: the line keeps its site config unless another came with this.
        next.site = site
            .map(str::to_string)
            .or_else(|| self.state.current.as_ref().and_then(|c| c.site.clone()));
        self.state.failures = 0;
        if self.state.current.as_ref() == Some(&next) {
            return Some(Ok(format!("{}: already there", self.name)));
        }
        Some(self.reported("rollback", |line| line.activate(next, start)))
    }

    /// Notes which version the fleet bundle `digest` became.
    pub fn came_from(&mut self, digest: &str) -> Result<(), String> {
        let Some(key) = self.state.current.as_ref().map(|c| c.key.clone()) else {
            return Ok(());
        };
        let kept: Vec<String> = self.kept().iter().map(|i| i.key.clone()).collect();
        self.state.bundles.retain(|_, k| kept.contains(k));
        self.state.bundles.insert(digest.into(), key);
        self.save()
    }

    /// Unpacks `file` beside the installed versions. Nothing that runs is touched; a failure or an
    /// interruption leaves only a directory that the next install removes.
    fn unpack(&mut self, file: &Path, trusted: &[String]) -> Result<Installed, String> {
        self.step("check");
        let manifest = self.read_reported(file, None)?;
        if let Some(report) = &mut self.report {
            report.version(&manifest.version);
        }
        bundle::trust(file, &manifest, trusted)?;
        let (os, arch) = bundle::platform();
        if (manifest.os.as_str(), manifest.arch.as_str()) != (os, arch) {
            return Err(format!(
                "this bundle is for {}-{}; this PC is {os}-{arch}",
                manifest.os, manifest.arch
            ));
        }
        let digest =
            Digest::of(&serde_json::to_vec(&manifest).map_err(|e| e.to_string())?).to_string();
        let key = format!("{}-{}", manifest.version, &digest[7..15]);
        let versions = self.dir.join("versions");
        std::fs::create_dir_all(&versions).map_err(io(&versions))?;
        self.drop_unfinished();
        let home = self.version_dir(&key);
        if !home.is_dir() {
            let partial = versions.join(format!("{key}.part"));
            self.step("unpack");
            // The file is read again: what is unpacked must be what was checked and signed.
            if self.read_reported(file, Some(&partial))? != manifest {
                let _ = std::fs::remove_dir_all(&partial);
                return Err("the bundle changed while it was being installed".into());
            }
            self.step("finalize");
            rename_patiently(&partial, &home)?;
            let list = self.files_list(&key);
            let text = serde_json::to_vec(&manifest.files).map_err(|e| e.to_string())?;
            std::fs::write(&list, text).map_err(io(&list))?;
        }
        Ok(Installed {
            key,
            version: manifest.version,
            site: None,
        })
    }

    /// Writes the site file of `installed` and returns its path.
    fn site_file(&self, installed: &Installed) -> Result<Option<PathBuf>, String> {
        let Some(text) = &installed.site else {
            return Ok(None);
        };
        let file = self
            .dir
            .join("versions")
            .join(format!("{}.site.yaml", installed.key));
        std::fs::write(&file, text).map_err(io(&file))?;
        Ok(Some(file))
    }

    /// Everything that can be checked while the running version keeps running.
    fn preflight(&self, installed: &Installed) -> Result<(), String> {
        let home = self.version_dir(&installed.key);
        let site = self.site_file(installed)?;
        project::compile(&home.join(project::PROJECT_FILE), site.as_deref())
            .map(|_| ())
            .map_err(String::from)
    }

    pub fn is_running(&self) -> bool {
        self.state.pid.is_some_and(|p| registered(p).is_some())
    }

    fn log_since(&self, offset: u64) -> String {
        let text = std::fs::read(self.log_path()).unwrap_or_default();
        let start = usize::try_from(offset).unwrap_or(0).min(text.len());
        let text = String::from_utf8_lossy(&text[start..]);
        let lines: Vec<&str> = text.lines().collect();
        lines[lines.len().saturating_sub(20)..].join("\n")
    }

    /// The command that runs `installed`.
    fn command(&self, installed: &Installed) -> Result<Command, String> {
        let mut command = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
        command.arg("run").arg(self.version_dir(&installed.key));
        // Every line can be watched: state and timing of each node. What a node produced only
        // leaves for the nodes named below or in the project's `egress` section.
        command.arg("--egress");
        if let Some(rule) = super::settings::load()?
            .collect
            .and_then(|c| c.lines.get(&self.name).cloned())
        {
            for node in &rule.nodes {
                command.args(["--egress-node", node]);
            }
        }
        let limits = &self.state.limits;
        for (flag, value) in [
            (
                "--limit-memory-mib",
                limits.memory_mib.map(|v| v.to_string()),
            ),
            ("--limit-cpus", limits.cpus.map(|v| v.to_string())),
            ("--priority", limits.priority.clone()),
            ("--deadline-ms", limits.deadline_ms.map(|v| v.to_string())),
        ] {
            if let Some(value) = value {
                command.args([flag, &value]);
            }
        }
        command
            .arg("--manage")
            .arg("--bindings")
            .arg(self.dir.join("bindings.json"))
            .arg("--audit")
            .arg(self.dir.join("audit.jsonl"));
        if let Some(site) = self.site_file(installed)? {
            command.arg("--site").arg(site);
        }
        Ok(command)
    }

    /// Starts the engine on the current version and waits until every node is ready.
    pub fn start(&mut self) -> Result<(), String> {
        if self.is_running() {
            return Ok(());
        }
        let installed = self
            .state
            .current
            .clone()
            .ok_or_else(|| format!("`{}` is not installed", self.name))?;
        let log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_path())
            .map_err(io(&self.log_path()))?;
        let offset = log.metadata().map(|m| m.len()).unwrap_or(0);
        let mut command = self.command(&installed)?;
        command
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|e| e.to_string())?)
            .stderr(log);
        let mut child = spawn_detached(&mut command).map_err(|e| e.to_string())?;
        self.state.pid = Some(child.id());
        self.state.running = true;
        self.save()?;
        let ready = self.wait_ready(&installed, &mut child);
        if ready.is_err() {
            let _ = child.kill();
            let _ = child.wait();
            self.state.pid = None;
            self.save()?;
        }
        ready.map_err(|why| format!("{why}:\n{}", self.log_since(offset)))
    }

    fn wait_ready(&self, installed: &Installed, child: &mut Child) -> Result<(), String> {
        let manifest = self.version_dir(&installed.key).join(bundle::MANIFEST);
        // Written by `unpack` from the archive's first entry, so read the budget from the nodes.
        let seconds = std::fs::read(manifest)
            .ok()
            .and_then(|b| serde_json::from_slice::<bundle::Manifest>(&b).ok())
            .map_or(600, |m| m.ready_seconds);
        let budget = std::env::var("MVF_READY_SECONDS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(seconds);
        let deadline = Instant::now() + Duration::from_secs(budget);
        loop {
            if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
                return if status.success() {
                    Ok(())
                } else {
                    Err(format!(
                        "the line did not start ({status}){}",
                        crash_hint(status.code())
                    ))
                };
            }
            if registered(child.id()).is_some_and(|(_, s)| s["status"] == "running") {
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(format!("not ready within {budget} s"));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Stops the engine, if it runs. The line stays installed.
    pub fn stop(&mut self) -> Result<bool, String> {
        let found = self.state.pid.and_then(|p| registered(p).map(|r| (p, r.0)));
        self.state.running = false;
        let Some((pid, instance)) = found else {
            self.state.pid = None;
            self.save()?;
            return Ok(false);
        };
        let reply = Client::connect(&instance.endpoint, "mvf-line")
            .and_then(|mut c| c.command(&format!("stop-{pid}"), "stop", json!({}), Some(60_000)))
            .map_err(|e| e.to_string())?;
        // The engine removes its registration once its nodes have stopped.
        let deadline = Instant::now() + Duration::from_secs(60);
        while registered(pid).is_some() {
            if Instant::now() > deadline {
                return Err(format!("`{}` did not stop: {reply}", self.name));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        self.state.pid = None;
        self.save()?;
        Ok(true)
    }

    /// Removes versions that are neither current nor previous.
    fn retain(&self) {
        let pending = self.state.pending.as_ref().map(|p| p.0.clone());
        let keep: Vec<&str> = [&self.state.current, &self.state.previous, &pending]
            .into_iter()
            .flatten()
            .map(|i| i.key.as_str())
            .collect();
        let versions = self.dir.join("versions");
        for entry in std::fs::read_dir(versions).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let key = name
                .strip_suffix(".site.yaml")
                .or_else(|| name.strip_suffix(".files.json"))
                .unwrap_or(&name);
            if !keep.contains(&key) {
                if entry.path().is_dir() {
                    let _ = std::fs::remove_dir_all(entry.path());
                } else {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }

    /// Makes `next` the current version and, when `start` is set, runs it. A version that does not
    /// become ready is abandoned and the one before it runs again, with its own site config.
    fn activate(&mut self, next: Installed, start: bool) -> Result<String, String> {
        if let Some(report) = &mut self.report {
            report.version(&next.version);
        }
        self.step("preflight");
        self.preflight(&next)
            .map_err(|e| format!("preflight failed; nothing was changed:\n{e}"))?;
        let was_running = self.is_running();
        let before = self.state.current.clone();
        if was_running {
            self.step("stop");
            self.stop()?;
        }
        self.state.current = Some(next.clone());
        let version = next.version;
        if !start {
            self.state.previous = before;
            self.save()?;
            self.retain();
            return Ok(format!("{}: {version} installed", self.name));
        }
        self.step("start");
        match self.start() {
            Ok(()) => {
                self.state.previous = before;
                self.state.failure = None;
                self.save()?;
                self.retain();
                Ok(format!("{}: {version} running", self.name))
            }
            Err(why) => {
                self.state.current = before.clone();
                self.state.running = was_running;
                // The first line says what happened; the rest is in the line's log.
                self.state.failure = before
                    .is_none()
                    .then(|| why.lines().next().unwrap_or_default().to_string());
                self.save()?;
                // Nothing of the version that did not start stays on disk.
                self.retain();
                if was_running && before.is_some() {
                    self.step("restore");
                }
                let back = match before {
                    Some(old) if was_running => match self.start() {
                        Ok(()) => format!("rolled back: {} is running again", old.version),
                        Err(e) => format!("rollback to {} failed too: {e}", old.version),
                    },
                    Some(old) => format!("{} stays installed, stopped", old.version),
                    None => "nothing is installed".into(),
                };
                self.retain();
                Err(format!("{}: {version} failed; {back}\n{why}", self.name))
            }
        }
    }

    /// Installs a bundle and activates it. Without `site` or limits the line keeps its own.
    pub fn apply(
        &mut self,
        file: &Path,
        site: Option<&str>,
        trusted: &[String],
        start: bool,
        limits: LineLimits,
        at_ms: Option<u64>,
    ) -> Result<String, String> {
        std::fs::create_dir_all(&self.dir).map_err(io(&self.dir))?;
        self.reported("install", |line| {
            line.apply_bundle(file, site, trusted, start, limits, at_ms)
        })
    }

    fn apply_bundle(
        &mut self,
        file: &Path,
        site: Option<&str>,
        trusted: &[String],
        start: bool,
        limits: LineLimits,
        at_ms: Option<u64>,
    ) -> Result<String, String> {
        let quota = limits
            .disk_quota_mib
            .or(self.state.limits.disk_quota_mib)
            .unwrap_or(DEFAULT_QUOTA_MIB);
        self.drop_unfinished();
        let used = self.used_mib();
        if used > quota {
            return Err(format!(
                "`{}` already uses {used} MiB of its {quota} MiB",
                self.name
            ));
        }
        let mut next = self.unpack(file, trusted)?;
        next.site = site
            .map(str::to_string)
            .or_else(|| self.state.current.as_ref().and_then(|c| c.site.clone()));
        let changed = limits != LineLimits::default() && limits != self.state.limits;
        if changed {
            self.state.limits = limits;
        }
        self.state.failures = 0;
        if let Some(at) = at_ms {
            self.step("preflight");
            self.preflight(&next)
                .map_err(|e| format!("preflight failed; nothing was changed:\n{e}"))?;
            let version = next.version.clone();
            self.state.pending = Some((next, at));
            self.save()?;
            return Ok(format!("{}: {version} waits to be activated", self.name));
        }
        if self.state.current.as_ref() == Some(&next) && !changed {
            if start {
                self.start()?;
            }
            return Ok(format!(
                "{}: {} is already installed, nothing changed",
                self.name, next.version
            ));
        }
        self.activate(next, start)
    }

    /// Back to the previous version and its site config.
    pub fn rollback(&mut self) -> Result<String, String> {
        let previous = self
            .state
            .previous
            .clone()
            .ok_or_else(|| format!("`{}` has no previous version", self.name))?;
        let start = self.state.running;
        self.reported("rollback", |line| line.activate(previous, start))
    }

    pub fn status(&self) -> Status {
        let version = |i: &Option<Installed>| i.as_ref().map(|i| i.version.clone());
        let running = self.state.pid.and_then(registered);
        let state = match (&running, self.state.running) {
            (Some((_, s)), _) => s["status"].as_str().unwrap_or("running").to_string(),
            (None, true) if self.state.failures >= MAX_FAILURES => "failed".into(),
            (None, true) => "down".into(),
            (None, false) if self.state.current.is_none() => "failed".into(),
            (None, false) => "stopped".into(),
        };
        let disk_mib = self.used_mib();
        let progress = report::view(&self.dir);
        let mut status = Status {
            name: self.name.clone(),
            state,
            version: version(&self.state.current),
            previous: version(&self.state.previous),
            config_version: self.state.history.len(),
            source_fps: None,
            result_fps: None,
            p99_us: None,
            deadline_misses: 0,
            fallbacks: 0,
            error: self
                .state
                .failure
                .clone()
                .filter(|_| self.state.current.is_none()),
            disk_mib,
            install: progress.as_ref().and_then(report::summary),
            progress,
            events: Vec::new(),
            over_quota: disk_mib
                > self
                    .state
                    .limits
                    .disk_quota_mib
                    .unwrap_or(DEFAULT_QUOTA_MIB),
        };
        if let Some((_, snapshot)) = &running {
            health(snapshot, &mut status);
        }
        status
    }

    /// The report of the running or last operation ([`report::view`]), or null.
    pub fn progress(&self) -> Value {
        report::view(&self.dir).unwrap_or_default()
    }

    /// What the running engine uses.
    pub fn resources(&self) -> Result<Value, String> {
        let pid = self.state.pid;
        let (pid, snapshot) = pid
            .and_then(|p| registered(p).map(|(_, s)| (p, s)))
            .ok_or_else(|| format!("`{}` is not running", self.name))?;
        super::resources::measure(pid, &snapshot)
    }

    /// The management endpoint of the running engine.
    pub fn endpoint(&self) -> Option<String> {
        self.state.pid.and_then(registered).map(|(i, _)| i.endpoint)
    }

    /// What every collected record of this line carries.
    pub fn collection_identity(
        &self,
        site: &str,
        device: &str,
    ) -> Option<(String, serde_json::Map<String, Value>)> {
        let version = self.state.current.as_ref()?.version.clone();
        let identity = json!({
            "site": site,
            "device": device,
            "line": self.name,
            "bundleVersion": version,
            "configVersion": self.state.history.len(),
        });
        Some((self.endpoint()?, identity.as_object()?.clone()))
    }

    fn site_document(&self) -> Result<Value, String> {
        let text = self.state.current.as_ref().and_then(|c| c.site.as_deref());
        Ok(match text {
            Some(text) => mvf_contract::yaml::parse_value(text, &Default::default())
                .map_err(|e| format!("the site config: {e}"))?,
            None => json!({}),
        })
    }

    /// The config of this PC: the project's, with the site config over it. Secrets are not shown.
    pub fn config(&self) -> Result<String, String> {
        let installed = self
            .state
            .current
            .as_ref()
            .ok_or_else(|| format!("`{}` is not installed", self.name))?;
        let file = self.version_dir(&installed.key).join(project::PROJECT_FILE);
        let text = std::fs::read_to_string(&file).map_err(io(&file))?;
        let project = mvf_contract::yaml::parse_value(&text, &Default::default())
            .map_err(|e| e.to_string())?;
        let site = self.site_document()?;
        let secret: Vec<&str> = self
            .state
            .history
            .iter()
            .filter(|c| c.secret)
            .map(|c| c.field.as_str())
            .collect();
        let mut nodes = serde_json::Map::new();
        for (id, node) in project["nodes"].as_object().into_iter().flatten() {
            let mut config = node["config"].as_object().cloned().unwrap_or_default();
            config.extend(
                site["nodes"][id]["config"]
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            );
            for (field, value) in &mut config {
                if secret.contains(&format!("{id}.{field}").as_str()) {
                    *value = json!(HIDDEN);
                }
            }
            let live: Vec<&String> = node["bindings"]
                .as_object()
                .into_iter()
                .flat_map(|b| b.keys())
                .collect();
            nodes.insert(id.clone(), json!({ "config": config, "appliesLive": live }));
        }
        let history: Vec<Value> = self
            .state
            .history
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let show = |v: &Value| if c.secret { json!(HIDDEN) } else { v.clone() };
                json!({"version": i + 1, "atMs": c.at_ms, "who": c.who, "field": c.field,
                       "old": show(&c.old), "new": show(&c.new)})
            })
            .collect();
        serde_json::to_string_pretty(&json!({
            "line": self.name,
            "configVersion": self.state.history.len(),
            "nodes": nodes,
            "history": history,
        }))
        .map_err(|e| e.to_string())
    }

    /// Whether `field` of `node` is applied to a running node without restarting the line.
    fn applies_live(&self, node: &str, field: &str) -> bool {
        let Some(installed) = &self.state.current else {
            return false;
        };
        let file = self.version_dir(&installed.key).join(project::PROJECT_FILE);
        std::fs::read_to_string(file)
            .ok()
            .and_then(|t| mvf_contract::yaml::parse_value(&t, &Default::default()).ok())
            .is_some_and(|p| !p["nodes"][node]["bindings"][field].is_null())
    }

    /// Makes `site` the site config of the current version: checked first; applied live when
    /// `live` names a bound field, else by restarting the line, with the old config back if it
    /// does not become ready.
    fn change_site(
        &mut self,
        site: Option<String>,
        live: Option<(&str, &str, &Value)>,
        secret: bool,
    ) -> Result<&'static str, String> {
        let old = self
            .state
            .current
            .clone()
            .ok_or_else(|| format!("`{}` is not installed", self.name))?;
        let next = Installed {
            site,
            ..old.clone()
        };
        if let (Some((node, field, value)), Some(endpoint)) = (live, self.endpoint()) {
            self.preflight(&next)?;
            let reply = Client::connect(&endpoint, "mvf-config")
                .and_then(|mut c| {
                    c.command(
                        &format!("config-{}", now_ms()),
                        "configure",
                        json!({"node": node, "field": field, "value": value, "secret": secret}),
                        Some(30_000),
                    )
                })
                .map_err(|e| e.to_string())?;
            if reply["status"] != "applied" {
                return Err(format!("the line refused the value: {reply}"));
            }
            self.state.current = Some(next);
            self.site_file(&self.state.current.clone().unwrap_or(old))?;
            self.save()?;
            return Ok("applied live");
        }
        self.preflight(&next)
            .map_err(|e| format!("nothing was changed:\n{e}"))?;
        let was_running = self.is_running();
        if was_running {
            self.stop()?;
        }
        self.state.current = Some(next);
        self.save()?;
        if was_running && let Err(why) = self.start() {
            self.state.current = Some(old);
            self.state.running = true;
            self.save()?;
            self.start()?;
            return Err(format!("the line did not start with it; put back:\n{why}"));
        }
        Ok(if was_running {
            "applied with a restart"
        } else {
            "applied; the line is stopped"
        })
    }

    pub fn set_config(
        &mut self,
        node: &str,
        field: &str,
        value: Value,
        secret: bool,
        who: &str,
    ) -> Result<String, String> {
        let mut site = self.site_document()?;
        let before = self.state.current.as_ref().and_then(|c| c.site.clone());
        let old = site["nodes"][node]["config"][field].clone();
        // A field that was ever secret stays one: its earlier values are in this change too.
        let name = format!("{node}.{field}");
        let secret = secret
            || self
                .state
                .history
                .iter()
                .any(|c| c.secret && c.field == name);
        if !site.is_object() {
            site = json!({});
        }
        site["nodes"][node]["config"][field] = value.clone();
        let live = self
            .applies_live(node, field)
            .then_some((node, field, &value));
        // JSON is YAML, and the loader reads it as such.
        let how = self
            .change_site(Some(site.to_string()), live, secret)
            .map_err(|why| match secret {
                // What refuses a value may quote it.
                true => "the value was not accepted; why is not shown for a secret".to_string(),
                false => why,
            })?;
        self.state.history.push(Change {
            at_ms: now_ms(),
            who: who.into(),
            field: format!("{node}.{field}"),
            old,
            new: value,
            secret,
            before,
        });
        self.save()?;
        Ok(format!(
            "{}: {node}.{field} {how}; config version {}",
            self.name,
            self.state.history.len()
        ))
    }

    /// Replaces the whole site config, as one change.
    pub fn replace_site(&mut self, site: &str, who: &str) -> Result<(), String> {
        let before = self.state.current.as_ref().and_then(|c| c.site.clone());
        self.change_site(Some(site.to_string()), None, false)?;
        self.state.history.push(Change {
            at_ms: now_ms(),
            who: who.into(),
            field: "site".into(),
            old: before.clone().map_or(Value::Null, Value::String),
            new: Value::String(site.into()),
            secret: true,
            before,
        });
        self.save()
    }

    /// Undoes the last change, as a new change.
    pub fn revert_config(&mut self, who: &str) -> Result<String, String> {
        let last = self
            .state
            .history
            .last()
            .cloned()
            .ok_or_else(|| format!("`{}` has no config change to revert", self.name))?;
        let before = self.state.current.as_ref().and_then(|c| c.site.clone());
        let how = self.change_site(last.before.clone(), None, last.secret)?;
        self.state.history.push(Change {
            at_ms: now_ms(),
            who: who.into(),
            field: last.field.clone(),
            old: last.new,
            new: last.old,
            secret: last.secret,
            before,
        });
        self.save()?;
        Ok(format!(
            "{}: {} reverted, {how}; config version {}",
            self.name,
            last.field,
            self.state.history.len()
        ))
    }

    /// Activates the version that was installed for later.
    pub fn activate_pending(&mut self) -> Result<String, String> {
        let (next, _) = self
            .state
            .pending
            .take()
            .ok_or_else(|| format!("`{}` has nothing waiting", self.name))?;
        self.save()?;
        self.reported("activation", |line| line.activate(next, true))
    }

    /// Whether the agent should start this line now.
    pub fn wants_restart(&self) -> bool {
        if !self.state.running || self.is_running() || self.state.failures >= MAX_FAILURES {
            return false;
        }
        // 1, 2, 4, 8, 16 seconds after the last try.
        let pause = if self.state.failures == 0 {
            0
        } else {
            1000u64 << (self.state.failures - 1).min(6)
        };
        now_ms().saturating_sub(self.state.last_start_ms) >= pause
    }

    /// Starts a line that should run, counting tries that did not last.
    pub fn restart(&mut self) -> Result<(), String> {
        let lasted = now_ms().saturating_sub(self.state.last_start_ms);
        if Duration::from_millis(lasted) > STABLE {
            self.state.failures = 0;
        }
        self.state.failures += 1;
        self.state.last_start_ms = now_ms();
        self.save()?;
        let result = self.start();
        // `start` marks a line it could not start as not to be restarted by itself; here it is.
        self.state.running = true;
        self.save()?;
        result
    }

    pub fn clear_failure(&mut self) -> Result<(), String> {
        self.state.failures = 0;
        self.save()
    }

    /// Uninstalls the line. Volumes it retained stay where the storage service keeps them.
    pub fn remove(&mut self) -> Result<String, String> {
        self.stop()?;
        let versions = self.dir.join("versions");
        if versions.is_dir() {
            std::fs::remove_dir_all(&versions).map_err(io(&versions))?;
        }
        for name in [
            "state.json",
            "line.log",
            "line.log.1",
            "line.log.2",
            "bindings.json",
            "egress.log",
        ] {
            let _ = std::fs::remove_file(self.dir.join(name));
        }
        Ok(format!(
            "{}: removed; its audit log stays in {}",
            self.name,
            self.dir.display()
        ))
    }
}

/// Camera and result rates from the running graph: what has no data input, and what has no data
/// output.
fn health(snapshot: &Value, status: &mut Status) {
    let edges = snapshot["topology"]["edges"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let touches = |node: &str, end: &str| {
        edges.iter().any(|e| {
            e["kind"] == "data"
                && e[end]
                    .as_str()
                    .is_some_and(|v| v == node || v.starts_with(&format!("{node}.")))
        })
    };
    status.fallbacks = snapshot["fallbacks"].as_u64().unwrap_or(0);
    status.events = Vec::deserialize(&snapshot["events"]).unwrap_or_default();
    let Some(nodes) = snapshot["nodes"].as_object() else {
        return;
    };
    for (id, node) in nodes {
        let rate = node["window"]["perSecond"].as_f64().unwrap_or(0.0);
        if !touches(id, "to") {
            status.source_fps = Some(status.source_fps.unwrap_or(0.0).max(rate));
        }
        if !touches(id, "from") {
            status.result_fps = Some(status.result_fps.unwrap_or(0.0).max(rate));
        }
        if let Some(p99) = node["latencyUs"]["p99"].as_f64() {
            status.p99_us = Some(status.p99_us.unwrap_or(0).max(p99 as u64));
        }
        status.deadline_misses += node["deadlineMisses"].as_u64().unwrap_or(0);
    }
}

/// The names of the lines on this PC, including one whose install failed.
pub fn names() -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(root())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.path().join("state.json").is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}
