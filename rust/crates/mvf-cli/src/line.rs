//! An installed line: its bundle versions side by side, which one is active, the site config that
//! stays across updates, and the engine process that runs it.
//!
//! ```text
//! <root>/<line>/state.json
//! <root>/<line>/versions/<version>-<digest>/     the unpacked bundle
//! <root>/<line>/bindings.json  audit.jsonl  line.log
//! ```

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use mvf_contract::validate::is_valid_id;
use mvf_management::detach::spawn_detached;
use mvf_management::{Client, Instance, list, runtime_dir};
use mvf_storage::Digest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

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
    pub current: Option<Installed>,
    pub previous: Option<Installed>,
    /// Whether the line should be running.
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub pid: Option<u32>,
}

/// Where lines are installed: `MVF_DEPLOY_DIR`, else `~/.mvf/lines`.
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
        })
    }

    pub fn installed(name: &str) -> Result<Self, String> {
        let line = Self::open(name)?;
        if line.state.current.is_none() {
            return Err(format!("`{name}` is not installed"));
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
    fn unpack(&self, file: &Path, trusted: &[String]) -> Result<Installed, String> {
        let manifest = bundle::read(file, None)?;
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
        for entry in std::fs::read_dir(&versions)
            .map_err(io(&versions))?
            .flatten()
        {
            if entry.file_name().to_string_lossy().ends_with(".part") {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
        let home = self.version_dir(&key);
        if !home.is_dir() {
            let partial = versions.join(format!("{key}.part"));
            bundle::read(file, Some(&partial))?;
            std::fs::rename(&partial, &home).map_err(io(&home))?;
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
        project::compile(&home.join(project::PROJECT_FILE), site.as_deref()).map(|_| ())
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
        command
            .arg("run")
            .arg(self.version_dir(&installed.key))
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
                    Err(format!("the line did not start ({status})"))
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
        let keep: Vec<&str> = [&self.state.current, &self.state.previous]
            .into_iter()
            .flatten()
            .map(|i| i.key.as_str())
            .collect();
        let versions = self.dir.join("versions");
        for entry in std::fs::read_dir(versions).into_iter().flatten().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let key = name.strip_suffix(".site.yaml").unwrap_or(&name);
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
        self.preflight(&next)
            .map_err(|e| format!("preflight failed; nothing was changed:\n{e}"))?;
        let was_running = self.is_running();
        let before = self.state.current.clone();
        if was_running {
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
        match self.start() {
            Ok(()) => {
                self.state.previous = before;
                self.save()?;
                self.retain();
                Ok(format!("{}: {version} running", self.name))
            }
            Err(why) => {
                self.state.current = before.clone();
                self.state.running = was_running;
                self.save()?;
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

    /// Installs a bundle and activates it. Without `site` the line keeps its site config.
    pub fn apply(
        &mut self,
        file: &Path,
        site: Option<&Path>,
        trusted: &[String],
        start: bool,
    ) -> Result<String, String> {
        std::fs::create_dir_all(&self.dir).map_err(io(&self.dir))?;
        let mut next = self.unpack(file, trusted)?;
        next.site = match site {
            Some(f) => Some(std::fs::read_to_string(f).map_err(io(f))?),
            None => self.state.current.as_ref().and_then(|c| c.site.clone()),
        };
        if self.state.current.as_ref() == Some(&next) {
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
        self.activate(previous, start)
    }

    pub fn status(&self) -> String {
        let version = |i: &Option<Installed>| {
            i.as_ref()
                .map_or_else(|| "none".to_string(), |i| i.version.clone())
        };
        let running = self.state.pid.and_then(registered);
        let state = match (&running, self.state.running) {
            (Some((_, s)), _) => s["status"].as_str().unwrap_or("running").to_string(),
            (None, true) => "down (should be running)".into(),
            (None, false) => "stopped".into(),
        };
        format!(
            "{}: {state}; version {}; previous {}",
            self.name,
            version(&self.state.current),
            version(&self.state.previous)
        )
    }
}

/// The names of the installed lines.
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
