//! Container Device Interface (CDI) specs: how a host describes "this GPU" to containers.
//!
//! A CDI file (JSON or YAML, `/etc/cdi`, `/var/run/cdi`) names devices `vendor/class=name` and the
//! edits a container needs for each: device nodes, read-only driver mounts and environment. MVF
//! reads the same files Docker, Podman and containerd use, so a vendor's generated spec works
//! unchanged. Only what the sandbox can honour is offered: a device whose edits need OCI hooks,
//! writable mounts or an unsafe path is reported and **not** grantable.
//!
//! [`generate_intel`] writes a spec for the Intel GPU of this host (a DRM render node, or the
//! paravirtualised `/dev/dxg` of a WSL2 kernel with the driver libraries Windows projects into it).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use mvf_contract::{DeviceAccess, DeviceGrant};
use serde_json::{Value, json};

/// A read-only host path a device needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mount {
    /// Host path.
    pub host_path: PathBuf,
    /// Path inside the container.
    pub container_path: String,
}

/// What granting devices changes in a container.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Edits {
    /// Environment (`KEY=value`).
    pub env: Vec<String>,
    /// Device nodes.
    pub devices: Vec<DeviceGrant>,
    /// Read-only driver mounts.
    pub mounts: Vec<Mount>,
}

impl Edits {
    fn merge(&mut self, other: &Edits) {
        for e in &other.env {
            if !self.env.contains(e) {
                self.env.push(e.clone());
            }
        }
        for d in &other.devices {
            if !self.devices.contains(d) {
                self.devices.push(d.clone());
            }
        }
        for m in &other.mounts {
            if !self.mounts.contains(m) {
                self.mounts.push(m.clone());
            }
        }
    }

    /// One line for the node's log.
    pub fn describe(&self) -> String {
        let devices: Vec<&str> = self.devices.iter().map(|d| d.path.as_str()).collect();
        let mounts: Vec<&str> = self
            .mounts
            .iter()
            .map(|m| m.container_path.as_str())
            .collect();
        format!(
            "device nodes [{}], read-only mounts [{}], {} env",
            devices.join(", "),
            mounts.join(", "),
            self.env.len()
        )
    }
}

/// The CDI devices of this host.
#[derive(Debug, Clone, Default)]
pub struct Registry {
    devices: BTreeMap<String, Edits>,
    problems: Vec<String>,
}

/// Default CDI directories; `MVF_CDI_DIRS` (path list) replaces them.
pub fn default_dirs() -> Vec<PathBuf> {
    match std::env::var_os("MVF_CDI_DIRS") {
        Some(v) => std::env::split_paths(&v).collect(),
        None => vec!["/etc/cdi".into(), "/var/run/cdi".into()],
    }
}

impl Registry {
    /// Loads the host's specs.
    pub fn load_default() -> Self {
        Self::load(&default_dirs())
    }

    /// Loads every `*.json`/`*.yaml` in `dirs`; a later directory overrides an earlier one, as the
    /// CDI specification orders them. A broken file never hides the others: see [`Self::problems`].
    pub fn load(dirs: &[PathBuf]) -> Self {
        let mut out = Self::default();
        for dir in dirs {
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            let mut files: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    matches!(
                        p.extension().and_then(|e| e.to_str()),
                        Some("json" | "yaml" | "yml")
                    )
                })
                .collect();
            files.sort();
            for file in files {
                if let Err(e) = out.add_file(&file) {
                    out.problems.push(format!("{}: {e}", file.display()));
                }
            }
        }
        out
    }

    fn add_file(&mut self, file: &Path) -> Result<(), String> {
        let text = std::fs::read_to_string(file).map_err(|e| e.to_string())?;
        let doc: Value =
            mvf_contract::yaml::from_str(&text, &mvf_contract::yaml::YamlLimits::default())
                .map_err(|e| e.to_string())?;
        self.add(&doc)
    }

    /// Adds one parsed CDI document.
    pub fn add(&mut self, doc: &Value) -> Result<(), String> {
        let kind = doc["kind"].as_str().ok_or("no `kind`")?;
        if kind.split('/').filter(|p| !p.is_empty()).count() != 2 {
            return Err(format!("`{kind}` is not `vendor/class`"));
        }
        let common = edits(&doc["containerEdits"])?;
        for d in doc["devices"].as_array().ok_or("no `devices`")? {
            let name = d["name"].as_str().ok_or("a device without a `name`")?;
            let full = format!("{kind}={name}");
            match edits(&d["containerEdits"]) {
                Ok(own) => {
                    let mut all = common.clone();
                    all.merge(&own);
                    self.devices.insert(full, all);
                }
                Err(e) => self.problems.push(format!("{full}: {e}")),
            }
        }
        Ok(())
    }

    /// Grantable names: described, supported, and with every host path present right now.
    pub fn names(&self) -> Vec<String> {
        self.devices
            .iter()
            .filter(|(_, e)| {
                e.devices.iter().all(|d| Path::new(&d.path).exists())
                    && e.mounts.iter().all(|m| m.host_path.exists())
            })
            .map(|(n, _)| n.clone())
            .collect()
    }

    /// Whether any grantable device is a GPU (`vendor/gpu=…`).
    pub fn has_gpu(&self) -> bool {
        self.names()
            .iter()
            .any(|n| n.split('=').next().is_some_and(|k| k.ends_with("/gpu")))
    }

    /// The merged edits of `names`; unknown devices are an error.
    pub fn edits(&self, names: &[String]) -> Result<Edits, String> {
        let mut out = Edits::default();
        for n in names {
            let e = self
                .devices
                .get(n)
                .ok_or_else(|| format!("CDI device `{n}` is not described on this host"))?;
            out.merge(e);
        }
        Ok(out)
    }

    /// Files and devices that could not be used, and why.
    pub fn problems(&self) -> &[String] {
        &self.problems
    }
}

fn edits(v: &Value) -> Result<Edits, String> {
    let mut out = Edits::default();
    if v.is_null() {
        return Ok(out);
    }
    if v["hooks"].as_array().is_some_and(|h| !h.is_empty()) {
        return Err("needs OCI hooks, which MVF does not run".into());
    }
    let list = |k: &str| v[k].as_array().cloned().unwrap_or_default();
    for e in list("env") {
        let e = e.as_str().ok_or("env entries are strings")?;
        // The protocol's own variables are never up for grabs.
        if !e.contains('=') || e.starts_with("MVF_") {
            return Err(format!("env `{e}` is not allowed"));
        }
        out.env.push(e.to_string());
    }
    for d in list("deviceNodes") {
        let path = d["path"].as_str().ok_or("a device node without `path`")?;
        if d["hostPath"].as_str().is_some_and(|h| h != path) {
            return Err(format!("device `{path}` is renamed, which is unsupported"));
        }
        if !path.starts_with("/dev/") || path.contains("..") {
            return Err(format!("device path `{path}` is outside /dev"));
        }
        out.devices.push(DeviceGrant {
            path: path.to_string(),
            access: match d["permissions"].as_str().unwrap_or("rw") {
                p if p.contains('r') && p.contains('w') => DeviceAccess::Rw,
                p if p.contains('w') => DeviceAccess::W,
                _ => DeviceAccess::R,
            },
        });
    }
    for m in list("mounts") {
        let (Some(host), Some(target)) = (m["hostPath"].as_str(), m["containerPath"].as_str())
        else {
            return Err("a mount needs `hostPath` and `containerPath`".into());
        };
        let ro = m["options"]
            .as_array()
            .is_some_and(|o| o.iter().any(|x| x == "ro"));
        if !ro {
            return Err(format!(
                "mount `{target}` is writable; only `ro` is granted"
            ));
        }
        let reserved = ["/proc", "/sys", "/dev", "/mvf", "/tmp"];
        if !target.starts_with('/')
            || target.contains("..")
            || target == "/"
            || reserved
                .iter()
                .any(|r| target == *r || target.starts_with(&format!("{r}/")))
        {
            return Err(format!("mount target `{target}` is not allowed"));
        }
        out.mounts.push(Mount {
            host_path: host.into(),
            container_path: target.to_string(),
        });
    }
    Ok(out)
}

/// A CDI document for this host's Intel GPU, or why there is none. `root` is `/` except in tests.
pub fn generate_intel(root: &Path) -> Result<Value, String> {
    let at = |p: &str| root.join(p.trim_start_matches('/'));
    let mut devices = Vec::new();
    // Native Linux: DRM render nodes whose PCI vendor is Intel.
    if let Ok(entries) = std::fs::read_dir(at("/dev/dri")) {
        let mut nodes: Vec<String> = entries
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .filter(|n| n.starts_with("renderD"))
            .collect();
        nodes.sort();
        for n in nodes {
            let vendor = std::fs::read_to_string(at(&format!("/sys/class/drm/{n}/device/vendor")))
                .unwrap_or_default();
            if vendor.trim() == "0x8086" {
                devices.push(json!({
                    "name": n,
                    "containerEdits": { "deviceNodes": [{ "path": format!("/dev/dri/{n}") }] },
                }));
            }
        }
    }
    // WSL2: the host's GPU through dxgkrnl; the user-mode driver comes from Windows.
    if devices.is_empty() && at("/dev/dxg").exists() {
        let lib = at("/usr/lib/wsl");
        let intel = std::fs::read_dir(lib.join("drivers"))
            .map(|e| {
                e.flatten().any(|d| {
                    let n = d.file_name().to_string_lossy().to_lowercase();
                    n.starts_with("iigd") || n.starts_with("cui_dch") || n.starts_with("igdlh")
                })
            })
            .unwrap_or(false);
        if !intel {
            return Err("/dev/dxg exists but no Intel display driver is projected into /usr/lib/wsl/drivers".into());
        }
        devices.push(json!({
            "name": "wsl",
            "containerEdits": {
                "deviceNodes": [{ "path": "/dev/dxg" }],
                "mounts": [{ "hostPath": "/usr/lib/wsl", "containerPath": "/usr/lib/wsl", "options": ["ro", "rbind"] }],
                "env": ["LD_LIBRARY_PATH=/usr/lib/wsl/lib"],
            },
        }));
    }
    if devices.is_empty() {
        return Err("no Intel GPU: no Intel DRM render node and no /dev/dxg".into());
    }
    // `all` is what contracts ask for: the machine's Intel GPU, whatever its node is called.
    let mut all = devices[0].clone();
    all["name"] = json!("all");
    devices.push(all);
    Ok(json!({ "cdiVersion": "0.6.0", "kind": "intel.com/gpu", "devices": devices }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(edits: Value) -> Value {
        json!({ "cdiVersion": "0.6.0", "kind": "acme.com/gpu", "devices": [{ "name": "0", "containerEdits": edits }] })
    }

    #[test]
    fn supported_edits_are_offered_only_while_their_host_paths_exist() {
        let mut r = Registry::default();
        r.add(&doc(
            json!({ "deviceNodes": [{ "path": "/dev/definitely-missing" }] }),
        ))
        .expect("add");
        assert!(r.names().is_empty() && !r.has_gpu());
        assert!(r.edits(&["acme.com/gpu=9".into()]).is_err());
        let mut present = Registry::default();
        present.add(&doc(json!({ "env": ["A=b"] }))).expect("add");
        assert_eq!(present.names(), ["acme.com/gpu=0"]);
        assert!(present.has_gpu());
    }

    #[test]
    fn edits_the_sandbox_cannot_honour_make_the_device_ungrantable() {
        for bad in [
            json!({ "hooks": [{ "hookName": "createContainer", "path": "/bin/x" }] }),
            json!({ "mounts": [{ "hostPath": "/a", "containerPath": "/opt/a", "options": ["rw"] }] }),
            json!({ "mounts": [{ "hostPath": "/a", "containerPath": "/proc/x", "options": ["ro"] }] }),
            json!({ "deviceNodes": [{ "path": "/etc/shadow" }] }),
            json!({ "env": ["MVF_ARENA_PATH=/x"] }),
        ] {
            let mut r = Registry::default();
            r.add(&doc(bad.clone()))
                .expect("the document itself parses");
            assert!(r.names().is_empty(), "{bad}");
            assert_eq!(r.problems().len(), 1, "{bad}");
        }
    }

    #[test]
    fn an_intel_spec_is_generated_only_for_intel_hardware() {
        let root = std::env::temp_dir().join(format!("mvf-cdi-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("dev/dri")).expect("dir");
        assert!(generate_intel(&root).is_err());
        std::fs::write(root.join("dev/dri/renderD128"), b"").expect("node");
        let vendor = root.join("sys/class/drm/renderD128/device");
        std::fs::create_dir_all(&vendor).expect("dir");
        std::fs::write(vendor.join("vendor"), "0x10de\n").expect("vendor");
        assert!(
            generate_intel(&root).is_err(),
            "an NVIDIA node is not Intel"
        );
        std::fs::write(vendor.join("vendor"), "0x8086\n").expect("vendor");
        let spec = generate_intel(&root).expect("intel");
        let mut r = Registry::default();
        r.add(&spec).expect("our own spec parses");
        assert!(r.edits(&["intel.com/gpu=all".into()]).is_ok());
        let _ = std::fs::remove_dir_all(&root);
    }
}
