//! `mvf agent`: every line of this PC, from one place.
//!
//! The commands and the service do the same work: [`execute`] on the lines in [`line::root`]. With
//! an agent running, a command is sent to it, so the lines belong to its account; without one (a
//! developer's PC) the command does the work itself. The agent is not in the frame path: each line
//! is its own `mvf run`, and stays running when the agent stops.

use std::collections::BTreeMap;
use std::io::{Seek, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::{Args, Subcommand};
use mvf_management::local;
use mvf_management::preview::{base64, unbase64};
use mvf_storage::Digest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::line::{self, Line, LineLimits};
use super::service;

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
}

#[derive(Debug, Subcommand)]
pub enum AgentCommand {
    /// Install the agent as a service that starts with the system (needs administrator rights).
    Install {
        /// Require bundles to be signed by this key (repeatable).
        #[arg(long = "trust-signer")]
        trust_signer: Vec<String>,
    },
    /// Remove the service. Lines keep running and stay installed.
    Uninstall,
    /// Run the agent in this terminal (what the service runs).
    Run {
        /// Started by the Windows service manager.
        #[arg(long, hide = true)]
        service: bool,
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
    Add {
        upload: String,
        name: Option<String>,
        signature: Option<String>,
        site: Option<String>,
        trust: Vec<String>,
        start: bool,
        limits: LineLimits,
    },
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

pub fn execute(request: Request) -> Result<String, String> {
    match request {
        Request::Upload { id, offset, data } => {
            let path = incoming(&id)?;
            let bytes = unbase64(&data).ok_or("data is not base64")?;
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
        Request::Add {
            upload,
            name,
            signature,
            site,
            mut trust,
            start,
            limits,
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
                None => super::bundle::read(&file, None)?.id,
            };
            let mut line = Line::open(&name)?;
            let _lock = line.lock()?;
            let result = line.apply(&file, site.as_deref(), &trust, start, limits);
            if result.is_ok() {
                let _ = std::fs::remove_file(super::bundle::signature_of(&file));
                let _ = std::fs::remove_file(&file);
            }
            result
        }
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
                let mut line = Line::installed(&name)?;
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
                all.push(Line::installed(&name)?.status());
            }
            if asked {
                return serde_json::to_string_pretty(&all).map_err(|e| e.to_string());
            }
            Ok(if all.is_empty() {
                "no lines are installed".into()
            } else {
                all.iter()
                    .map(line::Status::to_string)
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        }
        Request::Logs { name, tail } => {
            let text = std::fs::read(Line::installed(&name)?.log_path()).unwrap_or_default();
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
            let mut line = Line::installed(&name)?;
            let _lock = line.lock()?;
            line.remove()
        }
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

/// Sends a request to the agent, or does it here when none runs.
fn dispatch(request: &Request) -> Result<String, String> {
    let value = serde_json::to_value(request).map_err(|e| e.to_string())?;
    let reply = match local::call(&endpoint(), &value) {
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
    };
    let text = reply["text"].as_str().unwrap_or_default().to_string();
    if reply["ok"] == true {
        Ok(text)
    } else {
        Err(text)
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
    let mut offset = if have < bytes.len() as u64 { have } else { 0 };
    while offset < bytes.len() as u64 {
        let end = (offset as usize + CHUNK).min(bytes.len());
        send(&Request::Upload {
            id: id.clone(),
            offset,
            data: base64(&bytes[offset as usize..end]),
        })?;
        offset = end as u64;
    }
    Ok(id)
}

/// The request that installs what `args` names, once it has been sent.
pub fn add_request(
    args: &AddArgs,
    send: &dyn Fn(&Request) -> Result<String, String>,
) -> Result<Request, String> {
    let read =
        |path: &Path| std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()));
    let signature = super::bundle::signature_of(&args.bundle);
    let mut trust = Vec::new();
    for t in &args.trust_signer {
        trust.push(if t.starts_with("ed25519:") {
            t.clone()
        } else {
            read(Path::new(t))?.trim().to_string()
        });
    }
    Ok(Request::Add {
        upload: upload(&args.bundle, send)?,
        name: args.name.clone(),
        signature: signature.is_file().then(|| read(&signature)).transpose()?,
        site: args.site.as_deref().map(read).transpose()?,
        trust,
        start: !args.no_start,
        limits: LineLimits {
            memory_mib: args.memory_mib,
            cpus: args.cpus,
            priority: args.priority.clone(),
            deadline_ms: args.deadline_ms,
            disk_quota_mib: args.disk_quota_mib,
        },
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

/// The agent: restores the lines, keeps them running and answers commands. Never returns unless
/// the endpoint cannot be served.
pub fn serve() -> Result<(), String> {
    let root = line::root();
    std::fs::create_dir_all(&root).map_err(|e| format!("{}: {e}", root.display()))?;
    let name = endpoint_name();
    let dir = if cfg!(windows) { root } else { socket_dir() };
    std::thread::spawn(|| {
        let busy = Arc::new(Mutex::new(BTreeMap::new()));
        loop {
            supervise(&busy);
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

fn run_command(command: AgentCommand) -> Result<String, String> {
    let request = match command {
        AgentCommand::Install { trust_signer } => return service::install(&trust_signer),
        AgentCommand::Uninstall => return service::uninstall(),
        AgentCommand::Run { service: managed } => {
            return if managed { service::run() } else { serve() }.map(|()| String::new());
        }
        AgentCommand::Add(args) => add_request(&args, &dispatch)?,
        AgentCommand::Start { name } => Request::Start { name },
        AgentCommand::Stop { name, all } => {
            if name.is_none() && !all {
                return Err("name a line, or pass --all".into());
            }
            Request::Stop { name }
        }
        AgentCommand::Status { name, json } => Request::Status { name, json },
        AgentCommand::Logs { name, tail } => Request::Logs { name, tail },
        AgentCommand::Rollback { name } => Request::Rollback { name },
        AgentCommand::Remove { name } => Request::Remove { name },
    };
    dispatch(&request)
}

pub fn run(command: AgentCommand) -> ExitCode {
    match run_command(command) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(e) => super::fail(1, e),
    }
}
