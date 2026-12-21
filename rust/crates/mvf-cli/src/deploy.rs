//! `mvf deploy …`: named, versioned deployments of container-only pipelines on this machine.
//!
//! A deployment is a directory of immutable **revisions** (pipeline, pinned contracts, artifact
//! files; images live in the store by digest) plus one running engine. Applying a new revision to a
//! running deployment replaces only the nodes that changed, through the engine's own live
//! replacement (prepare → ready → cut over → probation), when the graph's shape is the same;
//! otherwise it restarts the engine. Either way a revision that does not come up is abandoned and
//! the previous one keeps — or resumes — running.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{BufRead, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use clap::Subcommand;
use mvf_contract::validate::is_valid_id;
use mvf_graph::{ExecutionPolicy, PipelineDocument};
use mvf_management::Client;
use mvf_oci::ContentStore;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{PipelineArgs, bundle};

/// Record-name prefix that keeps a deployed revision's image alive in the store, so `mvf image gc`
/// after an update cannot break a rollback.
pub const RETAINED: &str = "mvf-retained/";

#[derive(Debug, Subcommand)]
pub enum DeployCommand {
    /// Create or update a deployment from a pipeline file or an offline bundle, and start it.
    Apply {
        /// Deployment name.
        name: String,
        /// `pipeline.yaml`, or a file made by `mvf bundle create`.
        source: PathBuf,
        /// Module root searched for `<dir>/node.yaml` (repeatable).
        #[arg(long = "modules")]
        modules: Vec<PathBuf>,
        /// Register the revision without starting or updating the engine.
        #[arg(long)]
        no_start: bool,
        /// Extra `mvf run` arguments, kept with the deployment (after `--`), e.g.
        /// `-- --mode pipelined --preview camera`.
        #[arg(last = true)]
        run_args: Vec<String>,
    },
    /// Start a stopped deployment.
    Start {
        /// Deployment name.
        name: String,
    },
    /// Stop a deployment cleanly (its volumes stay).
    Stop {
        /// Deployment name.
        name: String,
    },
    /// Restart the engine, or replace one node's container while the rest keeps running.
    Restart {
        /// Deployment name.
        name: String,
        /// Only this node.
        #[arg(long)]
        node: Option<String>,
    },
    /// Go back to an earlier revision (default: the one before the current).
    Rollback {
        /// Deployment name.
        name: String,
        /// Revision number.
        #[arg(long)]
        to: Option<u64>,
    },
    /// Deployments and their state.
    Ls,
    /// State and history of a deployment.
    Status {
        /// Deployment name.
        name: String,
        /// The raw state and engine snapshot (node counters, latency) as JSON.
        #[arg(long)]
        json: bool,
    },
    /// The deployment's log.
    Logs {
        /// Deployment name.
        name: String,
        /// Only lines of this node.
        #[arg(long)]
        node: Option<String>,
        /// Last N lines.
        #[arg(long, default_value_t = 100)]
        tail: usize,
        /// Keep following.
        #[arg(short, long)]
        follow: bool,
    },
    /// Delete a stopped deployment's revisions and log. Volumes stay; images no other deployment
    /// retains can then be freed with `mvf image rm` and `mvf image gc`.
    Rm {
        /// Deployment name.
        name: String,
    },
}

/// One entry of a deployment's history.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    at_ms: u64,
    action: String,
    revision: u64,
    detail: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct State {
    /// The revision that should run.
    current: u64,
    /// The revision `rollback` returns to.
    previous: Option<u64>,
    /// The revision the running engine was started from (live updates move `current`, not this).
    base: Option<u64>,
    /// Pid of the running engine.
    pid: Option<u32>,
    run_args: Vec<String>,
    history: Vec<Entry>,
}

struct Deployment {
    dir: PathBuf,
    state: State,
}

fn root() -> PathBuf {
    std::env::var_os("MVF_DEPLOYMENTS").map_or_else(
        || {
            super::image::default_store()
                .parent()
                .unwrap_or(Path::new("."))
                .join("deployments")
        },
        PathBuf::from,
    )
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn command_id(kind: &str) -> String {
    format!("deploy-{kind}-{}-{}", std::process::id(), now_ms())
}

/// The nodes that differ between two revisions, or why a live update is impossible.
#[derive(Debug, PartialEq, Eq)]
enum Plan {
    Live(Vec<String>),
    Restart(String),
}

fn plan(
    old: &PipelineDocument,
    new: &PipelineDocument,
    contract_changed: &dyn Fn(&str) -> bool,
) -> Plan {
    let shape = |d: &PipelineDocument| {
        let mut d = d.clone();
        for n in &mut d.spec.nodes {
            if n.primitive.is_none() {
                n.config = None;
            }
        }
        d.metadata.description = None;
        d
    };
    if shape(old) != shape(new) {
        return Plan::Restart("the graph's nodes, edges, volumes or run settings changed".into());
    }
    Plan::Live(
        old.spec
            .nodes
            .iter()
            .zip(&new.spec.nodes)
            .filter(|(a, b)| {
                a.primitive.is_none() && (a.config != b.config || contract_changed(&a.id))
            })
            .map(|(a, _)| a.id.clone())
            .collect(),
    )
}

impl Deployment {
    fn open(name: &str) -> Result<Self, String> {
        if !is_valid_id(name) {
            return Err(format!("`{name}` is not a valid deployment name"));
        }
        let dir = root().join(name);
        let state = match std::fs::read_to_string(dir.join("state.json")) {
            Ok(t) => serde_json::from_str(&t).map_err(|e| format!("{name}: state.json: {e}"))?,
            Err(_) => State::default(),
        };
        Ok(Self { dir, state })
    }

    fn existing(name: &str) -> Result<Self, String> {
        let d = Self::open(name)?;
        if d.state.current == 0 {
            return Err(format!("no deployment `{name}` (see `mvf deploy ls`)"));
        }
        Ok(d)
    }

    fn save(&self) -> Result<(), String> {
        let tmp = self.dir.join(".state.json.tmp");
        let text = serde_json::to_vec_pretty(&self.state).map_err(|e| e.to_string())?;
        std::fs::create_dir_all(&self.dir)
            .and_then(|()| std::fs::write(&tmp, text))
            .and_then(|()| std::fs::rename(&tmp, self.dir.join("state.json")))
            .map_err(|e| format!("{}: {e}", self.dir.display()))
    }

    fn record(&mut self, action: &str, revision: u64, detail: impl Into<String>) {
        self.state.history.push(Entry {
            at_ms: now_ms(),
            action: action.into(),
            revision,
            detail: detail.into(),
        });
    }

    fn stopped(&mut self) -> Result<(), String> {
        self.state.pid = None;
        self.state.base = None;
        self.save()
    }

    fn revision_dir(&self, n: u64) -> PathBuf {
        self.dir.join("revisions").join(n.to_string())
    }

    fn revisions(&self) -> Vec<u64> {
        std::fs::read_dir(self.dir.join("revisions"))
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().to_string_lossy().parse().ok())
            .collect()
    }

    fn log_path(&self) -> PathBuf {
        self.dir.join("mvf.log")
    }

    fn document(&self, n: u64) -> Result<PipelineDocument, String> {
        let path = self.revision_dir(n).join("pipeline.yaml");
        let text =
            std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        mvf_graph::parse_document(&text).map_err(|e| e.to_string())
    }

    fn contract(&self, revision: u64, node: &str) -> Option<mvf_contract::NodeContract> {
        let path = self
            .revision_dir(revision)
            .join(format!("contracts/{node}.yaml"));
        mvf_contract::parse_contract(&std::fs::read_to_string(path).ok()?).ok()
    }

    /// The endpoint of this deployment's engine, when it is alive.
    fn endpoint(&self) -> Option<String> {
        let pid = self.state.pid?;
        let dir = mvf_management::runtime_dir().ok()?;
        mvf_management::list(&dir)
            .into_iter()
            .find(|i| i.pid == pid)
            .map(|i| i.endpoint)
            .filter(|e| Client::connect(e, "mvf-deploy").is_ok())
    }

    /// Stores a new revision; returns its number and whether it differs from the current one.
    fn add_revision(
        &mut self,
        source: &Path,
        modules: Vec<PathBuf>,
    ) -> Result<(u64, bool), String> {
        let store = ContentStore::open(super::image::default_store()).map_err(|e| e.to_string())?;
        let revisions = self.dir.join("revisions");
        std::fs::create_dir_all(&revisions).map_err(|e| e.to_string())?;
        let next = self.revisions().into_iter().max().unwrap_or(0) + 1;
        let tmp = revisions.join(format!(".{next}.tmp"));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
        let images = fill(&tmp, source, modules, &store).inspect_err(|_| {
            let _ = std::fs::remove_dir_all(&tmp);
        })?;
        if self.state.current != 0 && tree(&tmp) == tree(&self.revision_dir(self.state.current)) {
            let _ = std::fs::remove_dir_all(&tmp);
            return Ok((self.state.current, false));
        }
        for mut r in images {
            r.name = format!("{RETAINED}{}", r.manifest.digest.hex());
            store.save_record(&r).map_err(|e| e.to_string())?;
        }
        std::fs::rename(&tmp, self.revision_dir(next)).map_err(|e| e.to_string())?;
        Ok((next, true))
    }

    /// Starts the engine on `revision` and waits until every node is ready (the engine registers
    /// its endpoint before starting nodes and reports `running` once they are up).
    fn start(&mut self, revision: u64) -> Result<(), String> {
        if self.endpoint().is_some() {
            return Err("already running".into());
        }
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let mut log = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.log_path())
            .map_err(|e| format!("{}: {e}", self.log_path().display()))?;
        let _ = writeln!(log, "--- revision {revision} ---");
        let offset = log.metadata().map(|m| m.len()).unwrap_or(0);
        let mut command = Command::new(exe);
        command
            .arg("run")
            .arg(self.revision_dir(revision).join("pipeline.yaml"))
            .arg("--manage")
            .arg("--bindings")
            .arg(self.dir.join("bindings.json"))
            .arg("--audit")
            .arg(self.dir.join("audit.jsonl"))
            .args(&self.state.run_args)
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|e| e.to_string())?)
            .stderr(log);
        // Its own process group: a Ctrl+C in the operator's terminal must not reach it.
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        let mut child = command.spawn().map_err(|e| e.to_string())?;
        self.state.pid = Some(child.id());
        self.state.base = Some(revision);
        self.save()?;
        let budget = self.readiness_budget(revision)?;
        let deadline = Instant::now() + budget;
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                self.stopped()?;
                // A bounded pipeline may finish before anyone looks.
                if status.success() {
                    return Ok(());
                }
                return Err(format!(
                    "the engine exited ({status}) while starting:\n{}",
                    self.log_since(offset)
                ));
            }
            if let Some(e) = self.endpoint()
                && let Ok((_, s)) = Client::connect(&e, "mvf-deploy").and_then(|mut c| c.snapshot())
                && s["status"] == "running"
            {
                return Ok(());
            }
            if Instant::now() > deadline {
                let _ = child.kill();
                let _ = child.wait();
                self.stopped()?;
                return Err(format!(
                    "not ready within {} s:\n{}",
                    budget.as_secs(),
                    self.log_since(offset)
                ));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Nodes start one after the other, each within its own contract's budget.
    fn readiness_budget(&self, revision: u64) -> Result<Duration, String> {
        let ms: u64 = self
            .document(revision)?
            .spec
            .nodes
            .iter()
            .filter_map(|n| self.contract(revision, &n.id))
            .map(|c| c.spec.lifecycle.readiness_timeout_ms)
            .sum();
        Ok(Duration::from_millis(ms + 10_000))
    }

    fn log_since(&self, offset: u64) -> String {
        let mut text = String::new();
        if let Ok(mut f) = std::fs::File::open(self.log_path()) {
            let _ = f.seek(SeekFrom::Start(offset));
            let _ = f.read_to_string(&mut text);
        }
        let lines: Vec<&str> = text.lines().collect();
        lines[lines.len().saturating_sub(20)..].join("\n")
    }

    fn stop(&mut self) -> Result<bool, String> {
        let Some(endpoint) = self.endpoint() else {
            self.stopped()?;
            return Ok(false);
        };
        let pid = self.state.pid;
        let reply = Client::connect(&endpoint, "mvf-deploy")
            .and_then(|mut c| c.command(&command_id("stop"), "stop", json!({}), Some(60_000)))
            .map_err(|e| e.to_string())?;
        // The engine deletes its containers after the last cycle; wait for the process itself.
        let deadline = Instant::now() + Duration::from_secs(60);
        while pid.is_some_and(process_alive) {
            if Instant::now() > deadline {
                return Err(format!("the engine did not stop: {reply}"));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        self.stopped()?;
        Ok(true)
    }

    /// Ends the probation of `node`, if it is in one: an operator who asks for another change has
    /// seen enough. Returns to the previous generation, which is still warm, when `back` is set.
    fn end_probation(&self, endpoint: &str, node: &str, back: bool) -> bool {
        let command = if back { "rollback" } else { "commit" };
        Client::connect(endpoint, "mvf-deploy")
            .and_then(|mut c| {
                c.command(
                    &command_id(node),
                    command,
                    json!({ "node": node }),
                    Some(10_000),
                )
            })
            .is_ok_and(|r| r["status"] == "applied")
    }

    /// Replaces `node` in the running engine with its definition in `revision`.
    fn replace(&self, endpoint: &str, revision: u64, node: &str) -> Result<String, String> {
        match self.try_replace(endpoint, revision, node) {
            Err((code, _)) if code == "replace.in-progress" => {
                self.end_probation(endpoint, node, false);
                self.try_replace(endpoint, revision, node)
            }
            other => other,
        }
        .map_err(|(_, message)| message)
    }

    fn try_replace(
        &self,
        endpoint: &str,
        revision: u64,
        node: &str,
    ) -> Result<String, (String, String)> {
        let plain = |m: String| (String::new(), m);
        let base = self
            .state
            .base
            .ok_or_else(|| plain("the running revision is unknown".into()))?;
        let contract = self
            .contract(revision, node)
            .ok_or_else(|| plain(format!("revision {revision} has no node `{node}`")))?;
        // Candidate contracts must come from inside the running package: stage it there.
        let staged = format!(".mvf/staged/r{revision}-{}/{node}.yaml", now_ms());
        bundle::write_file(
            &self.revision_dir(base),
            &staged,
            mvf_container::package::contract_text(&contract).as_bytes(),
        )
        .map_err(plain)?;
        let config = self
            .document(revision)
            .map_err(plain)?
            .spec
            .nodes
            .into_iter()
            .find(|n| n.id == node)
            .and_then(|n| n.config)
            .unwrap_or_default();
        let budget = (contract.spec.lifecycle.readiness_timeout_ms + 5_000).min(60_000);
        let reply = Client::connect(endpoint, "mvf-deploy")
            .and_then(|mut c| {
                c.command(
                    &command_id(node),
                    "replace",
                    json!({ "node": node, "contract": staged, "config": config }),
                    Some(budget),
                )
            })
            .map_err(|e| plain(e.to_string()))?;
        if reply["status"] == "applied" {
            let e = &reply["event"];
            return Ok(format!(
                "{node}: gen {} -> {} (prepared in {:.0} ms, cut over in {} us)",
                e["fromGeneration"],
                e["toGeneration"],
                e["preparationMs"].as_f64().unwrap_or(0.0),
                e["cutoverUs"]
            ));
        }
        Err((
            reply["event"]["code"]
                .as_str()
                .unwrap_or_default()
                .to_string(),
            format!(
                "{node}: {}",
                reply["event"]["message"]
                    .as_str()
                    .or_else(|| reply["message"].as_str())
                    .map_or_else(|| reply.to_string(), str::to_string)
            ),
        ))
    }

    /// Replaces `nodes` one by one; on a failure restores the ones already promoted.
    fn update_live(
        &self,
        endpoint: &str,
        from: u64,
        target: u64,
        nodes: &[String],
        back: bool,
    ) -> Result<String, String> {
        let mut lines = Vec::new();
        for (i, node) in nodes.iter().enumerate() {
            // Right after an update the previous generation is still running next to the new one:
            // going back to it needs no new container.
            if back && self.end_probation(endpoint, node, true) {
                lines.push(format!(
                    "{node}: back to the previous, still warm generation"
                ));
                continue;
            }
            match self.replace(endpoint, target, node) {
                Ok(line) => lines.push(line),
                Err(e) => {
                    let mut message = format!(
                        "revision {target} was not applied; revision {from} keeps running\n  {e}"
                    );
                    for done in nodes[..i].iter().rev() {
                        message.push_str(&match self.replace(endpoint, from, done) {
                            Ok(l) => format!("\n  restored {l}"),
                            Err(e) => format!("\n  could not restore {e}"),
                        });
                    }
                    return Err(message);
                }
            }
        }
        Ok(format!(
            "live update of {} node(s)\n  {}",
            lines.len(),
            lines.join("\n  ")
        ))
    }

    /// Moves a deployment to `target`, live where possible. On failure the old revision runs.
    fn update(&mut self, target: u64, action: &str) -> Result<String, String> {
        let from = self.state.current;
        let result = match self.endpoint() {
            // Not running: nothing is replaced, so nothing needs restoring.
            None => self.start(target).map(|()| "started".to_string()),
            Some(endpoint) => {
                let (old, new) = (self.document(from)?, self.document(target)?);
                let read = |r: u64, node: &str| {
                    std::fs::read(self.revision_dir(r).join(format!("contracts/{node}.yaml"))).ok()
                };
                match plan(&old, &new, &|n: &str| read(from, n) != read(target, n)) {
                    Plan::Live(nodes) => {
                        // The warm generation is the previous revision only if nothing but that
                        // update touched the nodes since (a restart also leaves one behind).
                        let updated_last = self
                            .state
                            .history
                            .last()
                            .is_some_and(|e| e.action == "applied" || e.action == "rollback");
                        let back = action == "rollback"
                            && updated_last
                            && self.state.previous == Some(target);
                        self.update_live(&endpoint, from, target, &nodes, back)
                    }
                    Plan::Restart(why) => {
                        self.stop()?;
                        match self.start(target) {
                            Ok(()) => Ok(format!("engine restarted ({why})")),
                            Err(e) => {
                                let back = match self.start(from) {
                                    Ok(()) => "running again".to_string(),
                                    Err(b) => format!("could not be restarted: {b}"),
                                };
                                Err(format!(
                                    "revision {target} did not start: {e}\nrevision {from}: {back}"
                                ))
                            }
                        }
                    }
                }
            }
        };
        match result {
            Ok(how) => {
                if from != 0 && from != target {
                    self.state.previous = Some(from);
                }
                self.state.current = target;
                self.record(action, target, how.clone());
                self.save()?;
                Ok(format!("revision {target} is running: {how}"))
            }
            Err(e) => {
                self.record("failed", target, e.clone());
                self.save()?;
                Err(e)
            }
        }
    }
}

/// Fills `dir` with a revision's files from a bundle or a pipeline file and validates it exactly
/// as the engine will, on this host, before anything running is touched.
fn fill(
    dir: &Path,
    source: &Path,
    modules: Vec<PathBuf>,
    store: &ContentStore,
) -> Result<Vec<mvf_oci::ImageRecord>, String> {
    let images = if bundle::manifest(source).is_ok() {
        bundle::install(source, store, dir)?.images
    } else {
        let p = bundle::package(&pipeline_args(source, modules), store)?;
        for (name, bytes) in &p.files {
            bundle::write_file(dir, name, bytes)?;
        }
        for (name, from) in &p.copies {
            let bytes = std::fs::read(from).map_err(|e| format!("{}: {e}", from.display()))?;
            bundle::write_file(dir, name, &bytes)?;
        }
        p.images
    };
    let args = pipeline_args(&dir.join("pipeline.yaml"), Vec::new());
    super::load_engine(
        &args,
        &super::services_for(&args, mvf_engine::HostServices::default()),
        ExecutionPolicy::Containers,
    )
    .map_err(|_| "the pipeline does not validate on this host (see above)".to_string())?;
    Ok(images)
}

/// Whether `pid` is a live process (not a zombie).
fn process_alive(pid: u32) -> bool {
    if cfg!(target_os = "linux") {
        return std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|s| {
                s.rsplit(')')
                    .next()
                    .map(|r| !r.trim_start().starts_with('Z'))
            })
            .unwrap_or(false);
    }
    mvf_management::runtime_dir()
        .map(|d| mvf_management::list(&d).iter().any(|i| i.pid == pid))
        .unwrap_or(false)
}

fn pipeline_args(pipeline: &Path, modules: Vec<PathBuf>) -> PipelineArgs {
    PipelineArgs {
        pipeline: pipeline.to_path_buf(),
        modules,
        arena_slot_size: None,
        arena_slots: None,
        bindings: None,
    }
}

/// Relative path -> bytes of every package file (engine state under `.mvf/` is not part of it).
fn tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if e.file_name() == ".mvf" {
                continue;
            }
            if p.is_dir() {
                walk(base, &p, out);
            } else if let (Ok(rel), Ok(bytes)) = (p.strip_prefix(base), std::fs::read(&p)) {
                out.insert(rel.to_string_lossy().to_string(), bytes);
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// Every deployment on this machine.
fn all() -> Vec<(String, Deployment)> {
    let mut names: Vec<String> = std::fs::read_dir(root())
        .into_iter()
        .flatten()
        .flatten()
        .map(|d| d.file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    names
        .into_iter()
        .filter_map(|n| Deployment::existing(&n).ok().map(|d| (n, d)))
        .collect()
}

/// Drops retained image records no remaining revision refers to.
fn release_images() -> Result<usize, String> {
    let mut used = BTreeSet::new();
    for (_, d) in all() {
        for r in d.revisions() {
            for (name, bytes) in tree(&d.revision_dir(r)) {
                if name.starts_with("contracts")
                    && let Ok(c) = mvf_contract::parse_contract(&String::from_utf8_lossy(&bytes))
                {
                    used.extend(c.spec.artifacts.iter().filter_map(|a| match a {
                        mvf_contract::Artifact::Oci { digest, .. } => Some(digest.clone()),
                        _ => None,
                    }));
                }
            }
        }
    }
    let store = ContentStore::open(super::image::default_store()).map_err(|e| e.to_string())?;
    let mut released = 0;
    for r in store.records().map_err(|e| e.to_string())? {
        if r.name.starts_with(RETAINED) && !used.contains(r.manifest.digest.as_str()) {
            store.remove(&r.name).map_err(|e| e.to_string())?;
            released += 1;
        }
    }
    Ok(released)
}

fn logs(d: &Deployment, node: Option<&str>, tail: usize, follow: bool) -> Result<(), String> {
    let path = d.log_path();
    let file = std::fs::File::open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut reader = std::io::BufReader::new(file);
    let wanted = |l: &str| node.is_none_or(|n| l.starts_with(&format!("[{n} ")));
    let mut last = VecDeque::new();
    let mut line = String::new();
    while reader.read_line(&mut line).map_err(|e| e.to_string())? > 0 {
        if wanted(&line) {
            last.push_back(line.clone());
            if last.len() > tail {
                last.pop_front();
            }
        }
        line.clear();
    }
    for l in last {
        print!("{l}");
    }
    if !follow {
        return Ok(());
    }
    loop {
        line.clear();
        if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            std::thread::sleep(Duration::from_millis(200));
        } else if wanted(&line) {
            print!("{line}");
        }
    }
}

fn status(d: &Deployment, name: &str, as_json: bool) -> Result<String, String> {
    let endpoint = d.endpoint();
    if as_json {
        let snapshot: Option<Value> = endpoint.as_ref().and_then(|e| {
            Client::connect(e, "mvf-deploy")
                .and_then(|mut c| c.snapshot())
                .ok()
                .map(|(_, s)| s)
        });
        return serde_json::to_string_pretty(&json!({
            "name": name, "running": endpoint.is_some(), "state": d.state, "engine": snapshot,
        }))
        .map_err(|e| e.to_string());
    }
    let mut out = format!(
        "{name}: revision {} — {}",
        d.state.current,
        match (&endpoint, d.state.pid) {
            (Some(e), Some(pid)) => format!("running (pid {pid}, {e})"),
            (None, Some(pid)) =>
                format!("NOT running (engine pid {pid} is gone; see `mvf deploy logs {name}`)"),
            _ => "stopped".into(),
        }
    );
    for h in d.state.history.iter().rev().take(8) {
        out.push_str(&format!(
            "\n  r{:<3} {:<9} {}",
            h.revision,
            h.action,
            h.detail.lines().next().unwrap_or_default()
        ));
    }
    Ok(out)
}

/// Creates or updates deployment `name` from `source` and starts it. `run_args` replaces the stored
/// `mvf run` arguments; `None` keeps them.
pub fn apply(
    name: &str,
    source: &Path,
    modules: Vec<PathBuf>,
    run_args: Option<Vec<String>>,
) -> Result<String, String> {
    let mut d = Deployment::open(name)?;
    let (revision, new) = d.add_revision(source, modules)?;
    let args_changed = run_args.as_ref().is_some_and(|a| *a != d.state.run_args);
    if let Some(a) = run_args {
        d.state.run_args = a;
    }
    let running = d.endpoint().is_some();
    if !new && !args_changed && running {
        return Ok(format!(
            "{name}: revision {revision} already runs, nothing changed"
        ));
    }
    if args_changed && running {
        d.stop()?;
    }
    d.update(revision, "applied")
        .map(|m| format!("{name}: {m}"))
}

/// Stops deployment `name` (its volumes stay).
pub fn stop(name: &str) -> Result<String, String> {
    let mut d = Deployment::existing(name)?;
    if !d.stop()? {
        return Ok(format!("{name}: was not running"));
    }
    let r = d.state.current;
    d.record("stopped", r, "");
    d.save()?;
    Ok(format!("{name}: stopped"))
}

/// A deployment's running engine.
#[derive(Debug)]
pub struct Running {
    /// Its management endpoint.
    pub endpoint: String,
    /// The deployment's directory.
    pub dir: PathBuf,
    /// Its log.
    pub log: PathBuf,
    pid: u32,
}

impl Running {
    pub fn alive(&self) -> bool {
        process_alive(self.pid)
    }
}

/// The running engine of `name`.
pub fn running(name: &str) -> Result<Running, String> {
    let d = Deployment::existing(name)?;
    let log = d.log_path();
    match (d.endpoint(), d.state.pid) {
        (Some(endpoint), Some(pid)) => Ok(Running {
            endpoint,
            dir: d.dir,
            log,
            pid,
        }),
        _ => Err(format!(
            "{name}: the line ended at once:\n{}",
            d.log_since(0)
        )),
    }
}

/// An empty directory next to the deployments to put a package together in.
pub fn scratch(name: &str) -> Result<PathBuf, String> {
    if !is_valid_id(name) {
        return Err(format!("`{name}` is not a valid deployment name"));
    }
    let dir = root().join(format!(".{name}.{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(dir)
}

fn execute(command: DeployCommand) -> Result<String, String> {
    match command {
        DeployCommand::Apply {
            name,
            source,
            modules,
            no_start,
            run_args,
        } => {
            let run_args = (!run_args.is_empty()).then_some(run_args);
            if !no_start {
                return apply(&name, &source, modules, run_args);
            }
            let mut d = Deployment::open(&name)?;
            let (revision, _) = d.add_revision(&source, modules)?;
            if let Some(a) = run_args {
                d.state.run_args = a;
            }
            if d.state.current == 0 {
                d.state.current = revision;
            }
            d.record("registered", revision, "not started");
            d.save()?;
            Ok(format!("{name}: revision {revision} registered"))
        }
        DeployCommand::Start { name } => {
            let mut d = Deployment::existing(&name)?;
            let r = d.state.current;
            d.start(r)?;
            d.record("started", r, "");
            d.save()?;
            Ok(format!("{name}: revision {r} is running"))
        }
        DeployCommand::Stop { name } => stop(&name),
        DeployCommand::Restart { name, node } => {
            let mut d = Deployment::existing(&name)?;
            let r = d.state.current;
            let detail = match node {
                Some(node) => {
                    let e = d.endpoint().ok_or("the deployment is not running")?;
                    d.replace(&e, r, &node)?
                }
                None => {
                    d.stop()?;
                    d.start(r)?;
                    "engine restarted".into()
                }
            };
            d.record("restarted", r, detail.clone());
            d.save()?;
            Ok(format!("{name}: {detail}"))
        }
        DeployCommand::Rollback { name, to } => {
            let mut d = Deployment::existing(&name)?;
            let target = to
                .or(d.state.previous)
                .ok_or("there is no earlier revision")?;
            if !d.revision_dir(target).is_dir() {
                return Err(format!("no revision {target}"));
            }
            if target == d.state.current {
                return Err(format!("revision {target} is the current one"));
            }
            d.update(target, "rollback").map(|m| format!("{name}: {m}"))
        }
        DeployCommand::Ls => Ok(all()
            .iter()
            .map(|(n, d)| {
                format!(
                    "{n:<24} r{:<4} {}",
                    d.state.current,
                    if d.endpoint().is_some() {
                        "running"
                    } else {
                        "stopped"
                    }
                )
            })
            .collect::<Vec<_>>()
            .join("\n")),
        DeployCommand::Status { name, json } => status(&Deployment::existing(&name)?, &name, json),
        DeployCommand::Logs {
            name,
            node,
            tail,
            follow,
        } => logs(&Deployment::existing(&name)?, node.as_deref(), tail, follow)
            .map(|()| String::new()),
        DeployCommand::Rm { name } => {
            let d = Deployment::existing(&name)?;
            if d.endpoint().is_some() {
                return Err("stop it first (`mvf deploy stop`)".into());
            }
            std::fs::remove_dir_all(&d.dir).map_err(|e| e.to_string())?;
            let released = release_images()?;
            Ok(format!(
                "{name}: removed (volumes kept, {released} retained image(s) released)"
            ))
        }
    }
}

pub fn run(command: DeployCommand) -> ExitCode {
    match execute(command) {
        Ok(t) => {
            if !t.is_empty() {
                println!("{t}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => super::fail(1, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(nodes: &str, edges: &str) -> PipelineDocument {
        mvf_graph::parse_document(&format!(
            "apiVersion: mvf.dev/v1alpha1\nkind: Pipeline\nmetadata: {{ name: p }}\nspec:\n  nodes:\n{nodes}  edges: {{ data: [{edges}] }}\n"
        ))
        .expect("document")
    }

    #[test]
    fn only_changed_nodes_are_replaced_and_a_new_shape_restarts() {
        let a = "    - { id: a, contract: contracts/a.yaml }\n";
        let b = "    - { id: b, contract: contracts/b.yaml, config: { t: 1 } }\n";
        let b2 = "    - { id: b, contract: contracts/b.yaml, config: { t: 2 } }\n";
        let e = "{ from: a.frame, to: b.frame }";
        let old = doc(&format!("{a}{b}"), e);
        let same = |_: &str| false;
        assert_eq!(plan(&old, &old, &same), Plan::Live(vec![]));
        assert_eq!(
            plan(&old, &doc(&format!("{a}{b2}"), e), &same),
            Plan::Live(vec!["b".into()])
        );
        assert_eq!(
            plan(&old, &old, &|n: &str| n == "a"),
            Plan::Live(vec!["a".into()])
        );
        assert!(matches!(
            plan(&old, &doc(&format!("{a}{b}"), ""), &same),
            Plan::Restart(_)
        ));
    }
}
