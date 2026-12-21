//! `mvf bundle …`: one offline file with everything a pipeline needs on another machine — the
//! pipeline, its pinned contracts and artifact files, and every image.
//!
//! The file is a tar that is also a valid OCI image layout (`oci-layout`, `index.json`,
//! `blobs/sha256`), so ordinary OCI tools can read its images. Layers shared by several images are
//! stored once. Every blob is verified against its digest when it is written and again when it is
//! installed; package files are pinned by the bundle's own manifest.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Subcommand;
use mvf_contract::{Artifact, VolumeKind, validate::is_safe_relative_path};
use mvf_graph::{ExecutionPolicy, PipelineDocument};
use mvf_oci::{ContentStore, Descriptor, Digest, ImageRecord, Platform};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::PipelineArgs;

/// The bundle's own manifest inside the tar.
const MANIFEST: &str = "mvf-bundle.json";
const PACKAGE: &str = "package/";
const MAX_PACKAGE_FILE: u64 = 4 << 30;

#[derive(Debug, Subcommand)]
pub enum BundleCommand {
    /// Pack a container-only pipeline with its contracts, artifact files and images.
    Create {
        #[command(flatten)]
        args: PipelineArgs,
        /// Output file.
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Show what a bundle holds.
    Inspect {
        /// Bundle file.
        bundle: PathBuf,
    },
}

/// What a bundle declares about itself.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Manifest {
    pub format: u32,
    pub pipeline: String,
    pub created_by: String,
    /// Package files: relative path -> `sha256:…`.
    pub files: BTreeMap<String, String>,
    pub images: Vec<ImageRecord>,
}

/// A pipeline resolved into self-contained files.
#[derive(Debug)]
pub struct Package {
    pub name: String,
    /// Generated files (pipeline, contracts).
    pub files: BTreeMap<String, Vec<u8>>,
    /// Files copied from the source package (pinned artifacts).
    pub copies: BTreeMap<String, PathBuf>,
    pub images: Vec<ImageRecord>,
}

/// Resolves `args` into a package: module references become contract files, and every image is
/// looked up in the store.
pub fn package(args: &PipelineArgs, store: &ContentStore) -> Result<Package, String> {
    let text = std::fs::read_to_string(&args.pipeline)
        .map_err(|e| format!("{}: {e}", args.pipeline.display()))?;
    let mut doc: PipelineDocument = mvf_graph::parse_document(&text).map_err(|e| e.to_string())?;
    super::policy_gate(doc.spec.execution.policy, ExecutionPolicy::Containers)?;
    let graph =
        mvf_graph::build_from_document(&doc, &super::resolver(args)).map_err(|e| e.to_string())?;
    let base = args
        .pipeline
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut files = BTreeMap::new();
    let mut copies = BTreeMap::new();
    let mut images: BTreeMap<String, ImageRecord> = BTreeMap::new();
    let records = store.records().map_err(|e| e.to_string())?;
    for (node, resolved) in doc.spec.nodes.iter_mut().zip(&graph.nodes) {
        if node.primitive.is_some() {
            continue;
        }
        for a in &resolved.contract.spec.artifacts {
            if let Artifact::Oci { image, digest, .. } = a {
                let r = records
                    .iter()
                    .find(|r| r.manifest.digest.as_str() == digest)
                    .ok_or_else(|| {
                        format!(
                            "node `{}`: image {image} ({digest}) is not in the store",
                            node.id
                        )
                    })?;
                images.insert(digest.clone(), r.clone());
            }
        }
        let file = format!("contracts/{}.yaml", node.id);
        files.insert(
            file.clone(),
            mvf_container::package::contract_text(&resolved.contract).into_bytes(),
        );
        node.module = None;
        node.contract = Some(file);
    }
    for v in &doc.spec.volumes {
        if v.kind != VolumeKind::Artifact {
            continue;
        }
        for f in v.pinned() {
            if !is_safe_relative_path(&f.file) {
                return Err(format!(
                    "artifact `{}`: `{}` leaves the package",
                    v.name, f.file
                ));
            }
            copies.insert(f.file.clone(), base.join(&f.file));
        }
    }
    let pipeline = serde_json::to_vec_pretty(&doc).map_err(|e| e.to_string())?;
    files.insert("pipeline.yaml".into(), pipeline);
    Ok(Package {
        name: doc.metadata.name.clone(),
        files,
        copies,
        images: images.into_values().collect(),
    })
}

fn descriptors(r: &ImageRecord) -> impl Iterator<Item = &Descriptor> {
    std::iter::once(&r.manifest)
        .chain(std::iter::once(&r.config))
        .chain(r.layers.iter())
}

fn append(b: &mut tar::Builder<std::fs::File>, name: &str, bytes: &[u8]) -> Result<(), String> {
    let mut h = tar::Header::new_gnu();
    h.set_size(bytes.len() as u64);
    h.set_mode(0o644);
    h.set_cksum();
    b.append_data(&mut h, name, bytes)
        .map_err(|e| format!("{name}: {e}"))
}

fn create(args: &PipelineArgs, output: &Path) -> Result<String, String> {
    let store = ContentStore::open(super::image::default_store()).map_err(|e| e.to_string())?;
    let p = package(args, &store)?;
    let mut files: BTreeMap<String, String> = BTreeMap::new();
    for (name, bytes) in &p.files {
        files.insert(name.clone(), Digest::of(bytes).to_string());
    }
    let mut copied = BTreeMap::new();
    for (name, path) in &p.copies {
        let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        files.insert(name.clone(), Digest::of(&bytes).to_string());
        copied.insert(name, bytes);
    }
    let manifest = Manifest {
        format: 1,
        pipeline: p.name.clone(),
        created_by: format!("mvf {}", env!("CARGO_PKG_VERSION")),
        files,
        images: p.images.clone(),
    };
    let tmp = output.with_extension("part");
    let file = std::fs::File::create(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    let mut b = tar::Builder::new(file);
    append(
        &mut b,
        MANIFEST,
        &serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?,
    )?;
    append(&mut b, "oci-layout", br#"{"imageLayoutVersion":"1.0.0"}"#)?;
    let index = json!({
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": p.images.iter().map(|r| json!({
            "mediaType": r.manifest.media_type, "digest": r.manifest.digest, "size": r.manifest.size,
            "platform": { "os": r.platform.os, "architecture": r.platform.architecture },
            "annotations": { "org.opencontainers.image.ref.name": r.name },
        })).collect::<Vec<_>>(),
    });
    append(&mut b, "index.json", index.to_string().as_bytes())?;
    for (name, bytes) in &p.files {
        append(&mut b, &format!("{PACKAGE}{name}"), bytes)?;
    }
    for (name, bytes) in &copied {
        append(&mut b, &format!("{PACKAGE}{name}"), bytes)?;
    }
    let mut written = BTreeSet::new();
    let (mut unique, mut total) = (0u64, 0u64);
    for d in p.images.iter().flat_map(descriptors) {
        total += d.size;
        if !written.insert(d.digest.hex().to_string()) {
            continue;
        }
        unique += d.size;
        store.verify_blob(&d.digest).map_err(|e| e.to_string())?;
        let mut blob = store.open_blob(&d.digest).map_err(|e| e.to_string())?;
        b.append_file(format!("blobs/sha256/{}", d.digest.hex()), &mut blob)
            .map_err(|e| format!("blob {}: {e}", d.digest))?;
    }
    b.into_inner()
        .and_then(|f| f.sync_all())
        .map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, output).map_err(|e| format!("{}: {e}", output.display()))?;
    Ok(format!(
        "{}: pipeline `{}`, {} image(s), {:.1} MiB of layers stored once ({:.1} MiB if every image carried its own)",
        output.display(),
        p.name,
        p.images.len(),
        unique as f64 / 1048576.0,
        total as f64 / 1048576.0
    ))
}

/// Reads the bundle manifest (always the first entry).
pub fn manifest(bundle: &Path) -> Result<Manifest, String> {
    let fail = |e: String| format!("{}: {e}", bundle.display());
    let file = std::fs::File::open(bundle).map_err(|e| fail(e.to_string()))?;
    let mut archive = tar::Archive::new(file);
    let entry = archive
        .entries()
        .map_err(|e| fail(e.to_string()))?
        .next()
        .ok_or_else(|| fail("empty".into()))?
        .map_err(|e| fail(e.to_string()))?;
    if entry.path().map_err(|e| fail(e.to_string()))?.as_ref() != Path::new(MANIFEST) {
        return Err(fail("not an MVF bundle (no manifest)".into()));
    }
    let mut text = String::new();
    entry
        .take(16 << 20)
        .read_to_string(&mut text)
        .map_err(|e| fail(e.to_string()))?;
    let m: Manifest = serde_json::from_str(&text).map_err(|e| fail(e.to_string()))?;
    if m.format != 1 {
        return Err(fail(format!("unsupported bundle format {}", m.format)));
    }
    Ok(m)
}

/// Installs a bundle: images into `store` (each blob verified by digest), package files into `dest`
/// (each verified against the manifest). Nothing outside those two places is written, and entries
/// the manifest does not name are refused.
pub fn install(bundle: &Path, store: &ContentStore, dest: &Path) -> Result<Manifest, String> {
    let m = manifest(bundle)?;
    let host = Platform::host_linux();
    for r in &m.images {
        if !host.accepts(&r.platform) {
            return Err(format!(
                "image {} is for {}, this host runs {host}",
                r.name, r.platform
            ));
        }
    }
    let blobs: BTreeMap<String, &Descriptor> = m
        .images
        .iter()
        .flat_map(descriptors)
        .map(|d| (d.digest.hex().to_string(), d))
        .collect();
    let file = std::fs::File::open(bundle).map_err(|e| e.to_string())?;
    let mut archive = tar::Archive::new(file);
    let mut seen = BTreeSet::new();
    for entry in archive.entries().map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry
            .path()
            .map_err(|e| e.to_string())?
            .to_string_lossy()
            .to_string();
        if matches!(path.as_str(), MANIFEST | "oci-layout" | "index.json") {
            continue;
        }
        if let Some(hex) = path.strip_prefix("blobs/sha256/") {
            let d = blobs
                .get(hex)
                .ok_or_else(|| format!("bundle holds an undeclared blob `{hex}`"))?;
            if !store.has(&d.digest) {
                store
                    .put_verified(&d.digest, Some(d.size), entry)
                    .map_err(|e| e.to_string())?;
            }
            continue;
        }
        let name = path
            .strip_prefix(PACKAGE)
            .filter(|n| is_safe_relative_path(n))
            .ok_or_else(|| format!("bundle holds an unexpected entry `{path}`"))?;
        let want = m
            .files
            .get(name)
            .ok_or_else(|| format!("bundle holds an undeclared file `{name}`"))?;
        let mut bytes = Vec::new();
        entry
            .take(MAX_PACKAGE_FILE)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        let got = Digest::of(&bytes).to_string();
        if &got != want {
            return Err(format!("`{name}` is {got}, the bundle declares {want}"));
        }
        write_file(dest, name, &bytes)?;
        seen.insert(name.to_string());
    }
    if let Some(missing) = m.files.keys().find(|f| !seen.contains(*f)) {
        return Err(format!(
            "the bundle declares `{missing}` but does not hold it"
        ));
    }
    for r in &m.images {
        if let Some(d) = descriptors(r).find(|d| !store.has(&d.digest)) {
            return Err(format!("image {}: blob {} is missing", r.name, d.digest));
        }
        store.save_record(r).map_err(|e| e.to_string())?;
    }
    Ok(m)
}

/// Writes `bytes` to `dest/name`, creating directories.
pub fn write_file(dest: &Path, name: &str, bytes: &[u8]) -> Result<(), String> {
    let path = dest.join(name);
    path.parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&path, bytes))
        .map_err(|e| format!("{}: {e}", path.display()))
}

pub fn run(command: BundleCommand) -> ExitCode {
    let result = match command {
        BundleCommand::Create { args, output } => create(&args, &output),
        BundleCommand::Inspect { bundle } => manifest(&bundle)
            .and_then(|m| serde_json::to_string_pretty(&m).map_err(|e| e.to_string())),
    };
    match result {
        Ok(t) => {
            println!("{t}");
            ExitCode::SUCCESS
        }
        Err(e) => super::fail(1, e),
    }
}
