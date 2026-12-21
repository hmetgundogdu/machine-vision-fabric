//! `mvf module …`: publish a module — its contract plus the OCI image that implements it — into the
//! local catalog, where pipelines refer to it as `module: <id>@<version>`.
//!
//! The developer owns the image: any OCI builder makes it, and nothing here builds, installs or
//! runs language tooling. Publishing pins the image digest, so `<id>@<version>` always means the
//! same bytes.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::Subcommand;
use mvf_contract::NodeContract;
use mvf_engine::{
    BackendRegistry, CancellationToken, HostResolver, HostServices, InstantiateRequest,
    LifecycleContext, Logs,
};
use mvf_graph::ExecutionPolicy;
use mvf_oci::{ContentStore, Platform};
use serde_json::{Value, json};

#[derive(Debug, Subcommand)]
pub enum ModuleCommand {
    /// Publish `<dir>/module.yaml` (a node contract; its `oci` artifact needs no digest) with its
    /// image. A published version is immutable.
    Publish {
        /// Module directory, or the contract file itself.
        module: PathBuf,
        /// The image: an OCI/Docker archive or layout to import, or a name already in the store.
        /// Default: the image the contract names, from the store.
        #[arg(long)]
        image: Option<String>,
        /// Replace an existing `<id>@<version>` that differs (development only).
        #[arg(long)]
        replace: bool,
    },
    /// Published modules.
    Ls,
    /// Start a published module's container, complete the protocol handshake, check it against the
    /// contract and stop it.
    Check {
        /// `id` or `id@version`.
        module: String,
        /// Node config, as a JSON object.
        #[arg(long)]
        config: Option<String>,
    },
    /// Remove one published version (its image stays until `mvf image rm` and `gc`).
    Rm {
        /// `id@version`.
        module: String,
    },
}

/// The catalog next to the image store (`MVF_CATALOG` overrides).
pub fn default_catalog() -> PathBuf {
    std::env::var_os("MVF_CATALOG").map_or_else(
        || {
            super::image::default_store()
                .parent()
                .unwrap_or(Path::new("."))
                .join("catalog")
        },
        PathBuf::from,
    )
}

/// Imports `path` when it is an archive or layout; otherwise looks `image` up in the store.
fn image_record(
    store: &ContentStore,
    image: &str,
    name: &str,
) -> Result<mvf_oci::ImageRecord, String> {
    if Path::new(image).exists() {
        return mvf_oci::import(store, Path::new(image), &Platform::host_linux(), Some(name))
            .map_err(|e| format!("import {image}: {e}"));
    }
    store.record(image).map_err(|e| {
        format!("{e}: `{image}` is neither a file nor an image in the store (`mvf image ls`)")
    })
}

/// The contract with its image pinned.
pub fn pin(
    store: &ContentStore,
    file: &Path,
    image: Option<&str>,
) -> Result<(NodeContract, mvf_oci::ImageRecord), String> {
    let text = std::fs::read_to_string(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let mut doc: Value =
        mvf_contract::yaml::from_str(&text, &mvf_contract::yaml::YamlLimits::default())
            .map_err(|e| format!("{}: {e}", file.display()))?;
    let id = doc["metadata"]["id"]
        .as_str()
        .unwrap_or("module")
        .to_string();
    let version = doc["metadata"]["version"]
        .as_str()
        .unwrap_or("0")
        .to_string();
    let spec = doc["spec"]
        .as_object_mut()
        .ok_or("the contract has no `spec`")?;
    let artifacts = spec
        .entry("artifacts")
        .or_insert_with(|| json!([{ "backend": "oci" }]));
    let list = artifacts
        .as_array_mut()
        .ok_or("`artifacts` is not a list")?;
    if list.iter().any(|a| a["backend"] != "oci") {
        return Err("only `oci` artifacts can be published: containers are the one production execution unit".into());
    }
    let named = list
        .iter()
        .find_map(|a| a["image"].as_str())
        .map_or_else(|| format!("{id}:{version}"), str::to_string);
    let record = image_record(store, image.unwrap_or(&named), &named)?;
    for a in list {
        a["image"] = json!(record.name);
        a["digest"] = json!(record.manifest.digest.as_str());
    }
    let isolation = spec.entry("isolation").or_insert_with(|| json!({}));
    if isolation["minimum"].is_null() {
        isolation["minimum"] = json!("sandbox");
    }
    spec.entry("execution").or_insert_with(|| json!({}))["backend"] = json!("oci");
    let contract = mvf_contract::parse_contract(&doc.to_string())
        .map_err(|e| format!("{}: {e}", file.display()))?;
    Ok((contract, record))
}

fn publish(
    store: &ContentStore,
    module: &Path,
    image: Option<&str>,
    replace: bool,
) -> Result<String, String> {
    let file = if module.is_dir() {
        module.join("module.yaml")
    } else {
        module.to_path_buf()
    };
    let (contract, record) = pin(store, &file, image)?;
    let text = mvf_container::package::contract_text(&contract);
    let dir = default_catalog()
        .join(&contract.metadata.id)
        .join(&contract.metadata.version);
    let out = dir.join("node.yaml");
    let label = format!("{}@{}", contract.metadata.id, contract.metadata.version);
    match std::fs::read_to_string(&out) {
        Ok(existing) if existing == text => {
            return Ok(format!(
                "{label} already published ({})",
                record.manifest.digest
            ));
        }
        Ok(_) if !replace => {
            return Err(format!(
                "{label} is already published with different content; versions are immutable — publish a new version (or pass --replace while developing)"
            ));
        }
        _ => {}
    }
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let tmp = dir.join(".node.yaml.tmp");
    std::fs::write(&tmp, &text)
        .and_then(|()| std::fs::rename(&tmp, &out))
        .map_err(|e| format!("{}: {e}", out.display()))?;
    Ok(format!(
        "published {label}\n  image    {} ({})\n  digest   {}\n  contract {}",
        record.name,
        record.platform,
        record.manifest.digest,
        out.display()
    ))
}

fn check(backends: &BackendRegistry, module: &str, config: Option<&str>) -> Result<String, String> {
    use mvf_graph::ContractResolver;
    let resolver = HostResolver::new(".").with_catalog(default_catalog());
    let (path, contract) = resolver.module(module).map_err(|e| e.to_string())?;
    let config = match config {
        Some(c) => serde_json::from_str(c).map_err(|e| format!("--config: {e}"))?,
        None => serde_json::Map::new(),
    };
    let services = HostServices {
        logs: Logs::streaming(|e| eprintln!("[{} {}] {}", e.node, e.level, e.message)),
        ..HostServices::default()
    };
    // Mounts need a pipeline's volumes; a check gives the node scratch space only.
    let origin = mvf_graph::ContractOrigin::File(path);
    let t0 = Instant::now();
    let (mut handle, backend) = backends
        .under(ExecutionPolicy::Containers)
        .instantiate(&InstantiateRequest {
            node_id: "check",
            contract: &contract,
            origin: &origin,
            config: &config,
            generation: 1,
            services: &services,
            network: None,
            storage: &[],
            target: mvf_contract::Target::Cpu,
        })
        .map_err(|e| e.to_string())?;
    let cancel = CancellationToken::new();
    let ctx = |ms: u64| LifecycleContext {
        node_id: "check",
        generation: 1,
        budget: Duration::from_millis(ms),
        cancel: &cancel,
    };
    let started = handle.start(&ctx(contract.spec.lifecycle.readiness_timeout_ms));
    let ready = t0.elapsed();
    handle.stop(&ctx(contract.spec.lifecycle.drain_timeout_ms));
    started.map_err(|e| e.to_string())?;
    Ok(format!(
        "{}@{}: OK — backend={} ready in {:.0} ms",
        contract.metadata.id,
        contract.metadata.version,
        backend.as_str(),
        ready.as_secs_f64() * 1e3
    ))
}

pub fn run(backends: impl FnOnce() -> BackendRegistry, command: ModuleCommand) -> ExitCode {
    let store = match ContentStore::open(super::image::default_store()) {
        Ok(s) => s,
        Err(e) => return super::fail(2, e),
    };
    let result = match command {
        ModuleCommand::Publish {
            module,
            image,
            replace,
        } => publish(&store, &module, image.as_deref(), replace),
        ModuleCommand::Ls => {
            let catalog = default_catalog();
            let mut ids: Vec<String> = std::fs::read_dir(&catalog)
                .map(|e| {
                    e.flatten()
                        .map(|d| d.file_name().to_string_lossy().to_string())
                        .collect()
                })
                .unwrap_or_default();
            ids.sort();
            let mut lines = Vec::new();
            for id in ids {
                for v in HostResolver::published(&catalog, &id) {
                    let image =
                        std::fs::read_to_string(catalog.join(&id).join(&v).join("node.yaml"))
                            .ok()
                            .and_then(|t| mvf_contract::parse_contract(&t).ok())
                            .and_then(|c| match c.spec.artifacts.first() {
                                Some(mvf_contract::Artifact::Oci { image, digest, .. }) => {
                                    Some(format!("{image} {}", &digest[..19]))
                                }
                                _ => None,
                            })
                            .unwrap_or_else(|| "?".into());
                    lines.push(format!("{:<44} {image}", format!("{id}@{v}")));
                }
            }
            Ok(lines.join("\n"))
        }
        ModuleCommand::Check { module, config } => check(&backends(), &module, config.as_deref()),
        ModuleCommand::Rm { module } => match module.split_once('@') {
            Some((id, version))
                if mvf_contract::validate::is_valid_id(id)
                    && HostResolver::published(&default_catalog(), id)
                        .iter()
                        .any(|v| v == version) =>
            {
                std::fs::remove_dir_all(default_catalog().join(id).join(version))
                    .map(|()| format!("removed {module}"))
                    .map_err(|e| e.to_string())
            }
            _ => Err(format!("`{module}` is not a published `id@version`")),
        },
    };
    match result {
        Ok(text) => {
            if !text.is_empty() {
                println!("{text}");
            }
            ExitCode::SUCCESS
        }
        Err(e) => super::fail(1, e),
    }
}
