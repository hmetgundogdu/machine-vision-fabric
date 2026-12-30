//! `mvf agent`: every line of this PC, from one place.
//!
//! The commands and the service do the same work: [`execute`] on the lines in [`line::root`]. With
//! an agent running, a command is sent to it, so the lines belong to its account; without one (a
//! developer's PC) the command does the work itself. The agent is not in the frame path: each line
//! is its own `mvf run`, and stays running when the agent stops.

use std::collections::{BTreeMap, HashSet};
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::{Args, Subcommand};
use mvf_management::local;
use mvf_management::preview::{base64, unbase64};
use mvf_storage::Digest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::line::{self, Line, LineLimits};
use super::settings::{self, Settings};
use super::{bundle, collect, progress, remote, service, sync, update};

/// The name of the agent's local endpoint.
const ENDPOINT: &str = "mvf-agent";
const CHUNK: usize = 1024 * 1024;
const LOG_LIMIT: u64 = 10 * 1024 * 1024;

#[derive(Debug, Args, Default)]
pub struct AddArgs {
    /// The bundle to install.
    pub bundle: PathBuf,
    /// Line name (default: the bundle's). Adding to an existing line updates it.
    #[arg(long)]
    pub name: Option<String>,
    /// This PC's config. Kept across updates until another is given.
    #[arg(long)]
    pub site: Option<PathBuf>,
    /// Require a signature by this key (`ed25519:<hex>` or a `signer.pub` file; repeatable).
    #[arg(long = "trust-signer")]
    pub trust_signer: Vec<String>,
    /// Install without starting.
    #[arg(long)]
    pub no_start: bool,
    /// Most committed memory of the line, all processes together.
    #[arg(long)]
    pub memory_mib: Option<u64>,
    /// Most processors' worth of CPU time.
    #[arg(long)]
    pub cpus: Option<u32>,
    /// `high` or `low` scheduling priority.
    #[arg(long, value_parser = ["high", "normal", "low"])]
    pub priority: Option<String>,
    /// Node executions longer than this are counted as missed deadlines.
    #[arg(long)]
    pub deadline_ms: Option<u64>,
    /// Most disk the line may use (default 4096).
    #[arg(long)]
    pub disk_quota_mib: Option<u64>,
    /// Install now, activate at this time (seconds since the epoch), or with `+SECONDS` from now.
    #[arg(long)]
    pub at: Option<String>,
}

/// Which PC a command is for.
#[derive(Debug, Args, Default, Clone)]
pub struct Target {
    /// Another PC's agent (`host[:port]`); without it, this PC.
    #[arg(long, global = true)]
    pub host: Option<String>,
    /// Certificates for `--host` (default `~/.mvf/pki`).
    #[arg(long, global = true)]
    pub pki: Option<PathBuf>,
    /// The client certificate to show (`mvf agent pki issue`).
    #[arg(long = "as", global = true, default_value = "operator")]
    pub identity: String,
}

#[derive(Debug, Subcommand)]
pub enum PkiCommand {
    /// Make a certificate authority and the certificate of an agent reached as `--name`.
    Init {
        directory: PathBuf,
        #[arg(long = "name", required = true)]
        names: Vec<String>,
    },
    /// Make a client certificate and admit it with a role.
    Issue {
        directory: PathBuf,
        client: String,
        #[arg(long, value_parser = ["observer", "operator"])]
        role: String,
        #[arg(long, default_value_t = 397)]
        days: i64,
    },
    /// Refuse a client from now on.
    Revoke { directory: PathBuf, client: String },
    /// A new certificate and key for the agent or fleet server, before the old one expires. Needs
    /// the CA key; restart the server afterwards.
    Renew {
        directory: PathBuf,
        #[arg(long = "name", required = true)]
        names: Vec<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Config, which fields apply live, and who changed what.
    Get { name: String },
    /// Change one field: `node.field value` (the value is JSON; a bare word is a string).
    Set {
        name: String,
        field: String,
        value: String,
        /// Write-only: never shown again.
        #[arg(long)]
        secret: bool,
    },
    /// Undo the last change.
    Revert { name: String },
}

#[derive(Debug, Subcommand)]
pub enum AgentCommand {
    /// Install the agent: as a service that starts with the system (needs administrator rights),
    /// or with `--user` in this user's session, so that windows the lines open can be seen.
    Install {
        /// Require bundles to be signed by this key (repeatable).
        #[arg(long = "trust-signer")]
        trust_signer: Vec<String>,
        /// Start at this user's logon, in the background, instead of as a service (Windows).
        #[arg(long)]
        user: bool,
        /// With --user: run with administrator rights (install from an elevated prompt).
        #[arg(long, requires = "user")]
        elevated: bool,
        /// With --user: the account that logs on to this PC (`DOMAIN\\name`), when the prompt
        /// is another one's.
        #[arg(long, requires = "user")]
        account: Option<String>,
    },
    /// Remove the service, or with `--user` the logon start. Lines stay installed.
    Uninstall {
        #[arg(long)]
        user: bool,
    },
    /// Run the agent in this terminal (what the service runs).
    Run {
        /// Started by the Windows service manager.
        #[arg(long, hide = true)]
        service: bool,
        /// Without a window (what the logon start runs).
        #[arg(long, hide = true)]
        hidden: bool,
        /// End when standard input closes: the icon process that started it is gone.
        #[arg(long, hide = true)]
        attached: bool,
    },
    /// Install a bundle and start it now and after every start of the system.
    Add(Box<AddArgs>),
    /// Start a line.
    Start { name: String },
    /// Stop a line, or every line, on purpose.
    Stop {
        name: Option<String>,
        #[arg(long, conflicts_with = "name")]
        all: bool,
    },
    /// Every line on this PC.
    Status {
        name: Option<String>,
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
    },
    /// A line's log.
    Logs {
        name: String,
        #[arg(long, default_value_t = 100)]
        tail: usize,
    },
    /// Back to the previous version and its site config.
    Rollback { name: String },
    /// Uninstall a line. Its persistent volumes are kept.
    Remove { name: String },
    /// Read, change and revert a line's config.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Activate a version that was added with `--at`, now.
    Activate { name: String },
    /// Metrics of every line, in Prometheus format.
    Metrics,
    /// CPU, memory and GPU of each node of a running line, and the PC's load, as JSON.
    Resources { name: String },
    /// Give the agent a new `mvf`, signed (`<binary>.sig` beside it), on a PC that opted in.
    /// Lines keep running; an agent that does not come up is replaced by the one before.
    Update {
        #[arg(required_unless_present = "revert")]
        binary: Option<PathBuf>,
        /// Back to the installed `mvf`.
        #[arg(long, conflicts_with = "binary")]
        revert: bool,
    },
    /// Sign an `mvf` release for `agent update`: writes `<binary>.sig`.
    UpdateSign {
        binary: PathBuf,
        /// The private key (`signer.pk8`).
        #[arg(long)]
        key: PathBuf,
        /// The release it is (default: this one).
        #[arg(long)]
        version: Option<String>,
        /// What it is built for, as `win-x64` or `linux-arm64` (default: this kind of PC).
        #[arg(long)]
        platform: Option<String>,
    },
    /// The version of the running agent, and of an update being tried or given up, as JSON.
    Version,
    /// Copy the live stream of a line to stdout (`protocol/egress-v2.md`).
    Watch { name: String },
    /// Certificates for remote access.
    Pki {
        #[command(subcommand)]
        command: PkiCommand,
    },
}

/// What a command asks of whoever owns the lines.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum Request {
    /// A part of a bundle being sent; `offset` 0 starts over, a later one resumes.
    Upload {
        id: String,
        offset: u64,
        data: String,
    },
    /// How much of an upload has arrived.
    Uploaded {
        id: String,
    },
    /// The digests of the files in a line's installed versions, which an update may leave out.
    Have {
        name: String,
    },
    /// The report of the line's running or last operation.
    Progress {
        name: String,
    },
    Add {
        upload: String,
        name: Option<String>,
        signature: Option<String>,
        site: Option<String>,
        trust: Vec<String>,
        start: bool,
        limits: LineLimits,
        #[serde(default)]
        at_ms: Option<u64>,
    },
    ConfigGet {
        name: String,
    },
    ConfigSet {
        name: String,
        node: String,
        field: String,
        value: Value,
        secret: bool,
        who: String,
    },
    ConfigRevert {
        name: String,
        who: String,
    },
    Activate {
        name: String,
    },
    Metrics,
    Resources {
        name: String,
    },
    Update {
        upload: String,
        signature: String,
    },
    UpdateRevert,
    Version,
    Start {
        name: String,
    },
    Stop {
        name: Option<String>,
    },
    Status {
        name: Option<String>,
        json: bool,
    },
    Logs {
        name: String,
        tail: usize,
    },
    Rollback {
        name: String,
    },
    Remove {
        name: String,
    },
}

/// Removes uploads nobody came back for.
pub fn drop_stale_uploads(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let stale = entry.metadata().and_then(|m| m.modified()).is_ok_and(|t| {
            t.elapsed()
                .is_ok_and(|age| age.as_secs() > 2 * 24 * 60 * 60)
        });
        // A fleet server keeps the bundles themselves in the same place: only parts go.
        if stale {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Whether `length` bytes at `offset` stay inside what a bundle may be.
pub fn upload_fits(offset: u64, length: usize) -> Result<(), String> {
    match offset.checked_add(length as u64) {
        Some(end) if end <= bundle::MAX_BUNDLE => Ok(()),
        _ => Err(format!(
            "a bundle is at most {} GiB",
            bundle::MAX_BUNDLE >> 30
        )),
    }
}

fn incoming(id: &str) -> Result<PathBuf, String> {
    let digest = Digest::parse(&format!("sha256:{id}"))?;
    let dir = line::root().join(".incoming");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok(dir.join(digest.hex()))
}

/// The keys every bundle added on this PC must be signed with one of, if any.
fn trusted_here() -> Vec<String> {
    std::fs::read_to_string(line::root().join("trusted-signers"))
        .map(|t| {
            t.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

const NO_SIGNER: &str = "this PC trusts no signer, so it installs no bundle from the network: sign it (`mvf bundle --sign <key>`) and trust the key here (`mvf agent install --trust-signer signer.pub`), or set \"allowUnsignedFromNetwork\": true in this PC's agent.json";

/// The signers a bundle that came over the network must be signed by one of. Refused when there is
/// none, unless this PC's settings opt out: empty then, and nothing is required.
pub fn network_trust() -> Result<Vec<String>, String> {
    let own = trusted_here();
    if own.is_empty() && !settings::load()?.allow_unsigned_from_network {
        return Err(NO_SIGNER.into());
    }
    Ok(own)
}

/// How long the certificates this PC shows are still valid.
fn certificates(settings: &Settings) -> String {
    let mut shown = Vec::new();
    if let (Some(_), Some(pki)) = (&settings.listen, &settings.pki) {
        shown.push(("of the remote endpoint", pki.join("server.pem")));
    }
    if settings.server.is_some()
        && let Some(pki) = settings.server_pki.as_ref().or(settings.pki.as_ref())
    {
        let file = pki.join("clients").join(format!("{}.pem", settings.device));
        shown.push(("for the fleet server", file));
    }
    shown
        .into_iter()
        .filter_map(|(what, file)| {
            let until = mvf_remote::pki::expires(&file).ok()?;
            Some(format!("\n{}", remote::certificate_left(what, until)))
        })
        .collect()
}

pub fn execute(request: Request) -> Result<String, String> {
    match request {
        Request::Upload { id, offset, data } => {
            let path = incoming(&id)?;
            let bytes = unbase64(&data).ok_or("data is not base64")?;
            upload_fits(offset, bytes.len())?;
            if offset == 0
                && let Some(dir) = path.parent()
            {
                drop_stale_uploads(dir);
            }
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(offset == 0)
                .open(&path)
                .map_err(|e| format!("{}: {e}", path.display()))?;
            let have = file.metadata().map_err(|e| e.to_string())?.len();
            if offset > have {
                return Err(format!("{have} bytes have arrived, not {offset}"));
            }
            file.seek(std::io::SeekFrom::Start(offset))
                .and_then(|_| file.write_all(&bytes))
                .map_err(|e| format!("{}: {e}", path.display()))?;
            Ok((offset + bytes.len() as u64).to_string())
        }
        Request::Uploaded { id } => Ok(std::fs::metadata(incoming(&id)?)
            .map_or(0, |m| m.len())
            .to_string()),
        Request::Have { name } => Ok(Line::open(&name)?.have_text()),
        Request::Progress { name } => Ok(Line::open(&name)?.progress().to_string()),
        Request::Add {
            upload,
            name,
            signature,
            site,
            mut trust,
            start,
            limits,
            at_ms,
        } => {
            let file = incoming(&upload)?;
            if let Some(signature) = signature {
                std::fs::write(super::bundle::signature_of(&file), signature)
                    .map_err(|e| e.to_string())?;
            }
            let own = trusted_here();
            // The PC's own list cannot be widened by whoever adds a bundle.
            if !own.is_empty() {
                trust = own;
            }
            let name = match name {
                Some(name) => name,
                None => bundle::manifest_of(&file)?.id,
            };
            let mut line = Line::open(&name)?;
            let _lock = line.lock()?;
            let result = line.apply(&file, site.as_deref(), &trust, start, limits, at_ms);
            // A reduced bundle that no longer fits this PC is of no use again.
            let stale = result.as_ref().is_err_and(|e| e.contains(bundle::GONE));
            if result.is_ok() || stale {
                let _ = std::fs::remove_file(super::bundle::signature_of(&file));
                let _ = std::fs::remove_file(&file);
            }
            result
        }
        Request::ConfigGet { name } => Line::installed(&name)?.config(),
        Request::ConfigSet {
            name,
            node,
            field,
            value,
            secret,
            who,
        } => {
            let mut line = Line::installed(&name)?;
            let _lock = line.lock()?;
            line.reload()?;
            line.set_config(&node, &field, value, secret, &who)
        }
        Request::ConfigRevert { name, who } => {
            let mut line = Line::installed(&name)?;
            let _lock = line.lock()?;
            line.reload()?;
            line.revert_config(&who)
        }
        Request::Activate { name } => {
            let mut line = Line::installed(&name)?;
            let _lock = line.lock()?;
            line.reload()?;
            line.activate_pending()
        }
        Request::Metrics => Ok(metrics()),
        Request::Version => Ok(update::version().to_string()),
        Request::Update { upload, signature } => {
            let file = incoming(&upload)?;
            // No line is in the middle of being changed, and none starts to be until this agent
            // has gone: the locks are never given back.
            let held = hold_lines()?;
            let taken = update::stage(&file, &signature, &trusted_here());
            let _ = std::fs::remove_file(&file);
            let text = taken?;
            std::mem::forget(held);
            update::restart();
            Ok(text)
        }
        Request::UpdateRevert => {
            let held = hold_lines()?;
            let text = update::revert()?;
            std::mem::forget(held);
            update::restart();
            Ok(text)
        }
        Request::Resources { name } => Ok(Line::installed(&name)?.resources()?.to_string()),
        Request::Start { name } => {
            let mut line = Line::installed(&name)?;
            let _lock = line.lock()?;
            line.clear_failure()?;
            line.start()?;
            Ok(format!("{name}: running"))
        }
        Request::Stop { name } => {
            let names = name.map_or_else(line::names, |n| vec![n]);
            let mut out = Vec::new();
            for name in names {
                let mut line = Line::present(&name)?;
                let _lock = line.lock()?;
                let was = line.stop()?;
                out.push(format!(
                    "{name}: {}",
                    if was { "stopped" } else { "was not running" }
                ));
            }
            Ok(out.join("\n"))
        }
        Request::Status { name, json: asked } => {
            let names = name.map_or_else(line::names, |n| vec![n]);
            let mut all = Vec::new();
            for name in names {
                all.push(Line::present(&name)?.status());
            }
            if asked {
                return serde_json::to_string_pretty(&all).map_err(|e| e.to_string());
            }
            let text = if all.is_empty() {
                "no lines are installed".into()
            } else {
                all.iter()
                    .map(line::Status::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            Ok(text + &certificates(&settings::load().unwrap_or_default()))
        }
        Request::Logs { name, tail } => {
            let text = std::fs::read(Line::present(&name)?.log_path()).unwrap_or_default();
            let text = String::from_utf8_lossy(&text);
            let lines: Vec<&str> = text.lines().collect();
            Ok(lines[lines.len().saturating_sub(tail.min(5000))..].join("\n"))
        }
        Request::Rollback { name } => {
            let mut line = Line::installed(&name)?;
            let _lock = line.lock()?;
            line.clear_failure()?;
            line.rollback()
        }
        Request::Remove { name } => {
            let mut line = Line::present(&name)?;
            let _lock = line.lock()?;
            line.remove()
        }
    }
}

/// The lock of every line, or the name of one that is being changed. A first install has no
/// state yet, so it is the lock file that says there is a line.
fn hold_lines() -> Result<Vec<std::fs::File>, String> {
    std::fs::read_dir(line::root())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().join("lock").is_file())
        .map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let file = std::fs::OpenOptions::new()
                .write(true)
                .open(entry.path().join("lock"))
                .map_err(|e| format!("{name}: {e}"))?;
            file.try_lock()
                .map_err(|_| format!("{name} is being changed: try again when it is done"))?;
            Ok(file)
        })
        .collect()
}

/// Every line's health in Prometheus text format.
fn metrics() -> String {
    let mut out = String::from(
        "# TYPE mvf_line_up gauge\n# TYPE mvf_camera_fps gauge\n# TYPE mvf_result_fps gauge\n# TYPE mvf_latency_p99_seconds gauge\n# TYPE mvf_deadline_misses_total counter\n# TYPE mvf_line_disk_bytes gauge\n# TYPE mvf_collect_dropped_total counter\n# TYPE mvf_event_published_total counter\n# TYPE mvf_event_delivered_total counter\n# TYPE mvf_event_refused_total counter\n# TYPE mvf_event_dropped_total counter\n",
    );
    for name in line::names() {
        let Ok(line) = Line::installed(&name) else {
            continue;
        };
        let s = line.status();
        let labels = format!(
            "{{line=\"{name}\",version=\"{}\",config=\"{}\"}}",
            s.version.as_deref().unwrap_or(""),
            s.config_version
        );
        let mut add = |metric: &str, value: f64| {
            out.push_str(&format!("{metric}{labels} {value}\n"));
        };
        add("mvf_line_up", f64::from(u8::from(s.state == "running")));
        add("mvf_camera_fps", s.source_fps.unwrap_or(0.0));
        add("mvf_result_fps", s.result_fps.unwrap_or(0.0));
        add(
            "mvf_latency_p99_seconds",
            s.p99_us.unwrap_or(0) as f64 / 1e6,
        );
        add("mvf_deadline_misses_total", s.deadline_misses as f64);
        add("mvf_line_disk_bytes", (s.disk_mib * 1024 * 1024) as f64);
        for e in &s.events {
            let labels = format!(
                "{{line=\"{name}\",topic=\"{}\",node=\"{}\"}}",
                e.topic, e.node
            );
            for (metric, value) in [
                ("mvf_event_published_total", e.published),
                ("mvf_event_delivered_total", e.delivered),
                ("mvf_event_refused_total", e.refused),
                ("mvf_event_dropped_total", e.dropped),
            ] {
                out.push_str(&format!("{metric}{labels} {value}\n"));
            }
        }
    }
    out.push_str(&format!(
        "mvf_collect_dropped_total {}\n",
        collect::DROPPED.load(std::sync::atomic::Ordering::Relaxed)
    ));
    out
}

/// `GET /metrics` over plain HTTP.
fn serve_metrics(address: &str) -> std::io::Result<()> {
    let listener = std::net::TcpListener::bind(address)?;
    for connection in listener.incoming() {
        let Ok(mut connection) = connection else {
            continue;
        };
        let _ = connection.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = connection.set_write_timeout(Some(Duration::from_secs(2)));
        let mut head = [0u8; 1024];
        let n = std::io::Read::read(&mut connection, &mut head).unwrap_or(0);
        let (status, body) = if head[..n].starts_with(b"GET /metrics") {
            ("200 OK", metrics())
        } else {
            ("404 Not Found", String::new())
        };
        let _ = write!(
            connection,
            "HTTP/1.1 {status}\r\nContent-Type: text/plain; version=0.0.4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }
    Ok(())
}

/// Activates what waits for its time, and follows the lines whose results are collected.
fn scheduled(settings: &Settings, followed: &Arc<Mutex<BTreeMap<String, ()>>>) {
    for name in line::names() {
        let Ok(mut line) = Line::installed(&name) else {
            continue;
        };
        if line
            .state
            .pending
            .as_ref()
            .is_some_and(|p| p.1 <= line::now_ms())
        {
            std::thread::spawn(move || {
                if let Ok(_lock) = line.lock()
                    && line.reload().is_ok()
                    && line.state.pending.is_some()
                {
                    match line.activate_pending() {
                        Ok(text) => eprintln!("{text}"),
                        Err(why) => eprintln!("{why}"),
                    }
                }
            });
        }
    }
    let Some(collect) = &settings.collect else {
        return;
    };
    for name in collect.lines.keys() {
        if followed
            .lock()
            .map_or(true, |mut f| f.insert(name.clone(), ()).is_some())
        {
            continue;
        }
        let (name, settings, collect, followed) = (
            name.clone(),
            settings.clone(),
            collect.clone(),
            followed.clone(),
        );
        std::thread::spawn(move || {
            // Ends when the line stops; the next round follows it again.
            let _ = collect::follow(&name, &settings, &collect);
            std::thread::sleep(Duration::from_secs(1));
            if let Ok(mut f) = followed.lock() {
                f.remove(&name);
            }
        });
    }
}

/// Answers one request as the reply document of the local and remote endpoints.
pub fn answer(request: Value) -> Value {
    match serde_json::from_value(request)
        .map_err(|e| format!("unknown request: {e}"))
        .and_then(execute)
    {
        Ok(text) => json!({"ok": true, "text": text}),
        Err(text) => json!({"ok": false, "text": text}),
    }
}

/// The directory of the agent's Unix socket.
fn socket_dir() -> PathBuf {
    std::env::var_os("MVF_AGENT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| "/run/mvf".into())
}

/// `MVF_AGENT_NAME` separates agents on one PC (tests).
fn endpoint_name() -> String {
    std::env::var("MVF_AGENT_NAME").unwrap_or_else(|_| ENDPOINT.into())
}

/// Where the agent of this PC listens.
fn endpoint() -> String {
    if cfg!(windows) {
        format!(r"\\.\pipe\{}", endpoint_name())
    } else {
        socket_dir()
            .join(format!("{}.sock", endpoint_name()))
            .display()
            .to_string()
    }
}

/// Sends a request to the agent of this PC, or does it here when none runs; with `--host`, to
/// that PC's agent.
struct Door {
    remote: Option<remote::Remote>,
}

impl Door {
    fn open(target: &Target) -> Result<Self, String> {
        let remote = match &target.host {
            None => None,
            Some(host) => {
                let pki = target
                    .pki
                    .clone()
                    .unwrap_or_else(|| line::home().join(".mvf").join("pki"));
                Some(remote::Remote::connect(host, &pki, &target.identity)?)
            }
        };
        Ok(Self { remote })
    }

    fn send(&self, request: &Request) -> Result<String, String> {
        let mut value = serde_json::to_value(request).map_err(|e| e.to_string())?;
        let reply = match &self.remote {
            // Reading again is harmless, and these replies are large or many.
            Some(remote)
                if matches!(
                    request,
                    Request::Have { .. } | Request::Progress { .. } | Request::Status { .. }
                ) =>
            {
                remote.call(&value)?
            }
            Some(remote) => {
                // Sent again after a lost reply, the same command is not run twice.
                static SENT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                value["id-once"] = json!(format!(
                    "{}-{}-{}",
                    std::process::id(),
                    line::now_ms(),
                    SENT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                ));
                remote.call(&value)?
            }
            None => match local::call(&endpoint(), &value) {
                Ok(reply) => reply,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                    ) =>
                {
                    answer(value)
                }
                Err(e) => return Err(format!("the agent at {}: {e}", endpoint())),
            },
        };
        let text = reply["text"].as_str().unwrap_or_default().to_string();
        if reply["ok"] == true {
            Ok(text)
        } else {
            Err(text)
        }
    }
}

fn pki(command: PkiCommand) -> Result<String, String> {
    let failed = |e: std::io::Error| e.to_string();
    match command {
        PkiCommand::Init { directory, names } => {
            mvf_remote::pki::init(&directory, &names).map_err(failed)?;
            Ok(format!(
                "{}: CA and agent certificate; keep ca.key off the edge PC",
                directory.display()
            ))
        }
        PkiCommand::Issue {
            directory,
            client,
            role,
            days,
        } => {
            let role = mvf_management::Role::parse(&role).ok_or("unknown role")?;
            let (from, to) = mvf_remote::pki::validity(days);
            let issued = mvf_remote::pki::issue(&directory, &client, Some(role), from, to)
                .map_err(failed)?;
            Ok(format!("{} {}", issued.cert.display(), issued.fingerprint))
        }
        PkiCommand::Renew { directory, names } => {
            mvf_remote::pki::renew(&directory, &names).map_err(failed)?;
            Ok(format!(
                "{}: new server.pem and server.key; copy them to the server and restart it",
                directory.display()
            ))
        }
        PkiCommand::Revoke { directory, client } => {
            let file = directory.join("access.json");
            let n = mvf_remote::AccessList::update(&file, |list| Ok(list.revoke(&client)))
                .map_err(failed)?;
            Ok(format!("{n} certificate(s) revoked"))
        }
    }
}

/// Sends a bundle in parts through `send`, continuing where an earlier attempt stopped.
pub fn upload(
    bundle: &Path,
    send: &dyn Fn(&Request) -> Result<String, String>,
) -> Result<String, String> {
    let bytes = std::fs::read(bundle).map_err(|e| format!("{}: {e}", bundle.display()))?;
    let id = Digest::of(&bytes).hex().to_string();
    let have: u64 = send(&Request::Uploaded { id: id.clone() })?
        .parse()
        .unwrap_or(0);
    // A complete upload, left by an install that failed, is not sent again.
    let mut offset = if have <= bytes.len() as u64 { have } else { 0 };
    let mut shown = progress::Upload::new(offset, bytes.len() as u64);
    while offset < bytes.len() as u64 {
        let end = (offset as usize + CHUNK).min(bytes.len());
        send(&Request::Upload {
            id: id.clone(),
            offset,
            data: base64(&bytes[offset as usize..end]),
        })?;
        offset = end as u64;
        shown.sent(offset);
    }
    Ok(id)
}

fn parse_time(text: &str) -> Result<u64, String> {
    let seconds = |s: &str| {
        s.parse::<u64>()
            .map_err(|_| format!("--at {text}: seconds since the epoch, or +SECONDS"))
    };
    Ok(match text.strip_prefix('+') {
        Some(later) => line::now_ms() + seconds(later)? * 1000,
        None => seconds(text)? * 1000,
    })
}

/// `bundle` without what the line on that PC already has, if that is anything. A PC that cannot say,
/// as one with an earlier `mvf`, gets the whole bundle.
fn reduced(
    file: &Path,
    name: &str,
    send: &dyn Fn(&Request) -> Result<String, String>,
) -> Option<PathBuf> {
    let have = send(&Request::Have { name: name.into() }).ok()?;
    let have: HashSet<String> = have.lines().map(str::to_string).collect();
    if have.is_empty() {
        return None;
    }
    eprintln!("comparing with what the PC has");
    let out = std::env::temp_dir().join(format!(
        "mvf-update-{}-{}.mvf",
        std::process::id(),
        line::now_ms()
    ));
    // A bundle that cannot be read is sent as it is, for the PC to say what is wrong with it.
    match bundle::reduce(file, &have, &out) {
        Ok(omitted) if omitted > 0 => {
            let size = |p: &Path| std::fs::metadata(p).map_or(0, |m| m.len()) as f64 / 1e6;
            eprintln!(
                "the PC has {omitted} of the files: sending {:.1} MB instead of {:.1} MB",
                size(&out),
                size(file)
            );
            Some(out)
        }
        _ => {
            let _ = std::fs::remove_file(&out);
            None
        }
    }
}

/// The request that installs what `args` names, once it has been sent; and whether what was sent
/// left files out, which `partial` allows.
fn add_request(
    args: &AddArgs,
    send: &dyn Fn(&Request) -> Result<String, String>,
    partial: bool,
) -> Result<(Request, bool), String> {
    let read =
        |path: &Path| std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()));
    let signature = bundle::signature_of(&args.bundle);
    let mut trust = Vec::new();
    for t in &args.trust_signer {
        trust.push(if t.starts_with("ed25519:") {
            t.clone()
        } else {
            read(Path::new(t))?.trim().to_string()
        });
    }
    let smaller = if partial {
        line_of(args).and_then(|name| reduced(&args.bundle, &name, send))
    } else {
        None
    };
    let sent = upload(smaller.as_deref().unwrap_or(&args.bundle), send);
    if let Some(file) = &smaller {
        let _ = std::fs::remove_file(file);
    }
    let request = Request::Add {
        upload: sent?,
        name: args.name.clone(),
        signature: signature.is_file().then(|| read(&signature)).transpose()?,
        site: args.site.as_deref().map(read).transpose()?,
        trust,
        start: !args.no_start,
        at_ms: args.at.as_deref().map(parse_time).transpose()?,
        limits: LineLimits {
            memory_mib: args.memory_mib,
            cpus: args.cpus,
            priority: args.priority.clone(),
            deadline_ms: args.deadline_ms,
            disk_quota_mib: args.disk_quota_mib,
        },
    };
    Ok((request, smaller.is_some()))
}

/// The line `args` installs.
fn line_of(args: &AddArgs) -> Option<String> {
    args.name
        .clone()
        .or_else(|| bundle::manifest_of(&args.bundle).ok().map(|m| m.id))
}

/// The line's report as the PC has it now. `earlier` remembers an agent that only has it in
/// `status`, so that it is not asked, and does not note down, the other every time.
fn report_of(door: &Door, name: &str, earlier: &AtomicBool) -> Option<Value> {
    if !earlier.load(Ordering::Relaxed) {
        let request = Request::Progress { name: name.into() };
        match door.send(&request) {
            Ok(text) => {
                let view: Value = serde_json::from_str(&text).ok()?;
                return view.is_object().then_some(view);
            }
            Err(e) => earlier.store(e.starts_with("unknown request"), Ordering::Relaxed),
        }
    }
    let request = Request::Status {
        name: Some(name.into()),
        json: true,
    };
    let mut all: Value = serde_json::from_str(&door.send(&request).ok()?).ok()?;
    let view = all[0]["progress"].take();
    view.is_object().then_some(view)
}

/// Sends `request` and, until it is answered, says which step the PC is in.
fn followed(
    door: &Door,
    target: &Target,
    name: Option<&str>,
    request: &Request,
) -> Result<String, String> {
    let Some(name) = name else {
        return door.send(request);
    };
    // The report of the operation before stays until this one begins.
    let earlier = AtomicBool::new(false);
    let before = report_of(door, name, &earlier).map(|v| v["startedMs"].clone());
    let answered = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let watching = scope.spawn(|| {
            // Its own connection: the other one waits for the answer.
            let Ok(door) = Door::open(target) else { return };
            let mut steps = progress::Steps::default();
            loop {
                let last = answered.load(Ordering::Acquire);
                if let Some(view) = report_of(&door, name, &earlier)
                    && before.as_ref() != Some(&view["startedMs"])
                {
                    steps.show(&view);
                }
                if last {
                    break;
                }
                std::thread::park_timeout(Duration::from_millis(500));
            }
            steps.end();
        });
        let result = door.send(request);
        answered.store(true, Ordering::Release);
        watching.thread().unpark();
        result
    })
}

/// Keeps a line's log within bounds: two older files beside the current one.
fn rotate(log: &Path) {
    if std::fs::metadata(log).map_or(0, |m| m.len()) < LOG_LIMIT {
        return;
    }
    let numbered = |n: u32| log.with_extension(format!("log.{n}"));
    let _ = std::fs::rename(numbered(1), numbered(2));
    if std::fs::copy(log, numbered(1)).is_ok() {
        // The engine appends, so emptying the file it holds open is enough.
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(log);
    }
}

/// Starts what should run and does not, with a growing pause and a limit.
fn supervise(busy: &Arc<Mutex<BTreeMap<String, ()>>>) {
    for name in line::names() {
        let Ok(line) = Line::installed(&name) else {
            continue;
        };
        rotate(&line.log_path());
        if !line.wants_restart() {
            continue;
        }
        if busy
            .lock()
            .map_or(true, |mut b| b.insert(name.clone(), ()).is_some())
        {
            continue;
        }
        let busy = busy.clone();
        std::thread::spawn(move || {
            if let Ok(mut line) = Line::installed(&name)
                && let Ok(_lock) = line.lock()
                // Someone may have acted while this waited for the line.
                && line.reload().is_ok()
                && line.wants_restart()
            {
                match line.restart() {
                    Ok(()) => eprintln!("{name}: started"),
                    Err(why) => eprintln!("{name}: {why}"),
                }
            }
            if let Ok(mut b) = busy.lock() {
                b.remove(&name);
            }
        });
    }
}

/// What the service, the logon start and `agent run` run: the agent itself or, on a PC that
/// takes updates, the process that watches over it.
pub fn start() -> Result<(), String> {
    if settings::takes_updates() && !update::supervised() {
        return update::supervise(&endpoint(), trusted_here);
    }
    update::break_for_test();
    serve()
}

/// The agent: restores the lines, keeps them running and answers commands. Never returns unless
/// the endpoint cannot be served.
pub fn serve() -> Result<(), String> {
    let root = line::root();
    std::fs::create_dir_all(&root).map_err(|e| format!("{}: {e}", root.display()))?;
    let name = endpoint_name();
    let dir = if cfg!(windows) { root } else { socket_dir() };
    let settings = settings::load()?;
    if let Some(address) = settings.listen.clone() {
        let pki = settings
            .pki
            .clone()
            .ok_or("`listen` needs `pki` in agent.json")?;
        std::thread::spawn(move || {
            if let Err(e) = remote::serve(&address, &pki) {
                eprintln!("remote endpoint: {e}");
            }
        });
    }
    if let Some(address) = settings.metrics.clone() {
        std::thread::spawn(move || {
            if let Err(e) = serve_metrics(&address) {
                eprintln!("metrics on {address}: {e}");
            }
        });
    }
    if let Some(server) = settings.server.clone() {
        let settings = settings.clone();
        std::thread::spawn(move || sync::run(&settings, &server));
    }
    if let Some(collect) = settings.collect.clone() {
        std::thread::spawn(move || collect::upload_loop(collect));
    }
    std::thread::spawn(move || {
        let busy = Arc::new(Mutex::new(BTreeMap::new()));
        let followed = Arc::new(Mutex::new(BTreeMap::new()));
        loop {
            supervise(&busy);
            scheduled(&settings, &followed);
            std::thread::sleep(Duration::from_secs(1));
        }
    });
    eprintln!(
        "mvf-agent: lines in {}, listening on {}",
        line::root().display(),
        endpoint()
    );
    local::serve(&dir, &name, Arc::new(answer)).map_err(|e| format!("{}: {e}", endpoint()))
}

fn run_command(command: AgentCommand, target: &Target) -> Result<String, String> {
    let request = match command {
        AgentCommand::Install {
            trust_signer,
            user,
            elevated,
            account,
        } => {
            return if user {
                service::install_user(&trust_signer, elevated, account)
            } else {
                service::install(&trust_signer)
            };
        }
        AgentCommand::Uninstall { user } => {
            return if user {
                service::uninstall_user()
            } else {
                service::uninstall()
            };
        }
        AgentCommand::Run {
            service: managed,
            hidden,
            attached,
        } => {
            if attached {
                std::thread::spawn(|| {
                    let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
                    std::process::exit(0);
                });
            }
            let done = match (managed, hidden) {
                (true, _) => service::run(),
                (false, true) => service::run_hidden(),
                (false, false) => start(),
            };
            return done.map(|()| String::new());
        }
        AgentCommand::Pki { command } => return pki(command),
        AgentCommand::Watch { name } => {
            let door = Door::open(target)?;
            let remote = door.remote.ok_or("`watch` needs --host")?;
            return remote
                .watch(&name, &mut std::io::stdout())
                .map(|()| String::new());
        }
        AgentCommand::Add(args) => {
            let door = Door::open(target)?;
            let name = line_of(&args);
            let add = |partial| {
                let (request, reduced) = add_request(&args, &|r| door.send(r), partial)?;
                Ok::<_, String>((followed(&door, target, name.as_deref(), &request), reduced))
            };
            return match add(true)? {
                (Err(e), true) if e.contains(bundle::GONE) => {
                    eprintln!("the PC no longer has all of it: sending the whole bundle");
                    add(false)?.0
                }
                (result, _) => result,
            };
        }
        AgentCommand::Start { name } => Request::Start { name },
        AgentCommand::Stop { name, all } => {
            if name.is_none() && !all {
                return Err("name a line, or pass --all".into());
            }
            Request::Stop { name }
        }
        AgentCommand::Status { name, json } => Request::Status { name, json },
        AgentCommand::Logs { name, tail } => Request::Logs { name, tail },
        AgentCommand::Rollback { name } => {
            let door = Door::open(target)?;
            let request = Request::Rollback { name: name.clone() };
            return followed(&door, target, Some(&name), &request);
        }
        AgentCommand::Remove { name } => Request::Remove { name },
        AgentCommand::Activate { name } => Request::Activate { name },
        AgentCommand::Metrics => Request::Metrics,
        AgentCommand::Version => Request::Version,
        AgentCommand::UpdateSign {
            binary,
            key,
            version,
            platform,
        } => return update::sign(&binary, &key, version, platform),
        AgentCommand::Update { binary, revert } => {
            let Some(binary) = binary.filter(|_| !revert) else {
                return Door::open(target)?.send(&Request::UpdateRevert);
            };
            let file = bundle::signature_of(&binary);
            let signature = std::fs::read_to_string(&file).map_err(|e| {
                format!(
                    "{}: {e} (sign with `mvf agent update-sign`)",
                    file.display()
                )
            })?;
            let door = Door::open(target)?;
            let upload = upload(&binary, &|r| door.send(r))?;
            return door.send(&Request::Update { upload, signature });
        }
        AgentCommand::Resources { name } => Request::Resources { name },
        AgentCommand::Config { command } => match command {
            ConfigCommand::Get { name } => Request::ConfigGet { name },
            ConfigCommand::Revert { name } => Request::ConfigRevert {
                name,
                who: "local".into(),
            },
            ConfigCommand::Set {
                name,
                field,
                value,
                secret,
            } => {
                let (node, field) = field
                    .split_once('.')
                    .ok_or("write the field as node.field")?;
                Request::ConfigSet {
                    name,
                    node: node.into(),
                    field: field.into(),
                    value: serde_json::from_str(&value).unwrap_or(Value::String(value)),
                    secret,
                    who: "local".into(),
                }
            }
        },
    };
    Door::open(target)?.send(&request)
}

pub fn run(command: AgentCommand, target: &Target) -> ExitCode {
    match run_command(command, target) {
        Ok(text) => {
            if !text.is_empty() {
                println!("{text}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => super::fail(1, e),
    }
}
