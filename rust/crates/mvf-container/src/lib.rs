//! # mvf-container — daemonless OCI execution backend
//!
//! Runs an OCI image from the MVF content store (#17) through a **low-level OCI runtime** (`runc`
//! or `crun`, found on `PATH` or via `MVF_OCI_RUNTIME`) — no Docker Engine, no containerd, no
//! daemon. The container's stdio *is* the MVF worker protocol, and the engine arena is bind-mounted,
//! so a containerised node is supervised, typed and zero-copy exactly like a local worker: this
//! crate only supplies a [`mvf_worker::Launcher`].
//!
//! Linux only (OCI images need a Linux kernel). On other hosts [`OciRuntime::detect`] returns
//! `None`, the backend is not registered, and contracts that need it are rejected by negotiation.
//! The sandbox policy is documented in [`spec`].

pub mod cdi;
pub mod host;
pub mod network;
pub mod package;
pub mod seccomp;
pub mod spec;

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use mvf_contract::{
    Artifact, BackendCapabilities, BackendKind, Cancellation, GrantSupport, IsolationLevel,
    MemoryDomain, NetworkPolicy, NodeContract, Replacement, Target,
};
use mvf_engine::{ExecutionBackend, InstantiateRequest, NodeError, NodeErrorKind, NodeHandle};
use mvf_oci::{ContentStore, ImageRecord};
use mvf_worker::process::LaunchSpec;
use mvf_worker::{Launcher, worker_node};

use crate::spec::{CONTAINER_DISPLAY, DeviceNode, IdMapping, Lsm, SpecInput, runtime_spec};

/// A detected low-level OCI runtime and what this host lets it enforce.
#[derive(Debug, Clone)]
pub struct OciRuntime {
    /// Runtime binary.
    pub path: PathBuf,
    /// `--version` output (first line).
    pub version: String,
    /// Running as root (rootful containers, cgroup limits, user-namespace remapping).
    pub root: bool,
    /// cgroup v2 controllers available for limits.
    pub controllers: Vec<String>,
    /// The runtime was built with seccomp support.
    pub seccomp: bool,
}

pub(crate) fn running_as_root() -> bool {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("Uid:"))
                .and_then(|l| l.split_whitespace().nth(2).map(|e| e == "0"))
        })
        .unwrap_or(false)
}

pub(crate) fn first_on_path(names: &[&str]) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .flat_map(|dir| names.iter().map(move |n| dir.join(n)))
        .find(|p| p.is_file())
}

impl OciRuntime {
    /// Detects a runtime on this host. `None` on non-Linux hosts or when no runtime is installed.
    pub fn detect() -> Option<Self> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        let path = std::env::var_os("MVF_OCI_RUNTIME")
            .map(PathBuf::from)
            .or_else(|| first_on_path(&["runc", "crun"]))?;
        let out = Command::new(&path).arg("--version").output().ok()?;
        let text = String::from_utf8_lossy(&out.stdout).to_string();
        let root = running_as_root();
        let controllers = std::fs::read_to_string("/sys/fs/cgroup/cgroup.controllers")
            .map(|s| s.split_whitespace().map(str::to_string).collect())
            .unwrap_or_default();
        Some(Self {
            version: text.lines().next().unwrap_or_default().to_string(),
            seccomp: text.to_lowercase().contains("seccomp"),
            path,
            root,
            controllers,
        })
    }

    fn enforces(&self, controller: &str) -> bool {
        self.root && self.controllers.iter().any(|c| c == controller)
    }
}

/// Host device paths that can be granted (character/block devices under `/dev` and `/dev/dri`).
fn grantable_devices() -> Vec<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        let mut out = Vec::new();
        for dir in ["/dev", "/dev/dri"] {
            if let Ok(entries) = std::fs::read_dir(dir) {
                for e in entries.flatten() {
                    if let Ok(t) = e.file_type()
                        && (t.is_char_device() || t.is_block_device())
                    {
                        out.push(e.path().display().to_string());
                    }
                }
            }
        }
        out.sort();
        out
    }
    #[cfg(not(unix))]
    Vec::new()
}

/// The host's security-module profile: `MVF_OCI_APPARMOR_PROFILE` when AppArmor is enabled in the
/// kernel, else `MVF_OCI_SELINUX_LABEL` when SELinux is. Nothing is loaded by MVF: the profile must
/// already exist, as with Docker's `--security-opt`.
fn detect_lsm() -> Option<Lsm> {
    let apparmor = std::fs::read_to_string("/sys/module/apparmor/parameters/enabled")
        .is_ok_and(|v| v.trim_start().starts_with('Y'));
    if apparmor && let Ok(profile) = std::env::var("MVF_OCI_APPARMOR_PROFILE") {
        return Some(Lsm::AppArmor(profile));
    }
    let selinux = Path::new("/sys/fs/selinux/enforce").exists();
    if selinux && let Ok(label) = std::env::var("MVF_OCI_SELINUX_LABEL") {
        return Some(Lsm::SeLinux(label));
    }
    None
}

/// The OCI backend.
#[derive(Debug, Clone)]
pub struct OciBackend {
    runtime: OciRuntime,
    store: ContentStore,
    state_dir: PathBuf,
    /// What composing the most recent rootfs did (layer reuse, links), for reports and tests.
    last_rootfs: std::sync::Arc<std::sync::Mutex<Option<mvf_oci::CacheReport>>>,
    /// Force the seccomp allowlist for every node (`MVF_OCI_SECCOMP=allowlist`).
    allowlist: bool,
    /// The security-module profile this host applies, when its kernel has the LSM enabled.
    lsm: Option<Lsm>,
    /// Enforced per-node networking (`network: restricted`), when this host can provide it.
    network: Option<network::NetworkSupport>,
    /// CDI devices this host describes (`/etc/cdi`, `/var/run/cdi` or `MVF_CDI_DIRS`).
    cdi: std::sync::Arc<cdi::Registry>,
}

impl OciBackend {
    /// A backend using `runtime`, images from `store` and scratch state (rootfs cache, bundles,
    /// runtime state) under `state_dir`.
    pub fn new(runtime: OciRuntime, store: ContentStore, state_dir: impl Into<PathBuf>) -> Self {
        let state_dir = state_dir.into();
        // Created here with ordinary permissions: a low-level runtime asked about its (not yet
        // existing) state root creates every missing parent private to root, and the remapped
        // container root could then not reach its rootfs. Failure surfaces when a node starts.
        let _ = std::fs::create_dir_all(state_dir.join("runtime"));
        Self {
            runtime,
            store,
            state_dir,
            last_rootfs: Default::default(),
            allowlist: std::env::var("MVF_OCI_SECCOMP").is_ok_and(|v| v == "allowlist"),
            lsm: detect_lsm(),
            network: network::NetworkSupport::detect(),
            cdi: std::sync::Arc::new(cdi::Registry::load_default()),
        }
    }

    /// Uses `registry` instead of the host's CDI directories.
    pub fn with_cdi(mut self, registry: cdi::Registry) -> Self {
        self.cdi = std::sync::Arc::new(registry);
        self
    }

    /// The CDI devices in use.
    pub fn cdi(&self) -> &cdi::Registry {
        &self.cdi
    }

    /// Where the rootfs cache, bundles and runtime state live.
    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    /// Applies the seccomp allowlist to every node, whatever its contract says.
    pub fn with_syscall_allowlist(mut self, on: bool) -> Self {
        self.allowlist = on;
        self
    }

    /// Overrides the security-module profile (`None` disables it). The profile must exist on the
    /// host; the runtime refuses to start a container otherwise.
    pub fn with_lsm(mut self, lsm: Option<Lsm>) -> Self {
        self.lsm = lsm;
        self
    }

    /// What composing the most recent rootfs did (`None` until one was composed; a rootfs already
    /// in the cache is not composed again).
    pub fn last_rootfs(&self) -> Option<mvf_oci::CacheReport> {
        self.last_rootfs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Detects a runtime and returns a backend, or `None` when this host cannot run OCI images.
    pub fn detect(store: ContentStore, state_dir: impl Into<PathBuf>) -> Option<Self> {
        OciRuntime::detect().map(|r| Self::new(r, store, state_dir))
    }

    /// The runtime in use.
    pub fn runtime(&self) -> &OciRuntime {
        &self.runtime
    }

    fn find(&self, digest: &str) -> Result<ImageRecord, NodeError> {
        self.store
            .records()
            .map_err(|e| NodeError::new(NodeErrorKind::StartFailed, e.to_string()))?
            .into_iter()
            .find(|r| r.manifest.digest.as_str() == digest)
            .ok_or_else(|| {
                NodeError::new(
                    NodeErrorKind::StartFailed,
                    format!(
                        "image {digest} is not in the store (import it with `mvf image import`)"
                    ),
                )
            })
    }
}

impl ExecutionBackend for OciBackend {
    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            kind: BackendKind::Oci,
            // Namespaces + dropped capabilities + no-new-privs + seccomp make a security sandbox;
            // without seccomp support the runtime only gives a process-level boundary.
            isolation: if self.runtime.seccomp {
                IsolationLevel::Sandbox
            } else {
                IsolationLevel::Process
            },
            // A GPU is reachable only through a CDI device: without one on this host, a GPU
            // placement is rejected here instead of failing (or silently running on the CPU)
            // inside the node.
            targets: if self.cdi.has_gpu() {
                vec![Target::Cpu, Target::Gpu]
            } else {
                vec![Target::Cpu]
            },
            zero_copy_domains: vec![MemoryDomain::Host],
            cancellation: Cancellation::Enforceable,
            enforceable_termination: true,
            enforces_memory_limit: self.runtime.enforces("memory"),
            enforces_cpu_limit: self.runtime.enforces("cpu"),
            enforces_pids_limit: self.runtime.enforces("pids"),
            // Stateful through the protocol's `checkpoint`/`restore` messages, as for any node.
            replacement: vec![Replacement::Stateless, Replacement::Stateful],
            grants: GrantSupport {
                network: {
                    let mut modes = vec![NetworkPolicy::None, NetworkPolicy::Host];
                    if self.network.is_some() {
                        modes.push(NetworkPolicy::Restricted);
                    }
                    modes
                },
                devices: grantable_devices(),
                cdi_devices: self.cdi.names(),
                lsm: self.lsm.iter().map(Lsm::grant).collect(),
            },
            private_arenas: true,
            // Each mount is a bind (kernel read-only where asked) or a size-limited tmpfs; nothing
            // else of the host filesystem is visible.
            storage: mvf_contract::StorageSupport {
                mounts: true,
                enforced: true,
                hard_quota: true,
            },
            // Managed surfaces are bind-mounted files; a container is never given a display
            // server socket, so native windows are not granted.
            display: mvf_contract::DisplaySupport {
                native: false,
                managed_surface: true,
                fullscreen: false,
                session: "OCI sandbox: managed surfaces only, no display server socket is mounted"
                    .into(),
            },
        }
    }

    fn instantiate(
        &self,
        request: &InstantiateRequest<'_>,
        artifact: &Artifact,
    ) -> Result<Box<dyn NodeHandle>, NodeError> {
        let Artifact::Oci {
            digest,
            args,
            image,
            ..
        } = artifact
        else {
            return Err(NodeError::new(
                NodeErrorKind::Unsupported,
                "OCI backend received a non-OCI artifact",
            ));
        };
        let record = self.find(digest)?;
        let config = mvf_oci::read_config(&self.store, &record)
            .map_err(|e| NodeError::new(NodeErrorKind::StartFailed, e.to_string()))?
            .config
            .unwrap_or_default();
        // Contract arguments replace the image's default command and keep its entrypoint.
        let args = (!args.is_empty()).then(|| {
            let mut full = config.entrypoint.unwrap_or_default();
            full.extend(args.iter().cloned());
            full
        });
        let launcher = OciLauncher {
            backend: self.clone(),
            record,
            contract: request.contract.clone(),
            name: format!("{}-g{}", request.node_id, request.generation),
            args,
            target: request.target,
            labels: vec![
                ("dev.mvf.node".into(), request.node_id.to_string()),
                ("dev.mvf.generation".into(), request.generation.to_string()),
                (
                    "dev.mvf.module".into(),
                    request.contract.metadata.id.clone(),
                ),
                (
                    "dev.mvf.version".into(),
                    request.contract.metadata.version.clone(),
                ),
                ("dev.mvf.image".into(), image.clone()),
                ("dev.mvf.digest".into(), digest.clone()),
            ],
            container: None,
            binding: request.network.cloned(),
            network: None,
            storage: request.storage.to_vec(),
            grant: None,
            logs: Some((
                request.services.clone(),
                request.node_id.to_string(),
                request.generation,
            )),
        };
        worker_node(request, Box::new(launcher), false)
    }
}

static IDS: AtomicU64 = AtomicU64::new(0);

/// Composes (once per manifest digest and id mapping) and returns the read-only rootfs. Layers come
/// from the layer-level cache (`<state>/layers[-u<id>]/<diff_id>`): each is unpacked once, shared
/// by every image built on it, and hard-linked into the rootfs — so a packaged node image on an
/// already cached base unpacks only its own layers. Mount points the sandbox needs are created
/// here, while the tree is still writable, and with a user namespace the tree is owned by the
/// mapped container root (as Docker's userns-remap does).
fn ensure_rootfs(
    backend: &OciBackend,
    record: &ImageRecord,
    userns: Option<IdMapping>,
) -> Result<PathBuf, NodeError> {
    let fail = |m: String| NodeError::new(NodeErrorKind::StartFailed, m);
    let dir = backend.state_dir.join("rootfs");
    std::fs::create_dir_all(&dir).map_err(|e| fail(format!("{}: {e}", dir.display())))?;
    let key = match userns {
        Some(m) => format!("{}-u{}", record.manifest.digest.hex(), m.host_id),
        None => record.manifest.digest.hex().to_string(),
    };
    let rootfs = dir.join(&key);
    #[cfg(unix)]
    if userns.is_some() {
        // The remapped container root must be able to traverse every ancestor of the rootfs.
        use std::os::unix::fs::PermissionsExt;
        let mut p = Some(dir.as_path());
        while let Some(d) = p {
            if let Ok(m) = std::fs::metadata(d)
                && m.permissions().mode() & 0o001 == 0
            {
                return Err(fail(format!(
                    "{} is not traversable by the user-namespace root (mode {:o}); put the OCI state directory elsewhere (MVF_OCI_STATE) or set MVF_OCI_USERNS=0",
                    d.display(),
                    m.permissions().mode() & 0o777
                )));
            }
            p = d.parent();
        }
    }
    if rootfs.is_dir() {
        return Ok(rootfs);
    }
    let tmp = dir.join(format!(
        "{key}.tmp-{}-{}",
        std::process::id(),
        IDS.fetch_add(1, Ordering::Relaxed)
    ));
    let layers = mvf_oci::LayerCache::new(backend.state_dir.join(match userns {
        Some(m) => format!("layers-u{}", m.host_id),
        None => "layers".into(),
    }));
    let owner = userns.map(|m| m.host_id);
    let chown_layer = |root: &Path| -> std::io::Result<()> {
        match userns {
            Some(m) => chown_tree(root, m.host_id),
            None => Ok(()),
        }
    };
    let report = layers
        .materialize(&backend.store, record, &tmp, &chown_layer, owner)
        .map_err(|e| fail(format!("compose rootfs: {e}")))?;
    *backend
        .last_rootfs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(report);
    let prepared = prepare_rootfs(&tmp, userns).map_err(|e| fail(format!("prepare rootfs: {e}")));
    if let Err(e) = prepared {
        let _ = std::fs::remove_dir_all(&tmp);
        return Err(e);
    }
    if std::fs::rename(&tmp, &rootfs).is_err() {
        // Another preparation won the race; theirs is identical.
        let _ = std::fs::remove_dir_all(&tmp);
    }
    Ok(rootfs)
}

/// Creates a mount target directory in the composed rootfs. A target must not resolve through a
/// symlink or a file the image ships: mounting there would land somewhere else than declared.
fn prepare_target(rootfs: &Path, target: &str, userns: Option<IdMapping>) -> Result<(), String> {
    let mut path = rootfs.to_path_buf();
    for part in target.trim_start_matches('/').split('/') {
        path.push(part);
        match std::fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_symlink() => {
                return Err(format!(
                    "mount target `{target}` resolves through a symlink in the image (`/{}`)",
                    path.strip_prefix(rootfs).unwrap_or(&path).display()
                ));
            }
            Ok(m) if !m.is_dir() => {
                return Err(format!(
                    "mount target `{target}`: `/{}` is a file in the image",
                    path.strip_prefix(rootfs).unwrap_or(&path).display()
                ));
            }
            Ok(_) => {}
            Err(_) => {
                std::fs::create_dir(&path).map_err(|e| format!("{}: {e}", path.display()))?;
                #[cfg(unix)]
                if let Some(m) = userns {
                    let _ = std::os::unix::fs::lchown(&path, Some(m.host_id), Some(m.host_id));
                }
            }
        }
    }
    #[cfg(not(unix))]
    let _ = userns;
    Ok(())
}

/// Creates the sandbox's mount points in a composed rootfs. Layer content already has its owner
/// (set once per cached layer), so only what is created here is chowned.
fn prepare_rootfs(root: &Path, userns: Option<IdMapping>) -> std::io::Result<()> {
    let mut created = Vec::new();
    for d in ["proc", "sys", "dev", "tmp", "mvf", "mvf/display"] {
        let p = root.join(d);
        if std::fs::symlink_metadata(&p).is_err() {
            std::fs::create_dir_all(&p)?;
            created.push(p);
        }
    }
    let arena = root.join("mvf/arena");
    if std::fs::symlink_metadata(&arena).is_err() {
        std::fs::write(&arena, [])?;
        created.push(arena);
    }
    #[cfg(unix)]
    if let Some(m) = userns {
        std::os::unix::fs::lchown(root, Some(m.host_id), Some(m.host_id))?;
        for p in created {
            std::os::unix::fs::lchown(&p, Some(m.host_id), Some(m.host_id))?;
        }
    }
    #[cfg(not(unix))]
    let _ = (userns, created);
    Ok(())
}

/// Gives a whole tree to the mapped container root (one cached layer, once).
fn chown_tree(p: &Path, id: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::lchown(p, Some(id), Some(id))?;
        let meta = std::fs::symlink_metadata(p)?;
        if meta.is_dir() {
            for e in std::fs::read_dir(p)? {
                chown_tree(&e?.path(), id)?;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (p, id);
    Ok(())
}

#[cfg(unix)]
fn device_node(grant: &mvf_contract::DeviceGrant) -> Result<DeviceNode, String> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let m = std::fs::metadata(&grant.path).map_err(|e| format!("{}: {e}", grant.path))?;
    let kind = if m.file_type().is_char_device() {
        'c'
    } else if m.file_type().is_block_device() {
        'b'
    } else {
        return Err(format!("{} is not a device node", grant.path));
    };
    let rdev = m.rdev();
    // Linux dev_t encoding (glibc `major`/`minor`).
    let major = ((rdev >> 8) & 0xfff) | ((rdev >> 32) & !0xfff);
    let minor = (rdev & 0xff) | ((rdev >> 12) & !0xff);
    Ok(DeviceNode {
        path: grant.path.clone(),
        kind,
        major: major as i64,
        minor: minor as i64,
        access: grant.access,
    })
}

#[cfg(not(unix))]
fn device_node(grant: &mvf_contract::DeviceGrant) -> Result<DeviceNode, String> {
    Err(format!("{}: device grants need Linux", grant.path))
}

/// User namespace used when the host runs as root: container 0..65536 → host 100000..165536.
pub const USERNS: IdMapping = IdMapping {
    host_id: 100_000,
    size: 65_536,
};

/// Supplementary group (container id) every sandboxed node runs with. Files several nodes share
/// (the arena, display surfaces, managed volumes) belong to it, so images may run as any `USER`.
pub const SHARED_GID: u32 = 64_999;

/// Gives a shared host file to the node: owned by `uid`, usable by every node through
/// [`SHARED_GID`], closed to everyone else on the host.
#[cfg(unix)]
fn share(path: &Path, m: IdMapping) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::os::unix::fs::chown(path, Some(m.host_id), Some(m.host_id + SHARED_GID))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o660))
}

struct OciLauncher {
    backend: OciBackend,
    record: ImageRecord,
    contract: NodeContract,
    name: String,
    args: Option<Vec<String>>,
    /// Negotiated target (`MVF_TARGET`): accelerator devices are injected only for `gpu`.
    target: Target,
    /// Runtime annotations identifying the container (`mvf container ls`).
    labels: Vec<(String, String)>,
    container: Option<(String, PathBuf)>,
    /// Deployment-time network binding.
    binding: Option<mvf_contract::NetworkBinding>,
    /// The enforced network, while the container exists.
    network: Option<network::NodeNetwork>,
    /// Where the effective policy and counters are reported.
    logs: Option<(mvf_engine::HostServices, String, u64)>,
    /// Bound mounts (#31) and what was provisioned for the current container.
    storage: Vec<mvf_contract::BoundMount>,
    grant: Option<mvf_storage::Grant>,
}

impl OciLauncher {
    fn log(&self, message: String) {
        if let Some((services, node, generation)) = &self.logs {
            services.log(node, *generation, "supervisor", message);
        }
    }

    /// Provisions the node's mounts for this container: binds of managed volumes, operator host
    /// directories and pinned artifact views, and size-limited tmpfs scratch. Mount targets are
    /// created in the rootfs here, refusing any that resolves through a symlink in the image.
    fn storage_mounts(
        &mut self,
        rootfs: &Path,
        userns: Option<IdMapping>,
        uid: u32,
    ) -> Result<Vec<crate::spec::VolumeMount>, NodeError> {
        let fail = |m: String| NodeError::new(NodeErrorKind::StartFailed, m);
        if self.storage.is_empty() {
            return Ok(Vec::new());
        }
        let Some((services, node, generation)) = self.logs.clone() else {
            return Ok(Vec::new());
        };
        for b in &self.storage {
            prepare_target(rootfs, &b.mount.target, userns).map_err(&fail)?;
        }
        let grant = services
            .storage
            .provision(
                &node,
                generation,
                &self.storage,
                services.package_dir.as_deref(),
                mvf_storage::Scratch::Tmpfs,
                userns.map(|m| mvf_storage::Owner {
                    uid: m.host_id + uid,
                    gid: m.host_id + SHARED_GID,
                }),
            )
            .map_err(|e| fail(e.to_string()))?;
        let mounts = grant
            .mounts
            .iter()
            .map(|m| crate::spec::VolumeMount {
                target: m.target.clone(),
                source: m.host_path.clone(),
                read_only: m.read_only,
                tmpfs_bytes: match m.source {
                    mvf_storage::Source::Scratch { max_bytes } => Some(max_bytes),
                    _ => None,
                },
            })
            .collect();
        self.log(format!(
            "storage: {} (kernel-enforced: only these mounts are visible, read-only binds are read-only, scratch is a size-limited tmpfs)",
            grant
                .mounts
                .iter()
                .map(mvf_storage::Provisioned::describe)
                .collect::<Vec<_>>()
                .join("; ")
        ));
        self.grant = Some(grant);
        Ok(mounts)
    }

    /// The node's managed surfaces (allocated per pipeline node, so every generation and every
    /// restart gets the same files), owned by the mapped container root.
    fn display_surfaces(&self, userns: Option<IdMapping>) -> Result<Vec<PathBuf>, NodeError> {
        use mvf_contract::DisplayMode;
        let d = self.contract.spec.permissions.display;
        let Some((services, node, _)) = &self.logs else {
            return Ok(Vec::new());
        };
        let fail = |m: String| NodeError::new(NodeErrorKind::StartFailed, m);
        match d.mode {
            DisplayMode::None => Ok(Vec::new()),
            // Negotiation admits this only for `required: false`.
            DisplayMode::Native => {
                self.log(
                    "display: headless — a container is never given a display server socket".into(),
                );
                Ok(Vec::new())
            }
            DisplayMode::ManagedSurface => {
                let request = mvf_worker::surface_request(node, &self.contract);
                let paths = match services.display.surfaces(node, &request) {
                    Ok(p) => p,
                    Err(e) if !d.required => {
                        self.log(format!("display: headless — {e}"));
                        return Ok(Vec::new());
                    }
                    Err(e) => return Err(fail(e.to_string())),
                };
                #[cfg(unix)]
                if let Some(m) = userns {
                    for p in &paths {
                        for f in [p.clone(), mvf_display::surface::writer_lock_path(p)] {
                            share(&f, m)
                                .map_err(|e| fail(format!("chown {}: {e}", f.display())))?;
                        }
                    }
                }
                #[cfg(not(unix))]
                let _ = userns;
                self.log(format!(
                    "display: {} managed surface(s) bind-mounted at {CONTAINER_DISPLAY} (input: \
                     keyboard={}, mouse={}); no display server socket, host lock or other \
                     node's surface is visible",
                    paths.len(),
                    d.keyboard,
                    d.mouse
                ));
                Ok(paths)
            }
        }
    }

    /// Prepares the enforced network of `network: restricted` (fails closed when unavailable).
    fn prepare_network(&mut self, id: &str) -> Result<Option<PathBuf>, NodeError> {
        let fail = |m: String| NodeError::new(NodeErrorKind::StartFailed, m);
        match self.contract.spec.permissions.network.mode() {
            NetworkPolicy::Restricted => {
                let support = self.backend.network.clone().ok_or_else(|| {
                    fail("`network: restricted` needs root, `ip` and `nft` on this host".into())
                })?;
                let policy = network::Policy::resolve(
                    &self.contract.spec.permissions.network,
                    self.binding.as_ref(),
                )
                .map_err(fail)?;
                // Generations of one pipeline node share its host ports (handover on promotion);
                // a generic workload owns them alone.
                let owner = self
                    .logs
                    .as_ref()
                    .map_or_else(|| id.to_string(), |(_, node, _)| node.clone());
                let net =
                    network::NodeNetwork::setup(&support, &self.backend.state_dir, &owner, policy)
                        .map_err(|e| fail(format!("network: {e}")))?;
                self.log(net.describe());
                if !net.publishes() {
                    let ports: Vec<String> = net
                        .policy
                        .host_ports()
                        .iter()
                        .map(|(p, n)| format!("{}/{n}", p.as_str()))
                        .collect();
                    self.log(format!(
                        "network: standby until promoted (the previous generation publishes {})",
                        ports.join(", ")
                    ));
                }
                let path = net.netns_path();
                self.network = Some(net);
                Ok(Some(path))
            }
            NetworkPolicy::Host => {
                self.log("network: host (the host's network, not isolated)".into());
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    fn release_network(&mut self) {
        if let Some(mut net) = self.network.take() {
            let counters = net.counters();
            if !counters.is_empty() {
                let text: Vec<String> = counters
                    .iter()
                    .map(|(k, p, b)| format!("{k}={p}p/{b}B"))
                    .collect();
                self.log(format!("network counters: {}", text.join(" ")));
            }
            net.teardown();
        }
    }
    fn bundle(
        &mut self,
        arena: &Path,
        protocol_env: &[(String, String)],
    ) -> Result<LaunchSpec, NodeError> {
        let fail = |m: String| NodeError::new(NodeErrorKind::StartFailed, m);
        let userns = (self.backend.runtime.root
            && std::env::var_os("MVF_OCI_USERNS").is_none_or(|v| v != "0"))
        .then_some(USERNS);
        let rootfs = ensure_rootfs(&self.backend, &self.record, userns)?;
        let config = mvf_oci::read_config(&self.backend.store, &self.record)
            .map_err(|e| fail(e.to_string()))?
            .config
            .unwrap_or_default();
        let (uid, _) = spec::resolve_user(config.user.as_deref(), &rootfs).map_err(fail)?;
        let permissions = &self.contract.spec.permissions;
        // After a CPU fallback the node gets no accelerator at all.
        let accelerated = self.target == self.contract.spec.execution.placement.target;
        let mut devices = permissions
            .devices
            .iter()
            .filter(|_| accelerated)
            .map(device_node)
            .collect::<Result<Vec<_>, _>>()
            .map_err(fail)?;
        let edits = if accelerated && !permissions.cdi_devices.is_empty() {
            let edits = self
                .backend
                .cdi
                .edits(&permissions.cdi_devices)
                .map_err(fail)?;
            self.log(format!(
                "devices: CDI {} -> {}",
                permissions.cdi_devices.join(", "),
                edits.describe()
            ));
            edits
        } else {
            cdi::Edits::default()
        };
        for grant in &edits.devices {
            devices.push(device_node(grant).map_err(fail)?);
        }
        #[cfg(unix)]
        if let Some(m) = userns {
            // The node must be able to write its output slots, whatever user its image runs as.
            share(arena, m)
                .map_err(|e| fail(format!("chown arena: {e}")))?;
        }
        let id = format!(
            "mvf-{}-{}-{}",
            self.name
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() || c == '-' {
                    c
                } else {
                    '-'
                })
                .collect::<String>(),
            std::process::id(),
            IDS.fetch_add(1, Ordering::Relaxed)
        );
        for m in &edits.mounts {
            prepare_target(&rootfs, &m.container_path, userns).map_err(&fail)?;
        }
        let netns = self.prepare_network(&id)?;
        let surfaces = self
            .display_surfaces(userns)
            .inspect_err(|_| self.release_network())?;
        let volumes = self
            .storage_mounts(&rootfs, userns, uid)
            .inspect_err(|_| self.release_network())?;
        let display: Vec<(String, PathBuf)> = surfaces
            .iter()
            .enumerate()
            .flat_map(|(k, p)| {
                [
                    (format!("{CONTAINER_DISPLAY}/{k}.surface"), p.clone()),
                    (
                        format!("{CONTAINER_DISPLAY}/{k}.surface.writer.lock"),
                        mvf_display::surface::writer_lock_path(p),
                    ),
                ]
            })
            .collect();
        let mut extra_env = vec![
            "PYTHONUNBUFFERED=1".to_string(),
            "PYTHONDONTWRITEBYTECODE=1".to_string(),
        ];
        // The protocol offer crosses into the container through its explicit environment; the
        // control channel itself is the container's stdio, inherited from runc (#32).
        extra_env.extend(protocol_env.iter().map(|(k, v)| format!("{k}={v}")));
        extra_env.push(format!(
            "MVF_TARGET={}",
            match self.target {
                Target::Cpu => "cpu",
                Target::Gpu => "gpu",
            }
        ));
        extra_env.extend(edits.env.iter().cloned());
        if let Some(ip) = self.binding.as_ref().and_then(|b| b.advertise.clone()) {
            extra_env.push(format!("MVF_ADVERTISE_IP={ip}"));
        }
        for m in self.grant.iter().flat_map(|g| g.mounts.iter()) {
            extra_env.push(format!("{}={}", m.env, m.target));
        }
        if !surfaces.is_empty() {
            let paths: Vec<String> = (0..surfaces.len())
                .map(|k| format!("{CONTAINER_DISPLAY}/{k}.surface"))
                .collect();
            extra_env.push(format!("MVF_DISPLAY_SURFACES={}", paths.join(":")));
        }
        let spec = runtime_spec(&SpecInput {
            rootfs: &rootfs,
            arena,
            image: &config,
            contract: &self.contract,
            args: self.args.clone(),
            extra_env,
            devices,
            userns,
            hostname: "mvf-node".into(),
            syscalls: if self.backend.allowlist {
                mvf_contract::SyscallPolicy::Allowlist
            } else {
                self.contract.spec.isolation.syscalls
            },
            lsm: self.backend.lsm.clone(),
            netns,
            display,
            volumes,
            binds: edits.mounts.clone(),
            annotations: self.labels.clone(),
            cgroup: self
                .backend
                .runtime
                .root
                .then(|| format!("{}/{id}", host::CGROUP_PARENT)),
        })
        .map_err(|e| {
            self.release_network();
            fail(e)
        })?;
        let bundle = self.backend.state_dir.join("bundles").join(&id);
        std::fs::create_dir_all(&bundle).map_err(|e| fail(format!("{}: {e}", bundle.display())))?;
        std::fs::write(bundle.join("config.json"), spec.to_string())
            .map_err(|e| fail(format!("write config.json: {e}")))?;
        let root = self.backend.state_dir.join("runtime");
        self.container = Some((id.clone(), bundle.clone()));
        Ok(LaunchSpec {
            program: self.backend.runtime.path.clone().into_os_string(),
            args: vec![
                OsString::from("--root"),
                root.into_os_string(),
                "run".into(),
                "--bundle".into(),
                bundle.clone().into_os_string(),
                id.into(),
            ],
            cwd: bundle,
            // runc starts the container with the bundle's explicit environment only.
            env: vec![],
            remove_env: vec![],
        })
    }
}

impl Launcher for OciLauncher {
    fn prepare(&mut self, arena: &Path, env: &[(String, String)]) -> Result<LaunchSpec, NodeError> {
        self.bundle(arena, env)
    }

    fn cleanup(&mut self) {
        if let Some((id, bundle)) = self.container.take() {
            delete_container(&self.backend, &id);
            let _ = std::fs::remove_dir_all(bundle);
        }
        self.release_network();
        if let Some(mut grant) = self.grant.take() {
            for note in grant.release() {
                self.log(note);
            }
        }
    }

    fn promote(&mut self) -> Result<(), NodeError> {
        let Some(net) = self.network.as_mut() else {
            return Ok(());
        };
        if net.publishes() {
            return Ok(());
        }
        let t0 = Instant::now();
        net.promote().map_err(|e| {
            NodeError::new(NodeErrorKind::StartFailed, format!("network handover: {e}"))
        })?;
        let message = format!(
            "network: promoted, new connections reach {} (handover {} us)",
            net.node_ip,
            t0.elapsed().as_micros()
        );
        self.log(message);
        Ok(())
    }
}

fn delete_container(backend: &OciBackend, id: &str) {
    let _ = Command::new(&backend.runtime.path)
        .arg("--root")
        .arg(backend.state_dir.join("runtime"))
        .args(["delete", "--force", id])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Lists containers the runtime still knows about (for leak checks).
pub fn list_containers(backend: &OciBackend) -> Vec<String> {
    Command::new(&backend.runtime.path)
        .arg("--root")
        .arg(backend.state_dir.join("runtime"))
        .args(["list", "-q"])
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(str::to_string)
                .filter(|l| !l.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

/// Result of a generic (non-MVF) workload run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkloadOutput {
    /// Exit code of the container process (128+signal when killed).
    pub exit_code: Option<i32>,
    /// Captured stdout.
    pub stdout: String,
    /// Captured stderr.
    pub stderr: String,
    /// The run hit the timeout and was killed.
    pub timed_out: bool,
}

/// Runs an image's entrypoint (or `args`) to completion under the same sandbox as nodes. This is
/// the *generic workload* compatibility level: the image does not need to speak the MVF protocol.
pub fn run_workload(
    backend: &OciBackend,
    record: &ImageRecord,
    contract: &NodeContract,
    args: Option<Vec<String>>,
    timeout: Duration,
) -> Result<WorkloadOutput, NodeError> {
    run_workload_with(backend, record, contract, args, timeout, None)
}

/// [`run_workload`] with a deployment-time network binding (published ports, advertised address).
pub fn run_workload_with(
    backend: &OciBackend,
    record: &ImageRecord,
    contract: &NodeContract,
    args: Option<Vec<String>>,
    timeout: Duration,
    binding: Option<&mvf_contract::NetworkBinding>,
) -> Result<WorkloadOutput, NodeError> {
    let scratch = backend.state_dir.join("workload-arenas");
    std::fs::create_dir_all(&scratch).map_err(|e| NodeError::failed(e.to_string()))?;
    let arena = scratch.join(format!(
        "{}-{}",
        std::process::id(),
        IDS.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::write(&arena, []).map_err(|e| NodeError::failed(e.to_string()))?;
    let mut launcher = OciLauncher {
        backend: backend.clone(),
        record: record.clone(),
        contract: contract.clone(),
        name: "workload".into(),
        args,
        target: contract.spec.execution.placement.target,
        labels: vec![("dev.mvf.image".into(), record.name.clone())],
        container: None,
        binding: binding.cloned(),
        network: None,
        logs: None,
        storage: Vec::new(),
        grant: None,
    };
    let spec = launcher.bundle(&arena, &[])?;
    let mut child = Command::new(&spec.program)
        .args(&spec.args)
        .current_dir(&spec.cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| NodeError::new(NodeErrorKind::StartFailed, e.to_string()))?;
    let (mut out, mut err) = (child.stdout.take(), child.stderr.take());
    let t_out = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(o) = out.as_mut() {
            let _ = std::io::Read::read_to_string(o, &mut s);
        }
        s
    });
    let t_err = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(e) = err.as_mut() {
            let _ = std::io::Read::read_to_string(e, &mut s);
        }
        s
    });
    let started = Instant::now();
    let mut timed_out = false;
    let status = loop {
        if let Ok(Some(s)) = child.try_wait() {
            break Some(s);
        }
        if started.elapsed() > timeout {
            timed_out = true;
            launcher.cleanup();
            let _ = child.kill();
            break child.wait().ok();
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    launcher.cleanup();
    let _ = std::fs::remove_file(&arena);
    Ok(WorkloadOutput {
        exit_code: status.and_then(|s| s.code()),
        stdout: t_out.join().unwrap_or_default(),
        stderr: t_err.join().unwrap_or_default(),
        timed_out,
    })
}

#[cfg(all(test, unix))]
mod storage_target_tests {
    use super::prepare_target;

    #[test]
    fn a_mount_target_that_resolves_through_the_image_is_refused() {
        let rootfs = std::env::temp_dir().join(format!("mvf-target-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&rootfs);
        std::fs::create_dir_all(rootfs.join("srv")).expect("rootfs");
        // An image that ships `/models -> /etc` and a file at `/data`.
        std::os::unix::fs::symlink("/etc", rootfs.join("models")).expect("symlink");
        std::fs::write(rootfs.join("data"), b"x").expect("file");
        let err = prepare_target(&rootfs, "/models", None).expect_err("symlink");
        assert!(err.contains("symlink in the image"), "{err}");
        let err = prepare_target(&rootfs, "/data/in", None).expect_err("file");
        assert!(err.contains("is a file in the image"), "{err}");
        prepare_target(&rootfs, "/srv/results/day", None).expect("plain directories are created");
        assert!(rootfs.join("srv/results/day").is_dir());
        let _ = std::fs::remove_dir_all(&rootfs);
    }
}
