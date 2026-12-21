//! What this host can run and what it is running: container inventory with cgroup usage, clean-up
//! after an engine that died, disk pruning, and an honest diagnosis when containers are unavailable.

use std::path::{Path, PathBuf};
use std::process::Command;

use mvf_oci::ContentStore;
use serde::Serialize;
use serde_json::Value;

use crate::{OciBackend, OciRuntime, delete_container};

/// cgroup v2 parent of every MVF container.
pub const CGROUP_PARENT: &str = "/mvf";

/// One container the runtime knows about.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ContainerInfo {
    /// Runtime id (`mvf-<node>-g<generation>-<engine pid>-<n>`).
    pub id: String,
    /// `running`, `stopped`, …
    pub status: String,
    /// Init pid on the host.
    pub pid: u32,
    /// Pid of the engine that owns it.
    pub engine_pid: Option<u32>,
    /// Pipeline node.
    pub node: String,
    /// Node generation.
    pub generation: String,
    /// Module `id@version`.
    pub module: String,
    /// Image name.
    pub image: String,
    /// Manifest digest.
    pub digest: String,
    /// Current memory (bytes).
    pub memory_bytes: Option<u64>,
    /// Peak memory (bytes).
    pub memory_peak_bytes: Option<u64>,
    /// CPU time used (µs).
    pub cpu_usec: Option<u64>,
    /// Processes and threads.
    pub pids: Option<u64>,
}

fn engine_pid(id: &str) -> Option<u32> {
    id.rsplit('-').nth(1)?.parse().ok()
}

fn read_u64(path: PathBuf) -> Option<u64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Every container under this backend's state directory.
pub fn containers(backend: &OciBackend) -> Vec<ContainerInfo> {
    let out = Command::new(&backend.runtime().path)
        .arg("--root")
        .arg(backend.state_dir().join("runtime"))
        .args(["list", "--format", "json"])
        .output();
    let Ok(out) = out else { return Vec::new() };
    let list: Vec<Value> = serde_json::from_slice(&out.stdout).unwrap_or_default();
    list.iter()
        .filter_map(|c| {
            let id = c["id"].as_str()?.to_string();
            let config: Value = std::fs::read_to_string(
                backend
                    .state_dir()
                    .join("bundles")
                    .join(&id)
                    .join("config.json"),
            )
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
            let label = |k: &str| {
                config["annotations"][k]
                    .as_str()
                    .unwrap_or_default()
                    .to_string()
            };
            let cgroup = Path::new("/sys/fs/cgroup")
                .join(CGROUP_PARENT.trim_start_matches('/'))
                .join(&id);
            Some(ContainerInfo {
                status: c["status"].as_str().unwrap_or("unknown").to_string(),
                pid: c["pid"].as_u64().unwrap_or(0) as u32,
                engine_pid: engine_pid(&id),
                node: label("dev.mvf.node"),
                generation: label("dev.mvf.generation"),
                module: match label("dev.mvf.module") {
                    m if m.is_empty() => m,
                    m => format!("{m}@{}", label("dev.mvf.version")),
                },
                image: label("dev.mvf.image"),
                digest: label("dev.mvf.digest"),
                memory_bytes: read_u64(cgroup.join("memory.current")),
                memory_peak_bytes: read_u64(cgroup.join("memory.peak")),
                cpu_usec: std::fs::read_to_string(cgroup.join("cpu.stat"))
                    .ok()
                    .and_then(|t| {
                        t.lines()
                            .find_map(|l| l.strip_prefix("usage_usec "))
                            .and_then(|v| v.trim().parse().ok())
                    }),
                pids: read_u64(cgroup.join("pids.current")),
                id,
            })
        })
        .collect()
}

/// Deletes containers and bundles whose engine is gone (it was killed before it could clean up).
/// Containers of a live engine are never touched.
pub fn sweep_orphans(backend: &OciBackend) -> Vec<String> {
    let alive = |pid: u32| Path::new(&format!("/proc/{pid}")).exists();
    let mut ids: Vec<String> = crate::list_containers(backend);
    if let Ok(entries) = std::fs::read_dir(backend.state_dir().join("bundles")) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if !ids.contains(&name) {
                ids.push(name);
            }
        }
    }
    ids.retain(|id| id.starts_with("mvf-") && engine_pid(id).is_some_and(|p| !alive(p)));
    for id in &ids {
        delete_container(backend, id);
        let _ = std::fs::remove_dir_all(backend.state_dir().join("bundles").join(id));
    }
    ids
}

/// What [`prune`] removed.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PruneReport {
    /// Composed root filesystems removed.
    pub rootfs: usize,
    /// Cached layers removed.
    pub layers: usize,
}

/// Removes composed root filesystems and unpacked layers no stored image uses. Refuses while any
/// container exists, because a running container's root filesystem is one of these directories.
pub fn prune(state_dir: &Path, store: &ContentStore) -> Result<PruneReport, String> {
    let bundles = std::fs::read_dir(state_dir.join("bundles"))
        .map(|e| e.flatten().count())
        .unwrap_or(0);
    if bundles > 0 {
        return Err(format!(
            "{bundles} container bundle(s) are in use; stop them first (`mvf container ls`)"
        ));
    }
    let records = store.records().map_err(|e| e.to_string())?;
    let mut images = Vec::new();
    let mut layers = Vec::new();
    for r in &records {
        images.push(r.manifest.digest.hex().to_string());
        let config = mvf_oci::read_config(store, r).map_err(|e| e.to_string())?;
        layers.extend(config.rootfs.diff_ids.iter().map(|d| d.hex().to_string()));
    }
    let sweep = |dir: PathBuf, keep: &[String]| -> usize {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        entries
            .flatten()
            .filter(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                !keep.iter().any(|k| name.starts_with(k.as_str()))
                    && std::fs::remove_dir_all(e.path()).is_ok()
            })
            .count()
    };
    let mut report = PruneReport {
        rootfs: sweep(state_dir.join("rootfs"), &images),
        layers: 0,
    };
    if let Ok(entries) = std::fs::read_dir(state_dir) {
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with("layers") {
                report.layers += sweep(e.path(), &layers);
            }
        }
    }
    Ok(report)
}

/// Whether this host runs application containers, and if not, exactly why.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Diagnosis {
    /// Containers can run here.
    pub available: bool,
    /// `linux-oci`, or the backend this OS would need.
    pub backend: String,
    /// The runtime in use.
    pub runtime: Option<String>,
    /// Findings, blocking ones first.
    pub findings: Vec<String>,
}

/// Diagnoses this host. Never changes it.
pub fn diagnose() -> Diagnosis {
    if cfg!(target_os = "linux") {
        let mut findings = Vec::new();
        let runtime = OciRuntime::detect();
        match &runtime {
            None => {
                findings.push("neither `runc` nor `crun` is on PATH (or MVF_OCI_RUNTIME)".into())
            }
            Some(r) => {
                if !r.root {
                    findings.push("not root: memory/cpu/pids limits, restricted networking and uid remapping are unavailable".into());
                }
                if !r.seccomp {
                    findings.push(
                        "the runtime has no seccomp support: isolation is below `sandbox`".into(),
                    );
                }
                for c in ["memory", "cpu", "pids"] {
                    if !r.controllers.iter().any(|x| x == c) {
                        findings.push(format!("cgroup v2 controller `{c}` is not available"));
                    }
                }
            }
        }
        return Diagnosis {
            available: runtime.is_some(),
            backend: "linux-oci".into(),
            runtime: runtime.map(|r| r.version),
            findings,
        };
    }
    if cfg!(windows) {
        return windows();
    }
    Diagnosis {
        available: false,
        backend: "none".into(),
        runtime: None,
        findings: vec![format!(
            "{} has no container backend; run MVF on Linux",
            std::env::consts::OS
        )],
    }
}

/// Probes what a native Windows (HCS) backend would need. MVF does not implement that backend, so
/// Windows is never reported as available; the findings say what else the host lacks.
fn windows() -> Diagnosis {
    let run = |program: &str, args: &[&str]| -> Option<(bool, String)> {
        let out = Command::new(program).args(args).output().ok()?;
        let mut text = String::from_utf8_lossy(&out.stdout).to_string();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        Some((out.status.success(), text.trim().to_string()))
    };
    let mut findings = vec![
        "BLOCKED: MVF has no native Windows container (HCS) backend (issue #38); native process workers are not a substitute and are not used".to_string(),
    ];
    let feature = run(
        "powershell.exe",
        &[
            "-NoProfile",
            "-Command",
            "(Get-CimInstance Win32_OptionalFeature -Filter \"Name='Containers'\").InstallState",
        ],
    );
    findings.push(match feature.as_ref().map(|(_, t)| t.as_str()) {
        Some("1") => "Windows feature `Containers`: enabled".into(),
        Some("2") => {
            "Windows feature `Containers`: disabled (an administrator must enable it)".into()
        }
        _ => "Windows feature `Containers`: state unknown or not offered by this edition".into(),
    });
    findings.push(match run("hcsdiag.exe", &["list"]) {
        Some((true, _)) => "Host Compute Service: accessible".into(),
        Some((false, _)) => "Host Compute Service: access denied (needs an administrator or a member of Hyper-V Administrators)".into(),
        None => "Host Compute Service tools are not installed".into(),
    });
    findings.push(
        "Linux containers run by using the Linux `mvf` inside a WSL2 distribution on this machine"
            .into(),
    );
    Diagnosis {
        available: false,
        backend: "windows-hcs".into(),
        runtime: None,
        findings,
    }
}
