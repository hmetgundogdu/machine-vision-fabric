//! `mvf fleet`: every PC from one place.
//!
//! The server only keeps what each line of each PC should be. A PC's agent connects out to it,
//! reports what is, and applies what differs; lines start, run and recover without the server, and
//! it is never part of a production decision.
//!
//! ```text
//! <dir>/fleet.json    devices, desired state, the last report of each, rollouts
//! <dir>/bundles/      the versions to hand out, by digest
//! <dir>/pki/          certificates and roles
//! <dir>/audit.jsonl   who asked for what
//! ```

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::Subcommand;
use mvf_management::preview::{base64, unbase64};
use mvf_management::{Audit, Role};
use mvf_remote::{AccessList, pki};
use mvf_storage::Digest;
use rustls::{ServerConnection, StreamOwned};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::api;
use super::line::now_ms;
use super::live::{self, Watched};
use super::remote::{self, Remote, Slot};

const PORT: u16 = 7444;
const CHUNK: usize = 1024 * 1024;
/// A PC not heard from for this long is offline.
const OFFLINE: u64 = 30_000;
/// How long a line must stay running on the new version before a rollout goes on.
const SETTLE: u64 = 20_000;
/// How long a reduced bundle is kept for the next PC that has the same.
const DELTA_KEPT: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a single setting waits for its PC unless the request says otherwise.
const SETTING_TTL: u64 = 24 * 60 * 60;
/// Connections the server serves at a time; more are closed at once.
const MAX_CONNECTIONS: usize = 512;

/// What one line of one PC should be.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Desired {
    /// Counts changes; a PC applies each once.
    pub revision: u64,
    /// The bundle, by digest.
    pub bundle: Option<String>,
    pub previous: Option<String>,
    pub running: bool,
    /// A site config sent to the PC, kept only until the PC has answered: it owns its settings.
    pub site: Option<String>,
    /// The revision that sent `site`.
    pub site_revision: u64,
    /// The revision that last asked for a restart.
    pub restart_revision: u64,
    /// One setting to change, until the PC has answered. It has its own number and leaves
    /// `revision` alone, so it starts and stops nothing.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setting: Option<Setting>,
    /// A setting that was given up before the PC was heard from.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expired: Option<SettingResult>,
}

/// A request to change one field of a line, once.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct Setting {
    pub id: u64,
    /// The certificate that asked; the PC's history names it.
    pub who: String,
    pub node: String,
    pub field: String,
    pub value: Value,
    /// The config version the change was made against; another one is a conflict.
    pub based_on: usize,
    pub secret: bool,
    pub expires_ms: u64,
}

/// What a PC made of a [`Setting`].
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct SettingResult {
    pub id: u64,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub config_version: usize,
}

impl Desired {
    /// Forgets a sent site config once the PC has applied or refused it, so that a later change
    /// made on the PC stays. A line the PC does not have yet keeps it for its first install.
    fn answered(&mut self, reported: &Reported) {
        // A `fleet.json` written before `site_revision` existed has none.
        let sent = match self.site_revision {
            0 => self.revision,
            n => n,
        };
        if reported.version.is_some() && reported.revision >= sent {
            self.site = None;
        }
    }
}

/// What a PC says about one line.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Reported {
    pub state: String,
    pub version: Option<String>,
    pub config_version: usize,
    /// The last revision it applied, and why that failed, if it did.
    pub revision: u64,
    pub error: Option<String>,
    /// The step of what runs now, if anything does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    pub percent: Option<u64>,
    /// The last single setting it answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub setting: Option<SettingResult>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Device {
    pub site: String,
    pub os: String,
    pub seen_ms: u64,
    /// When the certificate it last reported with ends, in seconds since the epoch.
    pub cert_until: Option<i64>,
    /// What its agent can do beyond the first version (`set`).
    pub features: Vec<String>,
    pub desired: BTreeMap<String, Desired>,
    pub reported: BTreeMap<String, Reported>,
}

/// One PC at a time, the first alone: the next only after the one before is healthy.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Rollout {
    pub line: String,
    pub bundle: String,
    pub waiting: Vec<String>,
    pub done: Vec<String>,
    pub current: Option<String>,
    pub healthy_since_ms: Option<u64>,
    pub stopped: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Fleet {
    pub devices: BTreeMap<String, Device>,
    pub rollout: Option<Rollout>,
}

#[derive(Debug, Subcommand)]
pub enum FleetCommand {
    /// Make the server's directory: certificate authority and server certificate.
    Init {
        dir: PathBuf,
        #[arg(long = "name", required = true)]
        names: Vec<String>,
    },
    /// Admit a PC and make its certificate (copy `ca.pem` and `clients/<device>.*` to it).
    Enrol {
        dir: PathBuf,
        device: String,
        #[arg(long, default_value = "")]
        site: String,
    },
    /// Admit a person as `observer` or `operator`.
    User {
        dir: PathBuf,
        name: String,
        #[arg(long, value_parser = ["observer", "operator"])]
        role: String,
    },
    /// Refuse a PC or a person from now on.
    Revoke { dir: PathBuf, name: String },
    /// Run the server.
    Serve {
        dir: PathBuf,
        #[arg(long, default_value = "0.0.0.0:7444")]
        listen: String,
        /// Also serve the HTTPS API here (for example `0.0.0.0:7445`); off without it.
        #[arg(long)]
        api: Option<String>,
    },
    /// Every PC and line: desired against actual.
    Status(Where),
    /// Start a line.
    Start {
        device: String,
        line: String,
        #[command(flatten)]
        at: Where,
    },
    /// Stop a line.
    Stop {
        device: String,
        line: String,
        #[command(flatten)]
        at: Where,
    },
    /// Stop a line and start it again.
    Restart {
        device: String,
        line: String,
        #[command(flatten)]
        at: Where,
    },
    /// The graph of a line and what its nodes produce, as lines of JSON.
    Watch {
        device: String,
        line: String,
        /// Stop after this many cycles.
        #[arg(long)]
        cycles: Option<u64>,
        #[command(flatten)]
        at: Where,
    },
    /// Set a line's site config from a file.
    Config {
        device: String,
        line: String,
        site: PathBuf,
        #[command(flatten)]
        at: Where,
    },
    /// Change one setting of a line: `node.field value`, applied once by the PC.
    Set {
        device: String,
        line: String,
        field: String,
        /// JSON; a bare word is a string.
        value: String,
        /// The config version `status` shows; the PC refuses the change if it has moved on.
        #[arg(long)]
        based_on: usize,
        /// Write-only: never shown or logged.
        #[arg(long)]
        secret: bool,
        #[command(flatten)]
        at: Where,
    },
    /// Put a bundle on PCs, one first; stops by itself when health fails.
    Rollout {
        bundle: PathBuf,
        #[arg(long = "to", required = true, value_delimiter = ',')]
        devices: Vec<String>,
        #[command(flatten)]
        at: Where,
    },
    /// Back to the version before, on one PC.
    Rollback {
        device: String,
        line: String,
        #[command(flatten)]
        at: Where,
    },
}

/// Which server a command is for.
#[derive(Debug, clap::Args)]
pub struct Where {
    /// The fleet server (`host[:port]`).
    #[arg(long)]
    server: String,
    /// Certificates (`ca.pem`, `clients/`).
    #[arg(long)]
    pki: PathBuf,
    /// The client certificate to show.
    #[arg(long = "as", default_value = "operator")]
    identity: String,
}

fn load(dir: &Path) -> Result<Fleet, String> {
    let file = dir.join("fleet.json");
    match std::fs::read(&file) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", file.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Fleet::default()),
        Err(e) => Err(format!("{}: {e}", file.display())),
    }
}

fn save(dir: &Path, fleet: &Fleet) -> Result<(), String> {
    let file = dir.join("fleet.json");
    let partial = dir.join("fleet.json.part");
    let bytes = serde_json::to_vec_pretty(fleet).map_err(|e| e.to_string())?;
    std::fs::write(&partial, bytes)
        .and_then(|()| std::fs::rename(&partial, &file))
        .map_err(|e| format!("{}: {e}", file.display()))
}

/// The entry of a line, made from what the PC says when the server has none, so that an order
/// about one thing does not also stop a line that was started on the PC.
fn entry<'a>(device: &'a mut Device, line: &str) -> &'a mut Desired {
    let running = device
        .reported
        .get(line)
        .is_some_and(|r| matches!(r.state.as_str(), "running" | "starting" | "down"));
    device
        .desired
        .entry(line.to_string())
        .or_insert_with(|| Desired {
            running,
            ..Desired::default()
        })
}

/// Gives up settings nobody came for in time.
fn expire(fleet: &mut Fleet, now: u64) {
    let lines = fleet
        .devices
        .values_mut()
        .flat_map(|d| d.desired.values_mut());
    for line in lines {
        if let Some(setting) = line.setting.take_if(|s| s.expires_ms <= now) {
            line.expired = Some(SettingResult {
                id: setting.id,
                ok: false,
                error: Some("expired before the PC answered".into()),
                config_version: setting.based_on,
            });
        }
    }
}

/// Moves a rollout on, or stops it, from what the PCs report.
pub fn advance(fleet: &mut Fleet, now: u64) {
    let Some(mut rollout) = fleet.rollout.take() else {
        return;
    };
    if rollout.stopped.is_none() {
        if let Some(name) = rollout.current.clone() {
            let device = fleet.devices.get(&name);
            let desired = device.and_then(|d| d.desired.get(&rollout.line));
            let reported = device.and_then(|d| d.reported.get(&rollout.line));
            if let (Some(desired), Some(reported)) = (desired, reported)
                && reported.revision >= desired.revision
            {
                if let Some(error) = &reported.error {
                    rollout.stopped = Some(format!("{name}: {error}"));
                } else if reported.state != "running" {
                    // It applied and then fell over.
                    if rollout.healthy_since_ms.is_some() {
                        rollout.stopped =
                            Some(format!("{name}: {} after the update", reported.state));
                    }
                } else {
                    let since = *rollout.healthy_since_ms.get_or_insert(now);
                    if now.saturating_sub(since) >= SETTLE {
                        rollout.done.push(name);
                        rollout.current = None;
                        rollout.healthy_since_ms = None;
                    }
                }
            }
        }
        if rollout.current.is_none() && rollout.stopped.is_none() && !rollout.waiting.is_empty() {
            let name = rollout.waiting.remove(0);
            if let Some(device) = fleet.devices.get_mut(&name) {
                let line = device.desired.entry(rollout.line.clone()).or_default();
                line.previous = line.bundle.replace(rollout.bundle.clone());
                line.running = true;
                line.revision += 1;
                rollout.current = Some(name);
            }
        }
    }
    fleet.rollout = Some(rollout);
}

/// What another PC said, without anything a terminal would act on.
fn printable(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(300).collect()
}

fn status_text(fleet: &Fleet, now: u64) -> String {
    let mut out = format!(
        "{:<16} {:<10} {:<8} {:<16} {:<10} {:<10} {:<7} {}",
        "DEVICE", "SITE", "CONTACT", "LINE", "STATE", "VERSION", "CONFIG", "DESIRED"
    );
    for (name, device) in &fleet.devices {
        let contact = if device.seen_ms == 0 {
            "never".to_string()
        } else if now.saturating_sub(device.seen_ms) > OFFLINE {
            "offline".into()
        } else {
            "online".into()
        };
        let lines: std::collections::BTreeSet<&String> = device
            .desired
            .keys()
            .chain(device.reported.keys())
            .collect();
        if lines.is_empty() {
            out.push_str(&format!("\n{name:<16} {:<10} {contact:<8} -", device.site));
        }
        for line in lines {
            let reported = device.reported.get(line).cloned().unwrap_or_default();
            let shown = printable(line);
            let desired = match device.desired.get(line) {
                None => "-".to_string(),
                Some(d) if d.setting.is_some() => "setting pending".into(),
                // Only a setting was ever sent: nothing else is asked of the line.
                Some(d) if d.revision == 0 => match &reported.setting {
                    Some(r) if !r.ok => format!(
                        "setting refused: {}",
                        printable(r.error.as_deref().unwrap_or_default())
                    ),
                    _ => "-".to_string(),
                },
                Some(d) if reported.revision < d.revision => match &reported.step {
                    // What an offline PC said last is not what it does now.
                    Some(step) if contact == "online" => {
                        let step = printable(step);
                        let percent = reported
                            .percent
                            .map_or_else(String::new, |p| format!(" {p}%"));
                        format!("pending: {step}{percent}")
                    }
                    _ => "pending".into(),
                },
                Some(_) if reported.error.is_some() => {
                    let error = reported.error.as_deref().unwrap_or_default();
                    format!(
                        "failed: {}",
                        printable(error.lines().next().unwrap_or_default())
                    )
                }
                Some(d) if d.running != (reported.state == "running") => {
                    format!(
                        "should be {}",
                        if d.running { "running" } else { "stopped" }
                    )
                }
                Some(_) => "as asked".into(),
            };
            out.push_str(&format!(
                "\n{name:<16} {:<10} {contact:<8} {shown:<16} {:<10} {:<10} {:<7} {desired}",
                device.site,
                printable(&reported.state),
                printable(reported.version.as_deref().unwrap_or("-")),
                reported.config_version,
            ));
        }
    }
    if let Some(r) = &fleet.rollout {
        out.push_str(&format!(
            "\nrollout of {}: {} done, on {}, {} waiting{}",
            r.line,
            r.done.len(),
            r.current.as_deref().unwrap_or("none"),
            r.waiting.len(),
            r.stopped
                .as_ref()
                .map(|s| format!("; STOPPED: {s}"))
                .unwrap_or_default()
        ));
    }
    out
}

/// Why a request was refused, with the HTTP status that says the same.
#[derive(Debug)]
pub struct Refusal {
    pub status: u16,
    pub text: String,
}

impl Refusal {
    pub fn new(status: u16, text: impl Into<String>) -> Self {
        Self {
            status,
            text: text.into(),
        }
    }
}

impl From<String> for Refusal {
    fn from(text: String) -> Self {
        Self::new(400, text)
    }
}

impl From<&str> for Refusal {
    fn from(text: &str) -> Self {
        Self::new(400, text)
    }
}

pub struct Server {
    dir: PathBuf,
    fleet: Mutex<Fleet>,
    audit: Audit,
    watched: Watched,
}

impl Server {
    /// When the server's own certificate ends.
    fn cert_until(&self) -> Option<i64> {
        pki::expires(&self.dir.join("pki/server.pem")).ok()
    }

    /// The certificates whose end this server knows.
    fn certificates(&self, fleet: &Fleet) -> String {
        let devices = fleet
            .devices
            .iter()
            .filter_map(|(name, d)| Some((format!("of {name}"), d.cert_until?)));
        self.cert_until()
            .map(|until| ("of this server".to_string(), until))
            .into_iter()
            .chain(devices)
            .map(|(what, until)| format!("\n{}", remote::certificate_left(&what, until)))
            .collect()
    }

    fn bundle_path(&self, digest: &str) -> Result<PathBuf, String> {
        let digest = Digest::parse(digest)?;
        Ok(self.dir.join("bundles").join(digest.hex()))
    }

    /// A PC's report; the reply is what its lines should be.
    fn report(&self, device: &str, request: &Value, until: Option<i64>) -> Result<Value, String> {
        let mut fleet = self.fleet.lock().map_err(|e| e.to_string())?;
        let known = fleet
            .devices
            .get_mut(device)
            .ok_or_else(|| format!("`{device}` is not enrolled as a PC"))?;
        known.seen_ms = now_ms();
        known.cert_until = until;
        known.os = request["os"].as_str().unwrap_or_default().into();
        known.reported =
            serde_json::from_value(request["lines"].clone()).map_err(|e| e.to_string())?;
        known.features = serde_json::from_value(request["features"].clone()).unwrap_or_default();
        for (line, desired) in &mut known.desired {
            if let Some(reported) = known.reported.get(line) {
                desired.answered(reported);
                let answered = reported.setting.as_ref().map(|r| r.id);
                if desired.setting.as_ref().map(|s| s.id) == answered {
                    desired.setting = None;
                }
            }
        }
        expire(&mut fleet, now_ms());
        let known = fleet
            .devices
            .get_mut(device)
            .ok_or_else(|| format!("`{device}` is not enrolled as a PC"))?;
        let mut desired = known.desired.clone();
        // An agent that does not take single settings is not sent any.
        if !known.features.iter().any(|f| f == "set") {
            desired.values_mut().for_each(|d| d.setting = None);
        }
        advance(&mut fleet, now_ms());
        save(&self.dir, &fleet)?;
        let watch = self.watched.wanted(device, now_ms());
        let mut reply = json!({"ok": true, "desired": desired, "watch": watch});
        // Renewing needs the CA key, which some keep elsewhere.
        if self.dir.join("pki/ca.key").is_file() {
            reply["features"] = json!(["renew"]);
        }
        Ok(reply)
    }

    /// A bundle holds the line's code and models: for PCs and operators only.
    fn may_download(&self, who: &str, role: Role) -> Result<(), String> {
        if role < Role::Operator
            && !self
                .fleet
                .lock()
                .map_err(|e| e.to_string())?
                .devices
                .contains_key(who)
        {
            return Err("downloading a bundle needs the operator role".into());
        }
        Ok(())
    }

    /// The bundle without the files a PC says it has, made once for each such set.
    fn delta(&self, request: &Value) -> Result<Value, String> {
        let of = request["bundle"].as_str().unwrap_or_default();
        let path = self.bundle_path(of)?;
        let mut have: Vec<String> =
            serde_json::from_value(request["have"].clone()).map_err(|e| e.to_string())?;
        have.sort();
        let key = Digest::of(format!("{of}\n{}", have.join("\n")).as_bytes());
        let dir = self.dir.join("bundles/deltas");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        // They are cheap to make again.
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > DELTA_KEPT));
            if old {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        let file = dir.join(key.hex());
        if !file.is_file() {
            static PARTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let part = dir.join(format!(
                "{}.{}.part",
                key.hex(),
                PARTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            ));
            let have = have.into_iter().collect();
            let omitted = super::bundle::reduce(&path, &have, &part)
                .inspect_err(|_| drop(std::fs::remove_file(&part)))?;
            if omitted == 0 {
                let _ = std::fs::remove_file(&part);
                return Ok(json!({"ok": true}));
            }
            if let Err(e) = std::fs::rename(&part, &file) {
                let _ = std::fs::remove_file(&part);
                if !file.is_file() {
                    return Err(e.to_string());
                }
            }
        }
        let bytes = std::fs::read(&file).map_err(|e| e.to_string())?;
        let signature = std::fs::read_to_string(super::bundle::signature_of(&path)).ok();
        Ok(
            json!({"ok": true, "delta": key.to_string(), "digest": Digest::of(&bytes).to_string(),
                  "size": bytes.len(), "signature": signature}),
        )
    }

    /// Who the certificate is, if the access list (read for every request) admits it.
    pub fn admit(&self, connection: &ServerConnection) -> Option<(String, Role, Option<i64>)> {
        let certificate = connection.peer_certificates()?.first()?;
        let list = AccessList::load(&self.dir.join("pki/access.json")).ok()?;
        let (who, role) = list.admit(&pki::fingerprint(certificate)).ok()?;
        Some((who, role, pki::expires_der(certificate).ok()))
    }

    /// [`Server::handle`], with a refusal noted in the audit log.
    pub fn answer(
        &self,
        who: &str,
        role: Role,
        until: Option<i64>,
        request: &Value,
    ) -> Result<Value, Refusal> {
        self.handle(who, role, until, request).inspect_err(|e| {
            self.audit.record(json!({"event": "refused", "who": who,
                "op": request["op"].as_str().map(printable), "error": printable(&e.text)}));
        })
    }

    /// A PC asks for a new certificate over the connection its present one opened.
    fn renew(&self, who: &str, connection: &ServerConnection, request: &Value) -> Value {
        let renewed = || -> Result<String, String> {
            let certificate = connection
                .peer_certificates()
                .and_then(|c| c.first())
                .ok_or("no client certificate")?;
            let fleet = self.fleet.lock().map_err(|e| e.to_string())?;
            if !fleet.devices.contains_key(who) {
                return Err("only a PC's certificate is renewed by the server".into());
            }
            drop(fleet);
            let until = pki::expires_der(certificate).map_err(|e| e.to_string())?;
            if !mvf_remote::renew::due(until) {
                return Err("the certificate is not due for renewal".into());
            }
            let csr = request["csr"].as_str().ok_or("no request to sign")?;
            mvf_remote::renew::sign(&self.dir.join("pki"), &pki::fingerprint(certificate), csr)
                .map(|(certificate, _)| certificate)
                .map_err(|e| e.to_string())
        };
        match renewed() {
            Ok(certificate) => {
                self.audit.record(json!({"event": "renewed", "who": who}));
                json!({"ok": true, "certificate": certificate})
            }
            Err(why) => {
                self.audit
                    .record(json!({"event": "refused", "who": who, "op": "renew", "error": why}));
                json!({"ok": false, "text": why})
            }
        }
    }

    pub fn refused_certificate(&self) {
        self.audit
            .record(json!({"event": "refused", "why": "certificate"}));
    }

    /// Everything a person may see of the fleet. No site file and no value is in it.
    fn inventory(&self, fleet: &Fleet, now: u64) -> Value {
        let devices: Vec<Value> = fleet
            .devices
            .iter()
            .map(|(name, device)| {
                let names: std::collections::BTreeSet<&String> = device
                    .desired
                    .keys()
                    .chain(device.reported.keys())
                    .collect();
                let lines: Vec<Value> = names
                    .into_iter()
                    .map(|line| {
                        let reported = device.reported.get(line);
                        let desired = device.desired.get(line);
                        let pending = desired.and_then(|d| d.setting.as_ref());
                        let answered = reported.and_then(|r| r.setting.as_ref());
                        let expired = desired.and_then(|d| d.expired.as_ref());
                        let last = [answered, expired]
                            .into_iter()
                            .flatten()
                            .max_by_key(|r| r.id);
                        json!({
                            "name": line,
                            "reported": reported.map(|r| json!({
                                "state": r.state, "version": r.version,
                                "configVersion": r.config_version, "error": r.error,
                                "step": r.step, "percent": r.percent,
                            })),
                            "asked": desired.filter(|d| d.revision > 0).map(|d| json!({
                                "running": d.running,
                                "pending": reported.is_none_or(|r| r.revision < d.revision),
                            })),
                            "setting": pending.map(|s| json!({
                                "id": s.id, "field": format!("{}.{}", s.node, s.field),
                                "basedOn": s.based_on, "who": s.who, "expiresMs": s.expires_ms,
                            })),
                            "lastSetting": last,
                        })
                    })
                    .collect();
                json!({
                    "name": name,
                    "site": device.site,
                    "os": device.os,
                    "online": device.seen_ms != 0 && now.saturating_sub(device.seen_ms) <= OFFLINE,
                    "seenMs": device.seen_ms,
                    "certificateUntil": device.cert_until,
                    "features": device.features,
                    "lines": lines,
                })
            })
            .collect();
        json!({"devices": devices, "rollout": fleet.rollout, "certificateUntil": self.cert_until()})
    }

    /// Takes one setting for a line, to be sent once.
    fn set(&self, fleet: &mut Fleet, who: &str, request: &Value, now: u64) -> Result<u64, Refusal> {
        let field = |k: &str| request[k].as_str().unwrap_or_default();
        let (name, line) = (field("device"), field("line"));
        let (node, key) = field("field")
            .split_once('.')
            .filter(|(n, f)| !n.is_empty() && !f.is_empty())
            .ok_or("write the field as node.field")?;
        let based_on = request["basedOn"]
            .as_u64()
            .ok_or("`basedOn` is the config version the change is made against")?
            as usize;
        let value = request.get("value").ok_or("`value` is missing")?.clone();
        let ttl = request["expiresInSeconds"]
            .as_u64()
            .unwrap_or(SETTING_TTL)
            .clamp(1, 30 * 24 * 60 * 60);
        let device = fleet
            .devices
            .get_mut(name)
            .ok_or_else(|| Refusal::new(404, format!("`{name}` is not enrolled")))?;
        let reported = device
            .reported
            .get(line)
            .filter(|r| r.version.is_some())
            .ok_or_else(|| Refusal::new(404, format!("{name} has no line `{line}`")))?;
        if !device.features.iter().any(|f| f == "set") {
            let why = format!("the agent of {name} cannot take single settings; update it");
            return Err(Refusal::new(422, why));
        }
        if reported.config_version != based_on {
            let why = format!(
                "conflict: the config of {name}/{line} is at version {}, not {based_on}",
                reported.config_version
            );
            return Err(Refusal::new(409, why));
        }
        let last = reported.setting.as_ref().map_or(0, |r| r.id);
        let target = entry(device, line);
        if target.setting.is_some() {
            let why = format!("a setting of {name}/{line} is still waiting for the PC");
            return Err(Refusal::new(409, why));
        }
        // Larger than every earlier one, also after the server lost its files.
        let id = now.max(last + 1);
        target.setting = Some(Setting {
            id,
            who: who.into(),
            node: node.into(),
            field: key.into(),
            value,
            based_on,
            secret: request["secret"] == true,
            expires_ms: now.saturating_add(ttl * 1000),
        });
        Ok(id)
    }

    pub fn handle(
        &self,
        who: &str,
        role: Role,
        until: Option<i64>,
        request: &Value,
    ) -> Result<Value, Refusal> {
        let op = request["op"].as_str().unwrap_or_default();
        match op {
            "report" => return Ok(self.report(who, request, until)?),
            // Kept under the sender's own name, so a PC can only speak for itself.
            "publish" => {
                let watched = self.watched.publish(who, request, now_ms());
                return Ok(json!({"ok": true, "watched": watched}));
            }
            "watch" => {
                let fleet = self.fleet.lock().map_err(|e| e.to_string())?;
                if fleet.devices.contains_key(who) {
                    return Err(Refusal::new(403, "a PC's certificate cannot watch"));
                }
                let device = request["device"].as_str().unwrap_or_default();
                let line = request["line"].as_str().unwrap_or_default();
                if !fleet.devices.contains_key(device) {
                    return Err(Refusal::new(404, format!("`{device}` is not enrolled")));
                }
                drop(fleet);
                // Like a line's own stream: an observer sees it run, not what it produces.
                let data = role >= Role::Previewer;
                let after = request["after"].as_u64().unwrap_or(0);
                let (reply, new) = self.watched.watch(device, line, after, data, now_ms());
                if new {
                    self.audit.record(
                        json!({"event": "watch", "who": who, "device": device, "line": line}),
                    );
                }
                return Ok(reply);
            }
            "delta" => {
                self.may_download(who, role)?;
                return Ok(self.delta(request)?);
            }
            "fetch" => {
                self.may_download(who, role)?;
                let path = match request["delta"].as_str() {
                    Some(key) => self
                        .dir
                        .join("bundles/deltas")
                        .join(Digest::parse(key)?.hex()),
                    None => self.bundle_path(request["bundle"].as_str().unwrap_or_default())?,
                };
                let offset = request["offset"].as_u64().unwrap_or(0);
                let mut file = std::fs::File::open(&path).map_err(|e| e.to_string())?;
                std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(offset))
                    .map_err(|e| e.to_string())?;
                let size = file.metadata().map_err(|e| e.to_string())?.len();
                let mut chunk = Vec::new();
                file.take(CHUNK as u64)
                    .read_to_end(&mut chunk)
                    .map_err(|e| e.to_string())?;
                let signature = std::fs::read_to_string(super::bundle::signature_of(&path)).ok();
                return Ok(
                    json!({"ok": true, "data": base64(&chunk), "size": size, "signature": signature}),
                );
            }
            _ => {}
        }
        let text = |s: String| Ok(json!({"ok": true, "text": s}));
        if op == "status" || op == "inventory" {
            let fleet = self.fleet.lock().map_err(|e| e.to_string())?;
            if fleet.devices.contains_key(who) {
                return Err(Refusal::new(
                    403,
                    "a PC's certificate cannot read the fleet",
                ));
            }
            return match op {
                "status" => text(status_text(&fleet, now_ms()) + &self.certificates(&fleet)),
                _ => Ok(self.inventory(&fleet, now_ms())),
            };
        }
        if role < Role::Operator {
            return Err(Refusal::new(403, format!("`{op}` needs the operator role")));
        }
        // A person, never a PC, changes what PCs should be.
        let mut fleet = self.fleet.lock().map_err(|e| e.to_string())?;
        if fleet.devices.contains_key(who) {
            return Err(Refusal::new(403, "a PC's certificate cannot give orders"));
        }
        let field = |k: &str| request[k].as_str().unwrap_or_default().to_string();
        if op == "upload" {
            let path = self.bundle_path(&field("bundle"))?;
            std::fs::create_dir_all(self.dir.join("bundles")).map_err(|e| e.to_string())?;
            let bytes = unbase64(&field("data")).ok_or("data is not base64")?;
            let offset = request["offset"].as_u64().unwrap_or(0);
            super::agent::upload_fits(offset, bytes.len())?;
            let mut file = std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                // A signature may come by itself, after the bundle.
                .truncate(offset == 0 && request["keep"] != true)
                .open(&path)
                .map_err(|e| e.to_string())?;
            let have = file.metadata().map_err(|e| e.to_string())?.len();
            if offset > have {
                let why = format!("{have} bytes have arrived, not {offset}");
                return Err(Refusal::new(409, why));
            }
            std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(offset))
                .and_then(|_| file.write_all(&bytes))
                .map_err(|e| e.to_string())?;
            if let Some(signature) = request["signature"].as_str() {
                std::fs::write(super::bundle::signature_of(&path), signature)
                    .map_err(|e| e.to_string())?;
            }
            return text("received".into());
        }
        let mut reply = json!({"ok": true});
        let done = if op == "set" {
            expire(&mut fleet, now_ms());
            let id = self.set(&mut fleet, who, request, now_ms())?;
            reply["id"] = json!(id);
            format!(
                "{}/{}: {} asked",
                field("device"),
                field("line"),
                field("field")
            )
        } else if op == "rollout" {
            let path = self.bundle_path(&field("bundle"))?;
            let manifest = super::bundle::read(&path, None)?;
            let devices: Vec<String> =
                serde_json::from_value(request["devices"].clone()).map_err(|e| e.to_string())?;
            if let Some(unknown) = devices.iter().find(|d| !fleet.devices.contains_key(*d)) {
                return Err(Refusal::new(404, format!("`{unknown}` is not enrolled")));
            }
            fleet.rollout = Some(Rollout {
                line: manifest.id.clone(),
                bundle: field("bundle"),
                waiting: devices,
                done: Vec::new(),
                current: None,
                healthy_since_ms: None,
                stopped: None,
            });
            advance(&mut fleet, now_ms());
            format!("rolling out {} {}", manifest.id, manifest.version)
        } else {
            let (device, line) = (field("device"), field("line"));
            let known = fleet
                .devices
                .get_mut(&device)
                .ok_or_else(|| Refusal::new(404, format!("`{device}` is not enrolled")))?;
            let target = entry(known, &line);
            match op {
                "start" => target.running = true,
                "stop" => target.running = false,
                "restart" => {
                    target.running = true;
                    target.restart_revision = target.revision + 1;
                }
                "config" => {
                    target.site = Some(field("site"));
                    target.site_revision = target.revision + 1;
                }
                "rollback" => {
                    let previous = target.previous.take().ok_or("no earlier version")?;
                    target.previous = target.bundle.replace(previous);
                }
                other => return Err(format!("unknown request `{other}`").into()),
            }
            target.revision += 1;
            format!("{device}/{line}: {op} asked")
        };
        save(&self.dir, &fleet)?;
        let mut record = json!({"event": "command", "who": who, "op": op, "device": field("device"), "line": field("line")});
        // Which field, never the value.
        if op == "set" {
            record["field"] = json!(printable(&field("field")));
        }
        self.audit.record(record);
        reply["text"] = json!(done);
        Ok(reply)
    }

    /// Renews the server's own certificate when it is due.
    fn renew_own(&self) {
        match mvf_remote::renew::server(&self.dir.join("pki")) {
            Ok(false) => {}
            Ok(true) => {
                self.audit
                    .record(json!({"event": "renewed", "who": "server"}));
                eprintln!("fleet: the server certificate was renewed");
            }
            Err(e) => eprintln!("fleet: {e}"),
        }
    }

    fn serve(&self, tls: Arc<rustls::ServerConfig>, mut tcp: TcpStream) -> std::io::Result<()> {
        tcp.set_write_timeout(Some(Duration::from_secs(30)))?;
        let mut connection = ServerConnection::new(tls).map_err(std::io::Error::other)?;
        remote::handshake(&mut connection, &mut tcp, remote::HANDSHAKE)?;
        tcp.set_read_timeout(Some(Duration::from_secs(300)))?;
        let mut stream = BufReader::new(StreamOwned::new(connection, tcp));
        loop {
            let mut line = String::new();
            if (&mut stream).take(8 << 20).read_line(&mut line)? == 0 {
                return Ok(());
            }
            let reply = match self.admit(&stream.get_ref().conn) {
                None => {
                    self.refused_certificate();
                    json!({"ok": false, "text": "this certificate is refused"})
                }
                Some((who, role, until)) => serde_json::from_str::<Value>(&line)
                    .map_err(|e| Refusal::from(e.to_string()))
                    .and_then(|r| match r["op"].as_str() {
                        // These are about the connection itself.
                        Some("renew") => Ok(self.renew(&who, &stream.get_ref().conn, &r)),
                        Some("whoami") => Ok(json!({"ok": true, "text": who})),
                        _ => self.answer(&who, role, until, &r),
                    })
                    .unwrap_or_else(|e| json!({"ok": false, "text": e.text})),
            };
            let out = stream.get_mut();
            out.write_all(format!("{reply}\n").as_bytes())?;
            out.flush()?;
        }
    }
}

fn serve(dir: &Path, listen: &str, api: Option<&str>) -> Result<(), String> {
    let pki = dir.join("pki");
    let tls = Arc::new(
        mvf_remote::renew::Reloading::new(&pki).map_err(|e| format!("{}: {e}", pki.display()))?,
    );
    let server = Arc::new(Server {
        dir: dir.to_path_buf(),
        fleet: Mutex::new(load(dir)?),
        audit: Audit::open(&dir.join("audit.jsonl")).map_err(|e| e.to_string())?,
        watched: Watched::default(),
    });
    let listener = TcpListener::bind(listen).map_err(|e| format!("{listen}: {e}"))?;
    eprintln!("fleet server on {listen}");
    let open = Arc::new(AtomicUsize::new(0));
    let sources = remote::Sources::default();
    if let Some(address) = api {
        let listener = TcpListener::bind(address).map_err(|e| format!("{address}: {e}"))?;
        eprintln!("fleet API on https://{address}/v1/openapi.json");
        let (server, tls) = (server.clone(), tls.clone());
        let (open, sources) = (open.clone(), sources.clone());
        std::thread::spawn(move || {
            accept(&listener, &open, &sources, |tcp| {
                let (server, tls) = (server.clone(), tls.get());
                Box::new(move || api::serve(&server, tls, tcp))
            });
        });
    }
    // Rollouts move on by the clock too.
    let ticking = server.clone();
    std::thread::spawn(move || {
        let mut rounds: u64 = 0;
        loop {
            // Once an hour, and at the start.
            if rounds.is_multiple_of(1800) {
                ticking.renew_own();
            }
            rounds += 1;
            std::thread::sleep(Duration::from_secs(2));
            if let Ok(mut fleet) = ticking.fleet.lock() {
                expire(&mut fleet, now_ms());
                advance(&mut fleet, now_ms());
                let _ = save(&ticking.dir, &fleet);
            }
        }
    });
    accept(&listener, &open, &sources, |tcp| {
        let (server, tls) = (server.clone(), tls.get());
        Box::new(move || server.serve(tls, tcp))
    });
    Ok(())
}

type Connection = Box<dyn FnOnce() -> std::io::Result<()> + Send>;

/// Serves each connection on its own thread, within the limits both listeners share.
fn accept(
    listener: &TcpListener,
    open: &Arc<AtomicUsize>,
    sources: &remote::Sources,
    serve: impl Fn(TcpStream) -> Connection,
) {
    for tcp in listener.incoming() {
        let Ok(tcp) = tcp else { continue };
        let Ok(from) = tcp.peer_addr() else { continue };
        let Some(source) = sources.take(from.ip()) else {
            continue;
        };
        let Some(slot) = Slot::take(open, MAX_CONNECTIONS) else {
            continue;
        };
        let connection = serve(tcp);
        std::thread::spawn(move || {
            let _slot = (slot, source);
            let _ = connection();
        });
    }
}

/// The server changes only while it is not running: enrolment edits its files directly.
fn admit(dir: &Path, name: &str, role: Role) -> Result<String, String> {
    let (from, to) = pki::validity(397);
    let issued =
        pki::issue(&dir.join("pki"), name, Some(role), from, to).map_err(|e| e.to_string())?;
    Ok(format!("{} {}", issued.cert.display(), issued.fingerprint))
}

pub fn address(server: &str) -> String {
    if server
        .rsplit_once(':')
        .is_some_and(|(_, p)| p.parse::<u16>().is_ok())
    {
        server.to_string()
    } else {
        format!("{server}:{PORT}")
    }
}

/// Asks the server and returns its text.
fn ask(at: &Where, request: &Value) -> Result<String, String> {
    let remote = Remote::connect(&address(&at.server), &at.pki, &at.identity)?;
    say(&remote, request)
}

fn say(remote: &Remote, request: &Value) -> Result<String, String> {
    let reply = remote.call(request)?;
    let text = reply["text"].as_str().unwrap_or_default().to_string();
    if reply["ok"] == true {
        Ok(text)
    } else {
        Err(text)
    }
}

fn run_command(command: FleetCommand) -> Result<String, String> {
    let line_op = |at: &Where, op: &str, device: String, line: String| {
        ask(at, &json!({"op": op, "device": device, "line": line}))
    };
    match command {
        FleetCommand::Init { dir, names } => {
            pki::init(&dir.join("pki"), &names).map_err(|e| e.to_string())?;
            Ok(format!("{}: ready for `mvf fleet enrol`", dir.display()))
        }
        FleetCommand::Enrol { dir, device, site } => {
            let mut fleet = load(&dir)?;
            let known = fleet.devices.entry(device.clone()).or_default();
            // Enrolling again renews the certificate and keeps the site.
            if !site.is_empty() {
                known.site = site;
            }
            save(&dir, &fleet)?;
            admit(&dir, &device, Role::Observer)
        }
        FleetCommand::User { dir, name, role } => {
            admit(&dir, &name, Role::parse(&role).ok_or("unknown role")?)
        }
        FleetCommand::Revoke { dir, name } => {
            let file = dir.join("pki/access.json");
            let n = AccessList::update(&file, |list| Ok(list.revoke(&name)))
                .map_err(|e| e.to_string())?;
            Ok(format!("{n} certificate(s) revoked"))
        }
        FleetCommand::Serve { dir, listen, api } => {
            serve(&dir, &listen, api.as_deref()).map(|()| String::new())
        }
        FleetCommand::Set {
            device,
            line,
            field,
            value,
            based_on,
            secret,
            at,
        } => {
            let value: Value = serde_json::from_str(&value).unwrap_or(Value::String(value));
            ask(
                &at,
                &json!({"op": "set", "device": device, "line": line, "field": field,
                        "value": value, "basedOn": based_on, "secret": secret}),
            )
        }
        FleetCommand::Status(at) => ask(&at, &json!({"op": "status"})),
        FleetCommand::Start { device, line, at } => line_op(&at, "start", device, line),
        FleetCommand::Stop { device, line, at } => line_op(&at, "stop", device, line),
        FleetCommand::Restart { device, line, at } => line_op(&at, "restart", device, line),
        FleetCommand::Rollback { device, line, at } => line_op(&at, "rollback", device, line),
        FleetCommand::Watch {
            device,
            line,
            cycles,
            at,
        } => {
            let remote = Remote::connect(&address(&at.server), &at.pki, &at.identity)?;
            live::follow(&remote, &device, &line, cycles).map(|()| String::new())
        }
        FleetCommand::Config {
            device,
            line,
            site,
            at,
        } => {
            let text =
                std::fs::read_to_string(&site).map_err(|e| format!("{}: {e}", site.display()))?;
            ask(
                &at,
                &json!({"op": "config", "device": device, "line": line, "site": text}),
            )
        }
        FleetCommand::Rollout {
            bundle,
            devices,
            at,
        } => {
            let bytes = std::fs::read(&bundle).map_err(|e| format!("{}: {e}", bundle.display()))?;
            let digest = Digest::of(&bytes).to_string();
            let signature = std::fs::read_to_string(super::bundle::signature_of(&bundle)).ok();
            let remote = Remote::connect(&address(&at.server), &at.pki, &at.identity)?;
            let all = bytes.len() as u64;
            let mut shown = super::progress::Upload::new(0, all);
            for (i, chunk) in bytes.chunks(CHUNK).enumerate() {
                say(
                    &remote,
                    &json!({"op": "upload", "bundle": digest, "offset": i * CHUNK, "data": base64(chunk), "signature": signature}),
                )?;
                shown.sent((i * CHUNK + chunk.len()) as u64);
            }
            say(
                &remote,
                &json!({"op": "rollout", "bundle": digest, "devices": devices}),
            )
        }
    }
}

pub fn run(command: FleetCommand) -> ExitCode {
    match run_command(command) {
        Ok(text) => {
            if !text.is_empty() {
                println!("{text}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => super::fail(1, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_pc_says_cannot_drive_the_terminal() {
        assert_eq!(printable("ok\u{1b}[2J\r\nrunning"), "ok[2Jrunning");
        assert!(crate::agent::upload_fits(0, 1024).is_ok());
        assert!(crate::agent::upload_fits(crate::bundle::MAX_BUNDLE, 1).is_err());
        assert!(crate::agent::upload_fits(u64::MAX, 1).is_err());
    }

    fn fleet_of(n: usize) -> Fleet {
        let mut fleet = Fleet::default();
        let names: Vec<String> = (1..=n).map(|i| format!("pc-{i}")).collect();
        for name in &names {
            fleet.devices.insert(name.clone(), Device::default());
        }
        fleet.rollout = Some(Rollout {
            line: "line".into(),
            bundle: "sha256:new".into(),
            waiting: names,
            done: Vec::new(),
            current: None,
            healthy_since_ms: None,
            stopped: None,
        });
        fleet
    }

    fn report(fleet: &mut Fleet, device: &str, state: &str, error: Option<&str>) {
        let d = fleet.devices.get_mut(device).expect("device");
        let revision = d.desired["line"].revision;
        d.reported.insert(
            "line".into(),
            Reported {
                state: state.into(),
                revision,
                error: error.map(str::to_string),
                ..Reported::default()
            },
        );
    }

    #[test]
    fn status_says_which_step_a_pc_is_in() {
        let mut fleet = fleet_of(1);
        advance(&mut fleet, 0);
        report(&mut fleet, "pc-1", "running", None);
        let device = fleet.devices.get_mut("pc-1").expect("device");
        device.seen_ms = 1;
        let reported = device.reported.get_mut("line").expect("line");
        reported.revision = 0;
        reported.step = Some("unpack".into());
        reported.percent = Some(45);
        assert!(status_text(&fleet, 2).contains("pending: unpack 45%"));
        assert!(!status_text(&fleet, 2 + OFFLINE).contains("unpack"));
    }

    #[test]
    fn bundles_are_for_pcs_and_operators_and_enrolling_again_keeps_the_site() {
        let dir = std::env::temp_dir().join(format!("mvf-fleet-unit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        pki::init(&dir.join("pki"), &["localhost".into()]).expect("pki");
        let enrol = |site: &str| {
            run_command(FleetCommand::Enrol {
                dir: dir.clone(),
                device: "pc-1".into(),
                site: site.into(),
            })
            .expect("enrol")
        };
        enrol("plant");
        enrol("");
        assert_eq!(load(&dir).expect("fleet").devices["pc-1"].site, "plant");

        let server = Server {
            dir: dir.clone(),
            fleet: Mutex::new(load(&dir).expect("fleet")),
            audit: Audit::open(&dir.join("audit.jsonl")).expect("audit"),
            watched: Watched::default(),
        };
        let digest = Digest::of(b"bundle").to_string();
        let upload = |offset: u64| {
            let request = json!({"op": "upload", "bundle": digest, "offset": offset, "data": base64(b"bundle")});
            server.handle("alice", Role::Operator, None, &request)
        };
        assert!(upload(1 << 40).is_err(), "no holes");
        assert!(upload(0).is_ok());
        let fetch = |who: &str, role| {
            server.handle(who, role, None, &json!({"op": "fetch", "bundle": digest}))
        };
        assert!(fetch("viewer", Role::Observer).is_err());
        assert!(fetch("pc-1", Role::Observer).is_ok());
        assert!(fetch("alice", Role::Operator).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_bad_version_stops_at_the_first_pc() {
        let mut fleet = fleet_of(5);
        advance(&mut fleet, 0);
        report(&mut fleet, "pc-1", "running", Some("rolled back"));
        advance(&mut fleet, 1);
        advance(&mut fleet, 1_000_000);
        let rollout = fleet.rollout.as_ref().expect("rollout");
        assert!(
            rollout
                .stopped
                .as_deref()
                .is_some_and(|s| s.contains("pc-1"))
        );
        assert_eq!(rollout.waiting.len(), 4);
        let touched = fleet
            .devices
            .values()
            .filter(|d| !d.desired.is_empty())
            .count();
        assert_eq!(touched, 1);
    }

    #[test]
    fn a_sent_site_config_is_forgotten_once_the_pc_has_answered() {
        let sent = Desired {
            revision: 3,
            site: Some("nodes: {}".into()),
            site_revision: 2,
            ..Desired::default()
        };
        let answer = |revision, version: Option<&str>| {
            let mut desired = sent.clone();
            desired.answered(&Reported {
                revision,
                version: version.map(str::to_string),
                ..Reported::default()
            });
            desired.site
        };
        assert!(answer(1, Some("1.0.0")).is_some(), "not there yet");
        assert!(answer(2, Some("1.0.0")).is_none(), "answered");
        assert!(answer(2, None).is_some(), "waits for the first install");
    }

    #[test]
    fn a_setting_is_taken_only_from_an_agent_that_knows_them_and_stops_nothing() {
        let dir = std::env::temp_dir().join(format!("mvf-fleet-set-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("dir");
        let server = Server {
            dir: dir.clone(),
            fleet: Mutex::default(),
            audit: Audit::open(&dir.join("audit.jsonl")).expect("audit"),
            watched: Watched::default(),
        };
        let mut fleet = Fleet::default();
        let mut device = Device::default();
        device.reported.insert(
            "line".into(),
            Reported {
                state: "running".into(),
                version: Some("1.0.0".into()),
                config_version: 2,
                ..Reported::default()
            },
        );
        fleet.devices.insert("pc-1".into(), device);
        let request = json!({"device": "pc-1", "line": "line", "field": "cam.gain",
                             "value": 3, "basedOn": 2});
        let set = |fleet: &mut Fleet, request: &Value| {
            server
                .set(fleet, "alice", request, 1000)
                .map_err(|e| e.status)
        };
        assert_eq!(set(&mut fleet, &request), Err(422), "an earlier agent");
        fleet.devices.get_mut("pc-1").expect("pc").features = vec!["set".into()];
        let mut stale = request.clone();
        stale["basedOn"] = json!(1);
        assert_eq!(set(&mut fleet, &stale), Err(409));
        assert_eq!(set(&mut fleet, &request), Ok(1000));
        assert_eq!(set(&mut fleet, &request), Err(409), "one at a time");

        let line = &fleet.devices["pc-1"].desired["line"];
        assert_eq!((line.revision, line.running), (0, true));
        assert!(status_text(&fleet, 1000).contains("setting pending"));
        expire(&mut fleet, 1000 + SETTING_TTL * 1000);
        let line = &fleet.devices["pc-1"].desired["line"];
        assert!(line.setting.is_none() && line.expired.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_healthy_version_reaches_every_pc_one_after_another() {
        let mut fleet = fleet_of(5);
        let mut now = 0;
        advance(&mut fleet, now);
        for i in 1..=5 {
            let name = format!("pc-{i}");
            assert_eq!(
                fleet.rollout.as_ref().and_then(|r| r.current.clone()),
                Some(name.clone())
            );
            report(&mut fleet, &name, "running", None);
            advance(&mut fleet, now);
            now += SETTLE;
            advance(&mut fleet, now);
        }
        let rollout = fleet.rollout.as_ref().expect("rollout");
        assert_eq!(rollout.done.len(), 5);
        assert!(rollout.stopped.is_none() && rollout.current.is_none());
    }
}
