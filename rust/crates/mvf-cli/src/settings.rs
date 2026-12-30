//! The agent's own settings, `<lines>/agent.json`: who this PC is, where it listens and what it
//! collects. Written by `mvf agent install`, or by hand.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::line;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase", default)]
pub struct Settings {
    /// Names carried by every collected record and reported to a fleet server.
    pub site: String,
    pub device: String,
    /// Address of the remote endpoint (mutual TLS). Absent: nothing listens on the network.
    pub listen: Option<String>,
    /// Certificates and access list (`mvf agent pki init`).
    pub pki: Option<PathBuf>,
    /// Address of the Prometheus endpoint (plain HTTP; keep it on a trusted network).
    pub metrics: Option<String>,
    /// A fleet server to report to (`https://host:port`); the site opens no inbound port.
    pub server: Option<String>,
    /// Certificates for that server, when they are not the ones in `pki`.
    pub server_pki: Option<PathBuf>,
    /// Install unsigned bundles that arrive over the network (the remote endpoint, a fleet server)
    /// when this PC trusts no signer. Whoever can send one can then run any code here.
    pub allow_unsigned_from_network: bool,
    /// Take a new `mvf` over the agent's own channel when a signer this PC trusts has signed it.
    pub self_update: bool,
    pub collect: Option<Collect>,
}

/// What to keep from the lines and where to send it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Collect {
    pub s3: S3,
    /// Most disk the backlog may use; the oldest records are dropped beyond it.
    #[serde(default = "default_spool")]
    pub spool_mib: u64,
    /// Line name -> what of it is kept.
    pub lines: BTreeMap<String, Rule>,
}

fn default_spool() -> u64 {
    1024
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct S3 {
    /// `https://host[:port]`.
    pub endpoint: String,
    pub bucket: String,
    #[serde(default = "default_region")]
    pub region: String,
    pub access_key: String,
    pub secret_key: String,
}

fn default_region() -> String {
    "us-east-1".into()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Rule {
    /// Nodes whose outputs are kept.
    pub nodes: Vec<String>,
    /// A cycle is a reject when a kept JSON output has this field `false` (default `ok`).
    #[serde(default = "default_field")]
    pub reject_when_false: String,
    /// Keep every Nth accepted cycle too (0: rejects only).
    #[serde(default)]
    pub sample_every: u64,
}

fn default_field() -> String {
    "ok".into()
}

pub fn path() -> PathBuf {
    line::root().join("agent.json")
}

/// Whether this PC opted in to agent updates. Read by itself: the installed program watches over
/// newer agents, and a setting only they know must not stop it from doing so.
pub fn takes_updates() -> bool {
    std::fs::read(path())
        .ok()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
        .is_some_and(|v| v["selfUpdate"] == true)
}

pub fn load() -> Result<Settings, String> {
    let file = path();
    let mut settings: Settings = match std::fs::read(&file) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", file.display()))?
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Settings::default(),
        Err(e) => return Err(format!("{}: {e}", file.display())),
    };
    if settings.device.is_empty() {
        settings.device = std::env::var(if cfg!(windows) {
            "COMPUTERNAME"
        } else {
            "HOSTNAME"
        })
        .unwrap_or_else(|_| "this-pc".into());
    }
    Ok(settings)
}
