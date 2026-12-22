//! Store and forward: selected results of a line go to a bounded spool on disk, then to
//! S3-compatible storage. The line never waits: it publishes into a bounded stream that drops when
//! this side is slow.
//!
//! The object key is made of the record's identity, so sending a record again overwrites the same
//! objects and leaves no duplicate.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use mvf_management::Client;
use mvf_management::egress::wire::{Decoded, Received, decode};
use serde_json::{Map, Value, json};

use super::line::{self, Line};
use super::settings::{Collect, Rule, Settings};

/// Records dropped because the spool was full, since the agent started.
pub static DROPPED: AtomicU64 = AtomicU64::new(0);

pub fn spool() -> PathBuf {
    line::root().join(".spool")
}

struct Cycle {
    outputs: Vec<(String, String, Received)>,
    accepted_seen: u64,
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn entries() -> Vec<PathBuf> {
    let mut all: Vec<PathBuf> = std::fs::read_dir(spool())
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir() && p.extension().is_none_or(|x| x != "part"))
        .collect();
    // Names start with the time.
    all.sort();
    all
}

fn size(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

/// Drops the oldest records until `wanted` more bytes fit.
fn make_room(limit: u64, wanted: u64) {
    let all = entries();
    let mut used: u64 = all.iter().map(|d| size(d)).sum();
    for dir in all {
        if used + wanted <= limit {
            break;
        }
        used -= size(&dir).min(used);
        if std::fs::remove_dir_all(&dir).is_ok() {
            DROPPED.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn is_reject(rule: &Rule, outputs: &[(String, String, Received)]) -> bool {
    outputs.iter().any(|(_, _, payload)| {
        payload.media == 3
            && serde_json::from_slice::<Value>(&payload.bytes)
                .is_ok_and(|v| v[&rule.reject_when_false] == false)
    })
}

/// Writes one record; it appears in the spool complete or not at all.
fn keep(
    limit: u64,
    identity: &Map<String, Value>,
    cycle: u64,
    reject: bool,
    outputs: &[(String, String, Received)],
) -> std::io::Result<()> {
    let wanted: u64 = outputs.iter().map(|o| o.2.bytes.len() as u64).sum::<u64>() + 1024;
    if wanted > limit {
        DROPPED.fetch_add(1, Ordering::Relaxed);
        return Ok(());
    }
    make_room(limit, wanted);
    let time = now_ms();
    let name = format!(
        "{time:013}-{}-{cycle}",
        identity["line"].as_str().unwrap_or("line")
    );
    let partial = spool().join(format!("{name}.part"));
    std::fs::create_dir_all(&partial)?;
    let mut files = Vec::new();
    for (node, port, payload) in outputs {
        let kind = if payload.media == 3 { "json" } else { "bin" };
        let file = format!("{node}.{port}.{kind}");
        std::fs::write(partial.join(&file), &payload.bytes)?;
        files.push(json!({ "file": file, "element": payload.element, "shape": payload.shape }));
    }
    let mut meta = identity.clone();
    meta.insert("cycle".into(), json!(cycle));
    meta.insert("timeMs".into(), json!(time));
    meta.insert("reject".into(), json!(reject));
    meta.insert("files".into(), json!(files));
    std::fs::write(partial.join("record.json"), Value::Object(meta).to_string())?;
    std::fs::rename(&partial, spool().join(name))
}

/// Follows the stream of a running line until it ends.
pub fn follow(name: &str, settings: &Settings, collect: &Collect) -> Result<(), String> {
    let rule = collect.lines.get(name).ok_or("no rule")?;
    let line = Line::installed(name)?;
    let (endpoint, identity) = line
        .collection_identity(&settings.site, &settings.device)
        .ok_or("not running")?;
    let stream = Client::connect(&endpoint, "mvf-collect")
        .and_then(Client::egress)
        .map_err(|e| e.to_string())?;
    let limit = collect.spool_mib.saturating_mul(1024 * 1024);
    let mut cycle = Cycle {
        outputs: Vec::new(),
        accepted_seen: 0,
    };
    for record in stream {
        let record = record.map_err(|e| e.to_string())?;
        match decode(record.body()) {
            Ok(Decoded::Node {
                node,
                port,
                payload: Some(payload),
                ..
            }) if rule.nodes.contains(&node) => cycle.outputs.push((node, port, payload)),
            Ok(Decoded::Cycle { total, .. }) => {
                let outputs = std::mem::take(&mut cycle.outputs);
                if outputs.is_empty() {
                    continue;
                }
                let reject = is_reject(rule, &outputs);
                if !reject {
                    cycle.accepted_seen += 1;
                }
                let sampled = !reject
                    && rule.sample_every > 0
                    && cycle.accepted_seen.is_multiple_of(rule.sample_every);
                if (reject || sampled)
                    && let Err(e) = keep(limit, &identity, u64::from(total), reject, &outputs)
                {
                    eprintln!("{name}: collecting: {e}");
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Uploads one file with `curl`, which signs the request (AWS signature version 4). The
/// credentials go through stdin, not the command line.
fn put(collect: &Collect, key: &str, file: &Path) -> Result<(), String> {
    let s3 = &collect.s3;
    let url = format!("{}/{}/{key}", s3.endpoint.trim_end_matches('/'), s3.bucket);
    let quote = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let mut child = Command::new("curl")
        .args(["-fsS", "--max-time", "120", "--limit-rate", "4M", "-K", "-"])
        .args(["--aws-sigv4", &format!("aws:amz:{}:s3", s3.region)])
        .arg("-T")
        .arg(file)
        .arg(&url)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("curl: {e}"))?;
    if let Some(mut input) = child.stdin.take() {
        let _ = writeln!(
            input,
            "user = \"{}:{}\"",
            quote(&s3.access_key),
            quote(&s3.secret_key)
        );
    }
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
    }
}

/// Sends the backlog, oldest first; stops at the first failure and keeps the rest.
pub fn upload(collect: &Collect) -> Result<usize, String> {
    let mut sent = 0;
    for dir in entries() {
        let Ok(meta) = std::fs::read(dir.join("record.json")) else {
            continue;
        };
        let meta: Value = serde_json::from_slice(&meta).map_err(|e| e.to_string())?;
        let part = |k: &str| meta[k].as_str().unwrap_or("unknown").replace('/', "-");
        let prefix = format!(
            "{}/{}/{}/{}",
            part("site"),
            part("device"),
            part("line"),
            dir.file_name().unwrap_or_default().to_string_lossy()
        );
        // The record last: its presence says the rest is there.
        let mut names: Vec<String> = meta["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|f| f["file"].as_str().map(str::to_string))
            .collect();
        names.push("record.json".into());
        for name in names {
            put(collect, &format!("{prefix}/{name}"), &dir.join(&name))?;
        }
        std::fs::remove_dir_all(&dir).map_err(|e| e.to_string())?;
        sent += 1;
    }
    Ok(sent)
}

/// Uploads for as long as the agent runs, waiting longer while the storage does not answer.
pub fn upload_loop(collect: Collect) {
    let mut pause = 1;
    loop {
        match upload(&collect) {
            Ok(_) => pause = 1,
            Err(e) => {
                pause = (pause * 2).min(60);
                eprintln!("upload: {e}; trying again in {pause} s");
            }
        }
        std::thread::sleep(Duration::from_secs(pause));
    }
}
