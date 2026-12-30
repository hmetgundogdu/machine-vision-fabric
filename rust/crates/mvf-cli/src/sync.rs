//! The agent's outbound side: report to the fleet server, apply what differs. A server that is
//! away changes nothing; the lines carry on and the PC catches up when it returns.

use std::collections::{BTreeMap, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use mvf_management::preview::unbase64;
use mvf_storage::Digest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::bundle;
use super::fleet::{Desired, Reported, Setting, SettingResult, address};
use super::line::{self, Line, LineLimits};
use super::live;
use super::progress;
use super::remote::Remote;
use super::settings::Settings;

/// What this PC has applied for a line.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
struct Applied {
    revision: u64,
    bundle: Option<String>,
    error: Option<String>,
    /// The last single setting answered.
    #[serde(default)]
    setting: Option<SettingResult>,
}

fn applied_file() -> PathBuf {
    line::root().join("fleet-applied.json")
}

/// What every line is; `busy` is the one being applied, which a first install does not list yet.
fn reports(applied: &BTreeMap<String, Applied>, busy: Option<&str>) -> BTreeMap<String, Reported> {
    line::names()
        .into_iter()
        .chain(applied.keys().cloned())
        .chain(busy.map(str::to_string))
        .map(|name| {
            let mut report = Line::installed(&name).map_or_else(
                |_| Reported {
                    state: "absent".into(),
                    ..Reported::default()
                },
                |l| {
                    let s = l.status();
                    Reported {
                        state: s.state,
                        version: s.version,
                        config_version: s.config_version,
                        ..Reported::default()
                    }
                },
            );
            if let Some(a) = applied.get(&name) {
                report.revision = a.revision;
                report.error.clone_from(&a.error);
                report.setting.clone_from(&a.setting);
            }
            if let Ok(line) = Line::open(&name) {
                let view = line.progress();
                if view["running"] == true {
                    report.step = view["step"].as_str().map(str::to_string);
                    report.percent = progress::percent(&view);
                }
            }
            (name, report)
        })
        .collect()
}

/// Downloads a bundle and its signature, continuing a partial one. With `delta`, `digest` is of the
/// reduced bundle the server made under that name.
fn fetch(
    remote: &Remote,
    digest: &str,
    delta: Option<&str>,
    arrived: &mut dyn FnMut(u64, u64),
) -> Result<PathBuf, String> {
    let parsed = Digest::parse(digest)?;
    let dir = line::root().join(".incoming");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join(parsed.hex());
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| e.to_string())?;
    loop {
        let offset = file.metadata().map_err(|e| e.to_string())?.len();
        let reply = remote
            .call(&json!({"op": "fetch", "bundle": digest, "delta": delta, "offset": offset}))?;
        if reply["ok"] != true {
            return Err(reply["text"].as_str().unwrap_or("refused").into());
        }
        if let Some(signature) = reply["signature"].as_str() {
            std::fs::write(super::bundle::signature_of(&path), signature)
                .map_err(|e| e.to_string())?;
        }
        let chunk = unbase64(reply["data"].as_str().unwrap_or_default()).ok_or("bad data")?;
        if chunk.is_empty() {
            break;
        }
        file.write_all(&chunk).map_err(|e| e.to_string())?;
        // A server from before this does not say how large the bundle is.
        if let Some(all) = reply["size"].as_u64() {
            arrived(offset + chunk.len() as u64, all);
        }
    }
    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
    if Digest::of(&bytes) != parsed {
        let _ = std::fs::remove_file(&path);
        return Err("the download is damaged; it starts over".into());
    }
    Ok(path)
}

/// The reduced bundle the server can make from what this line has: its name and digest. `None` to
/// download it all, as from an earlier server.
fn ask_delta(remote: &Remote, line: &Line, digest: &str) -> Option<(String, String)> {
    let have = line.have_text();
    if have.is_empty() {
        return None;
    }
    let have: Vec<&str> = have.lines().collect();
    let reply = remote
        .call(&json!({"op": "delta", "bundle": digest, "have": have}))
        .ok()?;
    if let Some(signature) = reply["signature"].as_str() {
        let file = line::root().join(".incoming");
        let name = Digest::parse(reply["digest"].as_str()?).ok()?;
        std::fs::create_dir_all(&file).ok()?;
        std::fs::write(
            super::bundle::signature_of(&file.join(name.hex())),
            signature,
        )
        .ok()?;
    }
    Some((
        reply["delta"].as_str()?.into(),
        reply["digest"].as_str()?.into(),
    ))
}

/// Downloads `digest`, without what the line has where `partial` allows, and installs it. Says also
/// whether files were left out.
fn install(
    remote: &Remote,
    line: &mut Line,
    digest: &str,
    desired: &Desired,
    partial: bool,
) -> (bool, Result<String, String>) {
    line.downloading();
    let trusted = match super::agent::network_trust() {
        Ok(trusted) => trusted,
        Err(e) => {
            line.download_failed(&e);
            return (false, Err(e));
        }
    };
    let delta = partial.then(|| ask_delta(remote, line, digest)).flatten();
    let (wanted, name) = match &delta {
        Some((name, its_digest)) => (its_digest.as_str(), Some(name.as_str())),
        None => (digest, None),
    };
    let fetched = fetch(remote, wanted, name, &mut |got, all| {
        line.downloaded(got, all)
    })
    .inspect_err(|e| line.download_failed(e));
    let result = fetched.and_then(|file| {
        let result = line.apply(
            &file,
            desired.site.as_deref(),
            &trusted,
            desired.running,
            LineLimits::default(),
            None,
        );
        let _ = std::fs::remove_file(super::bundle::signature_of(&file));
        let _ = std::fs::remove_file(&file);
        result
    });
    (delta.is_some(), result)
}

/// Makes one line what the server asks for.
fn apply(remote: &Remote, name: &str, desired: &Desired, applied: &Applied) -> Result<(), String> {
    let mut line = Line::open(name)?;
    let _lock = line.lock()?;
    line.reload()?;
    if let Some(digest) = &desired.bundle
        && applied.bundle.as_ref() != Some(digest)
    {
        // A version still kept here, as after a rollback, needs no download.
        match line.reinstate(digest, desired.site.as_deref(), desired.running) {
            Some(result) => drop(result?),
            None => {
                let (reduced, mut result) = install(remote, &mut line, digest, desired, true);
                if reduced && result.as_ref().is_err_and(|e| e.contains(bundle::GONE)) {
                    result = install(remote, &mut line, digest, desired, false).1;
                }
                result?;
                line.came_from(digest)?;
            }
        }
    } else if let Some(site) = &desired.site
        && line.state.current.as_ref().and_then(|c| c.site.as_ref()) != Some(site)
    {
        line.replace_site(site, "fleet")?;
    }
    if line.state.current.is_some() {
        if desired.running {
            line.clear_failure()?;
            if desired.restart_revision > applied.revision {
                line.stop()?;
            }
            line.start()?;
        } else {
            line.stop()?;
        }
    }
    Ok(())
}

/// Changes one setting, if the line is still at the version it was made against. `None`: the line
/// is busy, try again later.
fn set(name: &str, setting: &Setting) -> Option<SettingResult> {
    let result = |error: Option<String>, config_version| SettingResult {
        id: setting.id,
        ok: error.is_none(),
        error,
        config_version,
    };
    let mut line = match Line::installed(name) {
        Ok(line) => line,
        Err(e) => return Some(result(Some(e), 0)),
    };
    let _lock = line.lock().ok()?;
    if let Err(e) = line.reload() {
        return Some(result(Some(e), 0));
    }
    let who = format!("fleet:{}", setting.who);
    let field = format!("{}.{}", setting.node, setting.field);
    let version = line.state.history.len();
    // Already done, but the agent ended before it could note that.
    let done = version == setting.based_on + 1
        && line
            .state
            .history
            .last()
            .is_some_and(|c| c.who == who && c.field == field && c.new == setting.value);
    if done {
        return Some(result(None, version));
    }
    if version != setting.based_on {
        let why = format!(
            "conflict: the config is at version {version}, not {}",
            setting.based_on
        );
        return Some(result(Some(why), version));
    }
    let error = line
        .set_config(
            &setting.node,
            &setting.field,
            setting.value.clone(),
            setting.secret,
            &who,
        )
        .err()
        .map(|e| e.chars().take(500).collect());
    Some(result(error, line.state.history.len()))
}

/// An apply that runs beside the reports, so that a long one does not make this PC look offline.
/// It gives nothing back when it did not get as far as trying.
type Applying = std::thread::JoinHandle<Option<(String, Applied)>>;

fn start_apply(
    settings: &Settings,
    server: &str,
    pki: &Path,
    name: String,
    desired: Desired,
    before: Applied,
) -> Applying {
    let (server, pki) = (address(server), pki.to_path_buf());
    let device = settings.device.clone();
    std::thread::spawn(move || {
        let remote = match Remote::connect(&server, &pki, &device) {
            Ok(remote) => remote,
            Err(e) => {
                eprintln!("fleet: {e}");
                return None;
            }
        };
        let error = apply(&remote, &name, &desired, &before).err();
        let applied = Applied {
            revision: desired.revision,
            bundle: desired.bundle.filter(|_| error.is_none()).or(before.bundle),
            error,
            setting: before.setting,
        };
        Some((name, applied))
    })
}

/// Replaces this PC's certificate for the fleet server, over the connection the present one
/// opened. The present one stays unless the new one has connected.
fn renew_certificate(
    remote: &Remote,
    server: &str,
    pki: &Path,
    device: &str,
) -> Result<(), String> {
    let (key, csr) = mvf_remote::renew::request().map_err(|e| e.to_string())?;
    let reply = remote.call(&json!({"op": "renew", "csr": csr}))?;
    let certificate = reply["certificate"]
        .as_str()
        .ok_or_else(|| reply["text"].as_str().unwrap_or("refused").to_string())?;
    let connects = |name: &str| {
        let reply = Remote::connect(&address(server), pki, name)
            .and_then(|r| r.call(&json!({"op": "whoami"})))
            .map_err(std::io::Error::other)?;
        match reply["text"].as_str() {
            Some(who) if who == device => Ok(()),
            _ => Err(std::io::Error::other("the server does not know it")),
        }
    };
    mvf_remote::renew::install(&pki.join("clients"), device, &key, certificate, connects)
        .map_err(|e| e.to_string())
}

/// Reports and applies for as long as the agent runs.
pub fn run(settings: &Settings, server: &str) {
    let Some(pki) = settings.server_pki.clone().or_else(|| settings.pki.clone()) else {
        eprintln!("fleet: `server` needs `pki` in agent.json");
        return;
    };
    let mut applied: BTreeMap<String, Applied> = std::fs::read(applied_file())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    mvf_remote::renew::recover(&pki.join("clients"), &settings.device);
    let mut renewal_tried: Option<Instant> = None;
    // One sender per watched line; it ends by itself when nobody asks any more.
    let mut watched: HashMap<String, std::thread::JoinHandle<()>> = HashMap::new();
    // One at a time: the next starts in the round after this one ends.
    let mut applying: Option<Applying> = None;
    let mut busy: Option<String> = None;
    loop {
        let round = (|| -> Result<(), String> {
            if applying.as_ref().is_some_and(|a| a.is_finished()) {
                match applying.take().map(Applying::join) {
                    Some(Ok(Some((name, done)))) => {
                        applied.insert(name, done);
                        let text = serde_json::to_vec(&applied).map_err(|e| e.to_string())?;
                        std::fs::write(applied_file(), text).map_err(|e| e.to_string())?;
                    }
                    Some(Err(_)) => eprintln!("fleet: an update ended unexpectedly"),
                    _ => {}
                }
                busy = None;
            }
            let remote = Remote::connect(&address(server), &pki, &settings.device)?;
            let reply: Value = remote.call(&json!({
                "op": "report",
                "os": format!("{}-{}", super::bundle::platform().0, super::bundle::platform().1),
                "lines": reports(&applied, busy.as_deref()),
                "features": ["set"],
            }))?;
            if reply["ok"] != true {
                return Err(reply["text"].as_str().unwrap_or("refused").into());
            }
            let certificate = pki.join("clients").join(format!("{}.pem", settings.device));
            if reply["features"]
                .as_array()
                .is_some_and(|f| f.iter().any(|f| f == "renew"))
                && renewal_tried.is_none_or(|t| t.elapsed() >= Duration::from_secs(60 * 60))
                && mvf_remote::pki::expires(&certificate).is_ok_and(mvf_remote::renew::due)
            {
                renewal_tried = Some(Instant::now());
                // Not part of the round: what the server asks for goes on either way.
                match renew_certificate(&remote, server, &pki, &settings.device) {
                    Ok(()) => eprintln!("fleet: this PC's certificate was renewed"),
                    Err(e) => eprintln!("fleet: the certificate was not renewed: {e}"),
                }
            }
            watched.retain(|_, sender| !sender.is_finished());
            for name in reply["watch"].as_array().into_iter().flatten() {
                let Some(name) = name.as_str() else { continue };
                watched.entry(name.to_string()).or_insert_with(|| {
                    let (server, pki) = (address(server), pki.clone());
                    let (device, name) = (settings.device.clone(), name.to_string());
                    std::thread::spawn(move || {
                        if let Err(e) = live::publish(&server, &pki, &device, &name) {
                            eprintln!("fleet: watching {name}: {e}");
                        }
                    })
                });
            }
            let desired: BTreeMap<String, Desired> =
                serde_json::from_value(reply["desired"].clone()).map_err(|e| e.to_string())?;
            for (name, desired) in desired {
                if applying.is_some() {
                    break;
                }
                let before = applied.get(&name).cloned().unwrap_or_default();
                // Each revision once: a version that failed is not tried again.
                if desired.revision <= before.revision {
                    // Each setting once too.
                    let answered = before.setting.as_ref().map(|r| r.id);
                    if let Some(setting) = desired.setting.filter(|s| answered != Some(s.id)) {
                        busy = Some(name.clone());
                        applying = Some(std::thread::spawn(move || {
                            let setting = set(&name, &setting)?;
                            let applied = Applied {
                                setting: Some(setting),
                                ..before
                            };
                            Some((name, applied))
                        }));
                    }
                    continue;
                }
                busy = Some(name.clone());
                applying = Some(start_apply(settings, server, &pki, name, desired, before));
            }
            Ok(())
        })();
        if let Err(e) = round {
            eprintln!("fleet: {e}");
        }
        std::thread::sleep(Duration::from_secs(5));
    }
}
