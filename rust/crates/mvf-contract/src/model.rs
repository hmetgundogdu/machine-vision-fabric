//! Typed model of the Universal Node Contract (`apiVersion: mvf.dev/v1alpha1`, `kind: NodeContract`).
//!
//! Every struct denies unknown fields; every enum is closed. Values that need cross-field checks
//! (identifiers, semantic versions, digests, policy compatibility) are validated in
//! [`crate::validate`], which reports *all* problems at once with stable codes.

use serde::{Deserialize, Serialize};

/// The only accepted `apiVersion` for node contracts in this release.
pub const NODE_CONTRACT_API_VERSION: &str = "mvf.dev/v1alpha1";
/// The only accepted `kind` for node contracts.
pub const NODE_CONTRACT_KIND: &str = "NodeContract";

/// A complete node contract document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct NodeContract {
    /// Must equal [`NODE_CONTRACT_API_VERSION`].
    pub api_version: String,
    /// Must equal [`NODE_CONTRACT_KIND`].
    pub kind: String,
    /// Stable logical identity of the node implementation.
    pub metadata: NodeMetadata,
    /// The typed interface and execution policy.
    pub spec: NodeSpec,
}

/// Stable logical identity. `id` + `version` identify one implementation generation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct NodeMetadata {
    /// Lower-case dotted/kebab identifier, e.g. `mvf.invert` or `vision.detector`.
    pub id: String,
    /// Semantic version of this implementation (`1.2.0`).
    pub version: String,
    /// Optional human description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Interface and policy of a node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct NodeSpec {
    /// Typed input and output ports.
    pub ports: Ports,
    /// Executable artifacts, in order of preference.
    pub artifacts: Vec<Artifact>,
    /// Backend selection and hardware placement.
    #[serde(default)]
    pub execution: Execution,
    /// Minimum isolation the node requires.
    #[serde(default)]
    pub isolation: Isolation,
    /// Memory domain and zero-copy requirement.
    #[serde(default)]
    pub memory: Memory,
    /// Activation, readiness, replacement and state contract.
    #[serde(default)]
    pub lifecycle: Lifecycle,
    /// Resource budget.
    #[serde(default)]
    pub resources: Resources,
    /// What a sandboxed node is granted. Everything not granted is denied.
    #[serde(default)]
    pub permissions: Permissions,
    /// Window hints for a node that presents (`permissions.display`); ignored when headless.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation: Option<Presentation>,
    /// Filesystem the node needs (#31): logical mounts the deployment binds to volumes.
    #[serde(default, skip_serializing_if = "Storage::is_empty")]
    pub storage: Storage,
}

/// `spec.storage`: what filesystem a node needs, by logical name. Where it comes from (a
/// persistent volume, a host directory, a digest-pinned artifact) is the deployment's choice.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Storage {
    /// Mounts, by logical name.
    #[serde(default)]
    pub mounts: Vec<StorageMount>,
    /// Whether the mount set, read-only access and scratch quotas must be enforced by the backend.
    #[serde(default)]
    pub isolation: StorageIsolation,
}

impl Storage {
    /// No mounts declared.
    pub fn is_empty(&self) -> bool {
        self.mounts.is_empty() && self.isolation == StorageIsolation::BestEffort
    }
}

/// `spec.storage.isolation`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StorageIsolation {
    /// Run on any backend; where nothing is enforced (trusted workers) placement says so.
    #[default]
    BestEffort,
    /// Only on a backend that confines the node to its mounts and enforces read-only access and
    /// scratch quotas (a sandbox); fails closed elsewhere.
    Required,
}

/// One logical mount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct StorageMount {
    /// Logical name (`[a-z][a-z0-9-]*`), bound by the pipeline node's `storage` map. Workers get the
    /// resolved path in `MVF_VOLUME_<NAME>` (upper case, `-` → `_`).
    pub name: String,
    /// Absolute POSIX path inside a sandbox (`/models`). Workers see the host path instead.
    pub target: String,
    /// Access the node needs.
    #[serde(default)]
    pub access: MountAccess,
    /// `volume` (bound by the deployment) or `scratch` (fresh, bounded space per generation).
    #[serde(default)]
    pub kind: MountKind,
    /// Scratch size limit, e.g. `256MiB` (required for `scratch`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_size: Option<String>,
    /// Whether the node cannot run without it (an unbound optional mount is simply absent).
    #[serde(default = "yes")]
    pub required: bool,
}

/// Mount access.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MountAccess {
    /// Read only.
    #[default]
    ReadOnly,
    /// Read and write.
    ReadWrite,
}

/// What provides a mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MountKind {
    /// A pipeline volume, bound at deployment.
    #[default]
    Volume,
    /// Fresh scratch space per generation, removed when it stops (bounded by `maxSize`).
    Scratch,
}

/// Parses a size like `256MiB`, `2GiB`, `512KiB` or a byte count.
pub fn parse_size(text: &str) -> Option<u64> {
    let t = text.trim();
    let (digits, unit) = t
        .find(|c: char| !c.is_ascii_digit())
        .map(|i| t.split_at(i))
        .unwrap_or((t, ""));
    let n: u64 = digits.parse().ok()?;
    let mul: u64 = match unit.trim() {
        "" | "B" => 1,
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => 1 << 30,
        _ => return None,
    };
    n.checked_mul(mul)
}

/// A pipeline volume (`spec.volumes[]`): what the deployment provides. A node never names one in
/// its contract; the pipeline binds the node's logical mounts to volumes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct VolumeDecl {
    /// Volume name, unique in the pipeline (`[a-z][a-z0-9-]*`).
    pub name: String,
    /// What it is.
    #[serde(rename = "type")]
    pub kind: VolumeKind,
    /// `shared`: the nodes that may mount it read-write (every other node mounts it read-only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub writers: Vec<String>,
    /// `bind`: an operator-approved host directory (absolute, no symlinks, not a system path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_path: Option<String>,
    /// `bind`: the most access any node gets (default `read-only`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<MountAccess>,
    /// `artifact`: a file in the pipeline package (relative path), pinned by `digest`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// `artifact`: `sha256:<hex>` the file must match; verified when imported, never trusted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    /// `artifact`: several files mounted together under their base names (an OpenVINO model is a
    /// `.xml` and a `.bin`), each pinned. Instead of `file` and `digest`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<PinnedFile>,
}

/// One file of a multi-file artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct PinnedFile {
    /// Relative path inside the pipeline package.
    pub file: String,
    /// `sha256:<hex>`.
    pub digest: String,
}

impl VolumeDecl {
    /// The pinned files of an `artifact`, whichever way they are written.
    pub fn pinned(&self) -> Vec<PinnedFile> {
        match (&self.file, &self.digest) {
            (Some(file), Some(digest)) => vec![PinnedFile {
                file: file.clone(),
                digest: digest.clone(),
            }],
            _ => self.files.clone(),
        }
    }
}

/// Volume types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VolumeKind {
    /// An MVF-managed directory, scoped to the pipeline, mounted by one node; retained until
    /// explicitly deleted (survives restarts, replacement and engine stops).
    Persistent,
    /// Like `persistent`, mounted by several nodes; only the listed `writers` may write.
    Shared,
    /// An existing host directory the operator approves.
    Bind,
    /// An immutable, digest-pinned file (model weights, calibration), always read-only.
    Artifact,
}

impl VolumeKind {
    /// Stable name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Persistent => "persistent",
            Self::Shared => "shared",
            Self::Bind => "bind",
            Self::Artifact => "artifact",
        }
    }
}

/// A node mount resolved against the deployment (what a backend provisions).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BoundMount {
    /// The contract's mount.
    pub mount: StorageMount,
    /// The volume it is bound to (`None` for scratch).
    pub volume: Option<VolumeDecl>,
    /// Effective access: the mount's, never more than the volume allows.
    pub access: MountAccess,
    /// Pipeline name: managed volumes are scoped to it.
    pub scope: String,
}

/// Host paths a `bind` volume may never be (or be inside, for the system directories). Checked on
/// the written path and again on its canonical form at provisioning.
pub fn host_path_issue(path: &str) -> Option<String> {
    let p = std::path::Path::new(path);
    if !p.is_absolute() {
        return Some(format!("`{path}` is not an absolute path"));
    }
    if p.components().any(|c| {
        matches!(
            c,
            std::path::Component::ParentDir | std::path::Component::CurDir
        )
    }) {
        return Some(format!("`{path}` is not normalized (`.` or `..`)"));
    }
    let lower = path.replace('\\', "/").to_ascii_lowercase();
    let lower = lower.trim_end_matches('/');
    #[cfg(windows)]
    let (exact, inside): (&[&str], &[&str]) = (
        &["c:", "c:/users"],
        &[
            "c:/windows",
            "c:/program files",
            "c:/program files (x86)",
            "c:/programdata/microsoft",
        ],
    );
    #[cfg(not(windows))]
    let (exact, inside): (&[&str], &[&str]) = (
        &[
            "", "/home", "/users", "/var", "/var/lib", "/opt", "/srv", "/mnt", "/media",
        ],
        &[
            "/proc",
            "/sys",
            "/dev",
            "/boot",
            "/etc",
            "/root",
            "/run",
            "/var/run",
            "/bin",
            "/sbin",
            "/lib",
            "/lib64",
            "/usr",
            "/var/lib/docker",
            "/var/lib/containerd",
            "/system",
            "/library",
            "/private/etc",
            "/private/var/run",
        ],
    );
    if exact.contains(&lower) {
        return Some(format!(
            "`{path}` would expose a whole system or users tree"
        ));
    }
    if let Some(r) = inside
        .iter()
        .find(|r| lower == **r || lower.starts_with(&format!("{r}/")))
    {
        return Some(format!("`{path}` is inside the system directory `{r}`"));
    }
    None
}

/// Paths a sandbox mount may not cover (the sandbox's own mounts and system directories).
pub const RESERVED_TARGETS: &[&str] = &[
    "/proc", "/sys", "/dev", "/mvf", "/tmp", "/etc", "/bin", "/sbin", "/lib", "/lib64", "/lib32",
    "/usr", "/boot", "/run", "/var/run",
];

/// Grants for sandboxed execution (`isolation.minimum: sandbox` or stronger). A backend that cannot
/// provide a requested grant is rejected; nothing outside the grants is reachable. Backends weaker
/// than `sandbox` do not restrict anything, so permissions do not apply to them.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Permissions {
    /// Network access: a mode (`none`, `loopback`, `host`) or restricted rules.
    #[serde(default)]
    pub network: NetworkPermission,
    /// Host device nodes made visible to the node.
    #[serde(default)]
    pub devices: Vec<DeviceGrant>,
    /// Container Device Interface devices (e.g. `nvidia.com/gpu=0`).
    #[serde(default)]
    pub cdi_devices: Vec<String>,
    /// Presentation access (windows, input). Unlike the other grants this applies to every
    /// backend: it is an allocation (a surface, an interactive session), not only a restriction.
    #[serde(default)]
    pub display: DisplayPermission,
}

/// How a node presents, if at all (#30). MVF manages presentation access and lifecycle; it never
/// draws the node's UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DisplayMode {
    /// No display dependency at all.
    #[default]
    None,
    /// The node's own toolkit (Qt, OpenCV, WPF, winit, ...) opens its own windows; needs an
    /// interactive user session. Input goes to the application's windows and is not mediated.
    Native,
    /// The node renders into shared-memory surfaces; a separate display host in the user session
    /// presents them and routes only the granted input back.
    ManagedSurface,
}

/// `permissions.display`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct DisplayPermission {
    /// Presentation profile.
    #[serde(default)]
    pub mode: DisplayMode,
    /// Whether the node cannot run without it. `false`: run headless (and say so) when the host
    /// cannot provide the mode.
    #[serde(default = "yes")]
    pub required: bool,
    /// Surfaces (windows) the node may present at once (managed surfaces, 1..=8).
    #[serde(default = "one_window")]
    pub max_windows: u32,
    /// Largest frame a surface accepts, in pixels (sizes the shared buffers).
    #[serde(default = "default_max_width")]
    pub max_width: u32,
    /// Largest frame height a surface accepts.
    #[serde(default = "default_max_height")]
    pub max_height: u32,
    /// Keyboard events from the node's windows are routed to it.
    #[serde(default)]
    pub keyboard: bool,
    /// Pointer and wheel events from the node's windows are routed to it.
    #[serde(default)]
    pub mouse: bool,
    /// Clipboard access. No backend grants it yet; asking for it is rejected, never ignored.
    #[serde(default)]
    pub clipboard: bool,
    /// The node may ask for a fullscreen window.
    #[serde(default)]
    pub fullscreen: bool,
}

fn yes() -> bool {
    true
}
fn one_window() -> u32 {
    1
}
fn default_max_width() -> u32 {
    1920
}
fn default_max_height() -> u32 {
    1080
}

impl Default for DisplayPermission {
    fn default() -> Self {
        Self {
            mode: DisplayMode::None,
            required: true,
            max_windows: 1,
            max_width: default_max_width(),
            max_height: default_max_height(),
            keyboard: false,
            mouse: false,
            clipboard: false,
            fullscreen: false,
        }
    }
}

/// `spec.presentation`: hints for the display host; the host decides the actual window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Presentation {
    /// Window title (defaults to the node id).
    #[serde(default)]
    pub title: Option<String>,
    /// Initial content width in logical pixels.
    #[serde(default)]
    pub width: Option<u32>,
    /// Initial content height in logical pixels.
    #[serde(default)]
    pub height: Option<u32>,
}

/// Network mode. Only a sandbox backend *enforces* a mode; trusted backends (in-process, worker)
/// share the host network whatever the contract says, which negotiation reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum NetworkPolicy {
    /// An empty network namespace: no interfaces besides a down loopback.
    #[default]
    None,
    /// Loopback only.
    Loopback,
    /// The host's network, unisolated (trusted workloads; never reported as sandboxed).
    Host,
    /// An isolated namespace with explicit inbound and outbound rules (default deny).
    Restricted,
}

/// `permissions.network`: a bare mode, or `{ mode: restricted, inbound, outbound }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum NetworkPermission {
    /// `none`, `loopback`, `host` (or `restricted` with no rules: deny everything).
    Mode(NetworkPolicy),
    /// Restricted networking with rules.
    Rules(NetworkRules),
}

impl Default for NetworkPermission {
    fn default() -> Self {
        NetworkPermission::Mode(NetworkPolicy::None)
    }
}

impl From<NetworkPolicy> for NetworkPermission {
    fn from(mode: NetworkPolicy) -> Self {
        NetworkPermission::Mode(mode)
    }
}

impl NetworkPermission {
    /// The mode.
    pub fn mode(&self) -> NetworkPolicy {
        match self {
            NetworkPermission::Mode(m) => *m,
            NetworkPermission::Rules(r) => r.mode,
        }
    }

    /// Inbound rules (empty unless restricted).
    pub fn inbound(&self) -> &[InboundRule] {
        match self {
            NetworkPermission::Rules(r) => &r.inbound,
            NetworkPermission::Mode(_) => &[],
        }
    }

    /// Outbound rules (`[]` = deny all new outbound connections).
    pub fn outbound(&self) -> &[OutboundRule] {
        match self {
            NetworkPermission::Rules(NetworkRules {
                outbound: Outbound::Allow(rules),
                ..
            }) => rules,
            _ => &[],
        }
    }
}

/// Restricted networking: default deny, explicit inbound listeners and outbound destinations.
/// Return traffic of a permitted session always flows (stateful), even when new outbound
/// connections are denied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct NetworkRules {
    /// Must be `restricted`.
    pub mode: NetworkPolicy,
    /// Listeners reachable from outside.
    #[serde(default)]
    pub inbound: Vec<InboundRule>,
    /// `deny` (default) or the destinations the node may open connections to.
    #[serde(default)]
    pub outbound: Outbound,
}

/// Transport protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Protocol {
    /// TCP.
    Tcp,
    /// UDP.
    Udp,
}

impl Protocol {
    /// `tcp` / `udp`.
    pub fn as_str(self) -> &'static str {
        match self {
            Protocol::Tcp => "tcp",
            Protocol::Udp => "udp",
        }
    }
}

/// A listener the node offers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct InboundRule {
    /// Protocol.
    pub protocol: Protocol,
    /// One port (inside the node)...
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// ...or a range `lo-hi` (e.g. passive FTP data ports).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port_range: Option<String>,
    /// Who may connect (CIDR); default anyone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// New outbound connections.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Outbound {
    /// `deny`.
    Deny(DenyKeyword),
    /// Allowed destinations.
    Allow(Vec<OutboundRule>),
}

impl Default for Outbound {
    fn default() -> Self {
        Outbound::Deny(DenyKeyword::Deny)
    }
}

/// The keyword `deny`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DenyKeyword {
    /// `deny`.
    Deny,
}

/// A destination the node may connect to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct OutboundRule {
    /// Protocol.
    pub protocol: Protocol,
    /// Destination (CIDR).
    pub destination: String,
    /// One port; absent = any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Or a range `lo-hi`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port_range: Option<String>,
}

/// An IP network (`192.168.1.10/32`, `10.0.0.0/8`, `fd00::/8`); a bare address is a single host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Cidr {
    /// Network address.
    pub addr: std::net::IpAddr,
    /// Prefix length.
    pub prefix: u8,
}

impl Cidr {
    /// Parses `addr[/prefix]`.
    pub fn parse(text: &str) -> Result<Self, String> {
        let (addr, prefix) = match text.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (text, None),
        };
        let addr: std::net::IpAddr = addr
            .trim()
            .parse()
            .map_err(|_| format!("`{text}` is not an IP address or CIDR"))?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            None => max,
            Some(p) => p
                .trim()
                .parse::<u8>()
                .ok()
                .filter(|p| *p <= max)
                .ok_or_else(|| format!("`{text}`: prefix must be 0..={max}"))?,
        };
        Ok(Self { addr, prefix })
    }

    /// `true` for IPv4.
    pub fn is_ipv4(&self) -> bool {
        self.addr.is_ipv4()
    }
}

impl std::fmt::Display for Cidr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

/// Parses `lo-hi` (inclusive, `lo <= hi`, at most 4096 ports).
pub fn parse_port_range(text: &str) -> Result<(u16, u16), String> {
    let (lo, hi) = text
        .split_once('-')
        .ok_or_else(|| format!("`{text}` is not a port range `lo-hi`"))?;
    let lo: u16 = lo
        .trim()
        .parse()
        .map_err(|_| format!("`{text}`: bad port"))?;
    let hi: u16 = hi
        .trim()
        .parse()
        .map_err(|_| format!("`{text}`: bad port"))?;
    if lo == 0 || lo > hi || hi - lo >= 4096 {
        return Err(format!(
            "`{text}`: need 1 <= lo <= hi and at most 4096 ports"
        ));
    }
    Ok((lo, hi))
}

/// Deployment-time network binding of one node instance (operator side, not part of the portable
/// contract): which host address and ports expose the node's inbound listeners, and the address
/// the node advertises to clients (e.g. in passive FTP replies).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct NetworkBinding {
    /// Host address the listeners are published on (default all: `0.0.0.0`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_ip: Option<String>,
    /// Host port per node port (default: the same port).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<PortBinding>,
    /// Address handed to the node as `MVF_ADVERTISE_IP`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub advertise: Option<String>,
}

/// One published port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct PortBinding {
    /// Protocol.
    pub protocol: Protocol,
    /// Port inside the node.
    pub port: u16,
    /// Port on the host.
    pub host_port: u16,
}

/// One device grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct DeviceGrant {
    /// Device path under `/dev/`.
    pub path: String,
    /// `r`, `w` or `rw`.
    #[serde(default = "default_rw")]
    pub access: DeviceAccess,
}

fn default_rw() -> DeviceAccess {
    DeviceAccess::Rw
}

/// Device access mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DeviceAccess {
    /// Read.
    R,
    /// Write.
    W,
    /// Read and write.
    Rw,
}

/// Input and output ports.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Ports {
    /// Input ports.
    #[serde(default)]
    pub inputs: Vec<Port>,
    /// Output ports.
    #[serde(default)]
    pub outputs: Vec<Port>,
}

/// One typed port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Port {
    /// Port name, unique per direction (`frame`, `ok`).
    pub name: String,
    /// Data or control channel — never interchangeable.
    pub channel: Channel,
    /// Payload type carried by the port.
    #[serde(rename = "type")]
    pub port_type: PortType,
    /// Inputs only: whether the node can run without this input connected.
    #[serde(default = "default_true")]
    pub required: bool,
}

fn default_true() -> bool {
    true
}

/// Edge channel. Data edges move payloads; control edges move flow decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Channel {
    /// Frames, tensors, results, metadata.
    Data,
    /// Branch/gate/trigger decisions.
    Control,
}

/// Payload types. The set is closed; `signal` is the only control type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PortType {
    /// An image frame in the data plane (typed descriptor + bytes).
    Frame,
    /// A numeric tensor in the data plane.
    Tensor,
    /// A label + measurement result.
    Classification,
    /// Structured JSON metadata.
    Json,
    /// A typed scalar value.
    Value,
    /// A boolean control decision.
    Signal,
}

impl PortType {
    /// The channel this type belongs to.
    pub fn channel(self) -> Channel {
        match self {
            PortType::Signal => Channel::Control,
            _ => Channel::Data,
        }
    }

    /// Stable lower-case name.
    pub fn as_str(self) -> &'static str {
        match self {
            PortType::Frame => "frame",
            PortType::Tensor => "tensor",
            PortType::Classification => "classification",
            PortType::Json => "json",
            PortType::Value => "value",
            PortType::Signal => "signal",
        }
    }
}

/// Execution backends known to the contract. Knowing a backend does not mean a host provides it;
/// availability comes from [`crate::BackendCapabilities`] at negotiation time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackendKind {
    /// Trusted native module compiled into the host (shares the engine failure domain).
    InProcess,
    /// Supervised local worker process speaking the MVF stdio protocol.
    Worker,
    /// OCI image executed by a daemonless OCI backend.
    Oci,
    /// WASM component in an embedded sandbox.
    Wasm,
    /// Direct accelerator compute artifact (e.g. a WGSL compute shader).
    Compute,
}

impl BackendKind {
    /// Stable lower-case name.
    pub fn as_str(self) -> &'static str {
        match self {
            BackendKind::InProcess => "in-process",
            BackendKind::Worker => "worker",
            BackendKind::Oci => "oci",
            BackendKind::Wasm => "wasm",
            BackendKind::Compute => "compute",
        }
    }
}

/// Which execution units a pipeline may use for its **application nodes**. Graph primitives (fork,
/// switch, loop, …) are engine infrastructure and are not application nodes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExecutionPolicy {
    /// Host processes, in-process builtins and compute kernels. The only way `mvf run` executes.
    #[default]
    Native,
    /// Every application node is an OCI container. Only `mvf bundle` and `mvf deploy` still take
    /// such pipelines, until native bundles replace them (#44, #45).
    Containers,
}

impl ExecutionPolicy {
    /// Stable name (`native`, `containers`).
    pub fn as_str(self) -> &'static str {
        match self {
            ExecutionPolicy::Native => "native",
            ExecutionPolicy::Containers => "containers",
        }
    }

    /// Why this policy refuses `contract` as an application node (`None` = allowed).
    pub fn violation(self, contract: &NodeContract) -> Option<String> {
        let refused: Vec<&str> = contract
            .spec
            .artifacts
            .iter()
            .map(Artifact::backend)
            .filter(|b| self.refuses(*b))
            .map(BackendKind::as_str)
            .collect();
        (!refused.is_empty()).then(|| match self {
            ExecutionPolicy::Native => format!(
                "`{}` declares a container (`oci`) artifact; MVF runs nodes as native processes. {CONTAINERS_REMOVED}",
                contract.metadata.id
            ),
            ExecutionPolicy::Containers => format!(
                "`{}` declares a native `{}` artifact; a `containers` pipeline runs application nodes only as OCI images",
                contract.metadata.id,
                refused.join("`, `")
            ),
        })
    }

    /// Whether this policy refuses artifacts of `backend`.
    pub fn refuses(self, backend: BackendKind) -> bool {
        match self {
            ExecutionPolicy::Native => backend == BackendKind::Oci,
            ExecutionPolicy::Containers => backend != BackendKind::Oci,
        }
    }
}

/// Where the last container runtime lives: said by every error about a container pipeline.
pub const CONTAINERS_REMOVED: &str =
    "The last container runtime is on the branch `archive/container-runtime` of the MVF repository";

/// An executable artifact for one backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "backend",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Artifact {
    /// A builtin compiled into the host.
    InProcess {
        /// Registered builtin name, e.g. `invert`.
        builtin: String,
        /// Targets this artifact can run on (default `[cpu]`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        targets: Option<Vec<Target>>,
    },
    /// A local worker process.
    Worker {
        /// Interpreter/launcher.
        runtime: WorkerRuntime,
        /// Entry script or executable, relative to the contract file.
        entry: String,
        /// MVF stdio protocol version (only `1` exists).
        protocol: u32,
        /// Targets this artifact can run on (default `[cpu]`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        targets: Option<Vec<Target>>,
    },
    /// An OCI image.
    Oci {
        /// Image reference (`name:tag`), informative.
        image: String,
        /// Content digest (`sha256:<64 hex>`), required for execution.
        digest: String,
        /// Arguments passed to the image's entrypoint, replacing its default command. One image
        /// can serve several nodes, so they share every byte on disk.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        /// Targets this artifact can run on (default `[cpu]`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        targets: Option<Vec<Target>>,
    },
    /// A WASM component.
    Wasm {
        /// Component file, relative to the contract file.
        module: String,
        /// Content digest (`sha256:<64 hex>`).
        digest: String,
    },
    /// A direct accelerator compute artifact.
    Compute {
        /// Compute API.
        api: ComputeApi,
        /// Kernel/shader file, relative to the contract file, or a registered kernel name.
        kernel: String,
        /// Entry point inside the kernel source.
        entry_point: String,
    },
}

impl Artifact {
    /// The backend that can execute this artifact.
    pub fn backend(&self) -> BackendKind {
        match self {
            Artifact::InProcess { .. } => BackendKind::InProcess,
            Artifact::Worker { .. } => BackendKind::Worker,
            Artifact::Oci { .. } => BackendKind::Oci,
            Artifact::Wasm { .. } => BackendKind::Wasm,
            Artifact::Compute { .. } => BackendKind::Compute,
        }
    }

    /// Targets the artifact can run on. A compute artifact is GPU-only; everything else defaults to
    /// CPU. The negotiation never translates an artifact to a target it did not declare.
    pub fn targets(&self) -> Vec<Target> {
        match self {
            Artifact::InProcess { targets, .. }
            | Artifact::Worker { targets, .. }
            | Artifact::Oci { targets, .. } => targets.clone().unwrap_or_else(|| vec![Target::Cpu]),
            Artifact::Wasm { .. } => vec![Target::Cpu],
            Artifact::Compute { .. } => vec![Target::Gpu],
        }
    }
}

/// Worker launchers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkerRuntime {
    /// A Python script using the MVF Python SDK.
    Python,
    /// A Python file with one `@node` function, served by `mvf_sdk.host`.
    PythonNode,
    /// A native executable (e.g. built with the C++ SDK).
    Executable,
}

/// Compute APIs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ComputeApi {
    /// WebGPU (wgpu) compute with WGSL kernels — Metal/Vulkan/DX12 underneath.
    Wgpu,
}

/// Hardware targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Target {
    /// General purpose CPU.
    Cpu,
    /// A GPU device.
    Gpu,
}

/// Backend selection and placement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Execution {
    /// `auto` or one specific backend.
    #[serde(default)]
    pub backend: BackendPreference,
    /// Preferred target and what to do when it is unavailable.
    #[serde(default)]
    pub placement: Placement,
    /// How many instances of this node the pipelined executor may run side by side. Above 1 the
    /// author asserts the node keeps no state across frames (the .NET `maxParallelism`). Default 1.
    #[serde(default = "one_instance")]
    pub max_parallelism: u32,
}

fn one_instance() -> u32 {
    1
}

impl Default for Execution {
    fn default() -> Self {
        Self {
            backend: BackendPreference::Auto,
            placement: Placement::default(),
            max_parallelism: 1,
        }
    }
}

/// `auto` lets negotiation pick among declared artifacts in order; a named backend pins it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BackendPreference {
    /// Pick the first artifact whose backend satisfies every requirement.
    #[default]
    Auto,
    /// Pin [`BackendKind::InProcess`].
    InProcess,
    /// Pin [`BackendKind::Worker`].
    Worker,
    /// Pin [`BackendKind::Oci`].
    Oci,
    /// Pin [`BackendKind::Wasm`].
    Wasm,
    /// Pin [`BackendKind::Compute`].
    Compute,
}

impl BackendPreference {
    /// The pinned backend, if any.
    pub fn pinned(self) -> Option<BackendKind> {
        match self {
            BackendPreference::Auto => None,
            BackendPreference::InProcess => Some(BackendKind::InProcess),
            BackendPreference::Worker => Some(BackendKind::Worker),
            BackendPreference::Oci => Some(BackendKind::Oci),
            BackendPreference::Wasm => Some(BackendKind::Wasm),
            BackendPreference::Compute => Some(BackendKind::Compute),
        }
    }
}

/// Target placement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Placement {
    /// Preferred target.
    #[serde(default = "default_cpu")]
    pub target: Target,
    /// What happens when the preferred target cannot be satisfied.
    #[serde(default)]
    pub fallback: Fallback,
}

impl Default for Placement {
    fn default() -> Self {
        Self {
            target: Target::Cpu,
            fallback: Fallback::Deny,
        }
    }
}

fn default_cpu() -> Target {
    Target::Cpu
}

/// Placement fallback policy. The default is `deny`: never silently weaken placement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Fallback {
    /// Reject the node when the preferred target is unavailable.
    #[default]
    Deny,
    /// Fall back to a CPU artifact, reported as a placement note.
    Cpu,
}

/// Minimum isolation. Replaces the ambiguous `isolation.required: true` boolean.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Isolation {
    /// Weakest acceptable isolation level.
    #[serde(default)]
    pub minimum: IsolationLevel,
    /// Sandbox syscall filter: `denylist` (default; blocks known-dangerous syscalls) or
    /// `allowlist` (default deny; only the syscalls an unprivileged container needs). Needs
    /// `minimum: sandbox`.
    #[serde(default)]
    pub syscalls: SyscallPolicy,
    /// `required`: run only under a Linux security module profile (AppArmor or SELinux) the host
    /// provides; fails closed where none is available. Needs `minimum: sandbox`.
    #[serde(default)]
    pub lsm: LsmRequirement,
}

/// Seccomp policy of a sandboxed node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SyscallPolicy {
    /// Allow everything except a list of dangerous syscalls.
    #[default]
    Denylist,
    /// Deny everything except an allowlist (Docker's default profile, minus the denylist).
    Allowlist,
}

/// Whether a Linux security module profile is required.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LsmRequirement {
    /// Use one when the host configures it.
    #[default]
    Optional,
    /// Refuse to run without one.
    Required,
}

/// Ordered isolation levels. Each level states what it does **and does not** guarantee.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum IsolationLevel {
    /// Trusted, in the engine process: shares the engine's failure and security domain.
    #[default]
    None,
    /// Separate OS process: a crash is contained, but this is **not** a security boundary.
    Process,
    /// Enforced security sandbox (WASM sandbox, namespaces/cgroups/seccomp, AppContainer).
    Sandbox,
    /// Hardware virtualisation boundary.
    Vm,
}

impl IsolationLevel {
    /// Stable lower-case name.
    pub fn as_str(self) -> &'static str {
        match self {
            IsolationLevel::None => "none",
            IsolationLevel::Process => "process",
            IsolationLevel::Sandbox => "sandbox",
            IsolationLevel::Vm => "vm",
        }
    }
}

/// Memory domain and zero-copy requirement.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Memory {
    /// Where the node's payload buffers live.
    #[serde(default)]
    pub domain: MemoryDomain,
    /// Whether payload hand-off must avoid copies.
    #[serde(default)]
    pub zero_copy: ZeroCopy,
    /// `shared`: the engine-wide arena (zero-copy between workers, but every worker can read and
    /// write every slot). `private`: an arena only this node's process maps; inputs from elsewhere
    /// are copied in (one counted copy), so no other node's payload is ever visible to it.
    #[serde(default)]
    pub arena: ArenaSharing,
}

/// Which shared-memory arena an out-of-process node maps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ArenaSharing {
    /// The engine-wide arena.
    #[default]
    Shared,
    /// An arena of its own.
    Private,
}

/// Memory domains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MemoryDomain {
    /// Host memory (shared-memory arena for cross-process hand-off).
    #[default]
    Host,
    /// Device-resident memory (GPU buffers) on the node's device.
    Device,
}

/// Zero-copy requirement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ZeroCopy {
    /// Hand-off must not copy; negotiation fails if the backend cannot guarantee it.
    Required,
    /// Use zero copy when available; a copying path is reported as a placement note.
    #[default]
    Preferred,
    /// Copying is acceptable.
    Disabled,
}

/// Lifecycle contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Lifecycle {
    /// When the node is activated.
    #[serde(default)]
    pub activation: Activation,
    /// Upper bound for activation + readiness, in milliseconds.
    #[serde(default = "default_readiness_ms")]
    pub readiness_timeout_ms: u64,
    /// Upper bound for a graceful drain/stop, in milliseconds.
    #[serde(default = "default_drain_ms")]
    pub drain_timeout_ms: u64,
    /// Upper bound for one execution, in milliseconds (`0` = no deadline).
    #[serde(default)]
    pub execute_timeout_ms: u64,
    /// Live replacement support.
    #[serde(default)]
    pub replacement: Replacement,
    /// Versioned state contract, required for stateful replacement.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<StateContract>,
}

impl Default for Lifecycle {
    fn default() -> Self {
        Self {
            activation: Activation::Resident,
            readiness_timeout_ms: default_readiness_ms(),
            drain_timeout_ms: default_drain_ms(),
            execute_timeout_ms: 0,
            replacement: Replacement::Unsupported,
            state: None,
        }
    }
}

fn default_readiness_ms() -> u64 {
    30_000
}

fn default_drain_ms() -> u64 {
    5_000
}

/// Activation profile (MVF lifecycle defaults: sources, PLC and models are resident).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Activation {
    /// Activated once and kept warm.
    #[default]
    Resident,
    /// Activated when first needed.
    OnDemand,
}

/// What kind of live replacement the node supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Replacement {
    /// The node cannot be replaced without a graph restart.
    #[default]
    Unsupported,
    /// The node keeps no state across cycles; a new generation starts empty.
    Stateless,
    /// The node exports/imports versioned state (see [`StateContract`]).
    Stateful,
}

/// Versioned state contract for stateful replacement and recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct StateContract {
    /// Schema version this implementation exports.
    pub schema_version: u32,
    /// Older schema versions this implementation can import (migrate from).
    #[serde(default)]
    pub migrates_from: Vec<u32>,
}

/// Resource budget and how strictly it must be enforced.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Resources {
    /// Memory limit in MiB.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_mib: Option<u64>,
    /// CPU limit in millicores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_millis: Option<u64>,
    /// Maximum number of processes/threads (pids limit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pids: Option<u64>,
    /// Whether limits must be enforced by the backend or are advisory.
    #[serde(default)]
    pub enforcement: Enforcement,
}

/// Resource enforcement policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Enforcement {
    /// Limits are advisory; a backend that cannot enforce them is still acceptable (noted).
    #[default]
    BestEffort,
    /// Reject any backend that cannot enforce every declared limit.
    Required,
}
