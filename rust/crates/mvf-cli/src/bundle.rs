//! `mvf bundle`: one file per OS and architecture with everything a line needs.
//!
//! A bundle is a gzip tar. Its first entry, `bundle.json`, lists every other file with its
//! SHA-256; the rest is the project itself, the pinned Python and each node's installed packages in
//! the layout `mvf run` already uses. Site config is not part of it.
//!
//! An update can travel without the files the PC already has: the same manifest, so the same
//! signature, and only the other files. The PC takes the rest from its installed versions.

use std::collections::{BTreeMap, HashSet};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Subcommand};
use flate2::Compression;
use flate2::read::GzDecoder;
use flate2::write::GzEncoder;
use mvf_storage::Digest;
use serde::{Deserialize, Serialize};

use super::project;

/// The manifest's name inside the archive.
pub const MANIFEST: &str = "bundle.json";
const FORMAT: u32 = 1;
/// Said of a file a bundle left out that is not, or no longer as it was, on this PC. The sender
/// then sends the whole bundle.
pub const GONE: &str = "missing and not in the installed versions";
/// Most digests a PC names: what fits in one request or reply. A file not named is sent again.
pub const MOST_DIGESTS: usize = 100_000;
/// A larger manifest is not read: it comes before anything can be checked.
const MAX_MANIFEST: u64 = 64 << 20;
/// The largest bundle taken over the network.
pub const MAX_BUNDLE: u64 = 8 << 30;
/// The largest single file of a bundle: each is held in memory while it is checked.
const MAX_FILE: u64 = 4 << 30;
/// The most a bundle may unpack to, so that a small one cannot fill the disk.
const MAX_UNPACKED: u64 = 16 << 30;

/// What a bundle says about itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
    pub format: u32,
    pub id: String,
    pub version: String,
    /// `win`, `linux` or `osx`.
    pub os: String,
    /// `x64` or `arm64`.
    pub arch: String,
    /// The `mvf` that made it.
    pub mvf: String,
    /// What the host must have, as written by the project (`requires` in mvf.yaml), and the oldest
    /// system the platform build runs on.
    pub requires: BTreeMap<String, String>,
    /// A node is ready when it answers; the longest the whole line may take, in seconds.
    pub ready_seconds: u64,
    /// Entry point of every node, relative to the project.
    pub nodes: BTreeMap<String, String>,
    /// Path -> SHA-256.
    pub files: BTreeMap<String, String>,
}

/// This host, as bundles name it.
pub fn platform() -> (&'static str, &'static str) {
    let os = if cfg!(windows) {
        "win"
    } else if cfg!(target_os = "macos") {
        "osx"
    } else {
        "linux"
    };
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };
    (os, arch)
}

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct BundleArgs {
    #[command(subcommand)]
    command: Option<BundleCommand>,
    /// Project directory to pack.
    #[arg(default_value = ".")]
    project: PathBuf,
    /// Output file (default: `<name>-<version>-<os>-<arch>.mvf` in the current directory).
    #[arg(long, short)]
    out: Option<PathBuf>,
    /// Sign the bundle with this key (`mvf keygen`); writes `<file>.sig` next to it.
    #[arg(long)]
    sign: Option<PathBuf>,
    /// One JSON document: `{ok, file, manifest}` or `{ok: false, error}`.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Subcommand)]
enum BundleCommand {
    /// Show what a bundle contains.
    Inspect { bundle: PathBuf },
    /// Check every byte against the manifest, and the signature when a signer is named.
    Verify {
        bundle: PathBuf,
        /// Require a signature by this key (`ed25519:<hex>` or a `signer.pub` file).
        #[arg(long = "trust-signer")]
        trust_signer: Vec<String>,
    },
}

/// Files of the project that are part of it: not what `mvf` prepared, not earlier bundles, and not
/// this machine's site config.
fn walk(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if matches!(name, ".mvf" | ".git" | "__pycache__")
            || (dir == root && name == "site.yaml")
            || name.ends_with(".mvf")
            || name.ends_with(".mvf.sig")
        {
            continue;
        }
        if path.is_dir() {
            walk(root, &path, out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}

fn add_tree(
    files: &mut BTreeMap<String, PathBuf>,
    from: &Path,
    prefix: &str,
) -> Result<(), String> {
    let mut found = Vec::new();
    walk(from, from, &mut found)?;
    for path in found {
        let relative = path.strip_prefix(from).map_err(|e| e.to_string())?;
        let name = format!("{prefix}{}", relative.to_string_lossy().replace('\\', "/"));
        files.insert(name, path);
    }
    Ok(())
}

/// The managed interpreter's directory (`python/` of the unpacked archive).
fn python_home(python: &Path) -> Option<&Path> {
    if cfg!(windows) {
        python.parent()
    } else {
        python.parent()?.parent()
    }
}

/// Packs the project at `dir` and returns the file written.
fn create(dir: &Path, out: Option<&Path>) -> Result<(PathBuf, Manifest), String> {
    if std::env::var_os("MVF_PYTHON").is_some() {
        return Err("a bundle carries the pinned Python; unset MVF_PYTHON to make one".into());
    }
    let file = project::file_of(dir)
        .ok_or_else(|| format!("{}: not a project directory", dir.display()))?;
    let compiled = project::compile(&file, None)?;
    let root = file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let root = std::path::absolute(root).map_err(|e| e.to_string())?;

    let mut files: BTreeMap<String, PathBuf> = BTreeMap::new();
    add_tree(&mut files, &root, "")?;
    let mut sealed = Vec::new();
    let mut python = false;
    for (id, env) in &compiled.node_env {
        let Some(interpreter) = &env.python else {
            continue;
        };
        if !python {
            python = true;
            let home =
                python_home(Path::new(interpreter)).ok_or("the interpreter has no directory")?;
            add_tree(&mut files, home, ".mvf/python/")?;
        }
        let site = root.join(".mvf/env").join(id).join("site-packages");
        if site.is_dir() {
            add_tree(&mut files, &site, &format!(".mvf/env/{id}/site-packages/"))?;
        }
        sealed.push(format!(".mvf/env/{id}/sealed"));
    }

    let (os, arch) = platform();
    let mut requires = compiled.requires.clone();
    requires.entry("os".into()).or_insert_with(|| {
        match os {
            "win" => "Windows 10 1809 / Server 2019 or newer",
            "osx" => "macOS 13 or newer",
            _ => "Linux with glibc 2.39 or newer",
        }
        .into()
    });
    let mut manifest = Manifest {
        format: FORMAT,
        id: compiled.pipeline.metadata.name.clone(),
        version: compiled.version.clone(),
        os: os.into(),
        arch: arch.into(),
        mvf: env!("CARGO_PKG_VERSION").into(),
        requires,
        ready_seconds: compiled.ready_seconds,
        nodes: compiled.entries.clone(),
        files: BTreeMap::new(),
    };
    for (name, path) in &files {
        let bytes = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        manifest
            .files
            .insert(name.clone(), Digest::of(&bytes).to_string());
    }
    for name in &sealed {
        manifest
            .files
            .insert(name.clone(), Digest::of(b"").to_string());
    }

    let out = out.map_or_else(
        || {
            PathBuf::from(format!(
                "{}-{}-{os}-{arch}.mvf",
                manifest.id, manifest.version
            ))
        },
        Path::to_path_buf,
    );
    let partial = out.with_extension("mvf.part");
    let failed = |e: std::io::Error| format!("{}: {e}", partial.display());
    let writer = std::fs::File::create(&partial).map_err(failed)?;
    let mut tar = tar::Builder::new(GzEncoder::new(writer, Compression::default()));
    let text = serde_json::to_vec_pretty(&manifest).map_err(|e| e.to_string())?;
    let append = |tar: &mut tar::Builder<GzEncoder<std::fs::File>>, name: &str, bytes: &[u8]| {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        tar.append_data(&mut header, name, bytes)
    };
    append(&mut tar, MANIFEST, &text).map_err(failed)?;
    for (name, path) in &files {
        // Keeps the executable bit, and stores what a link points at.
        tar.append_path_with_name(path, name).map_err(failed)?;
    }
    for name in &sealed {
        append(&mut tar, name, b"").map_err(failed)?;
    }
    tar.into_inner()
        .and_then(GzEncoder::finish)
        .and_then(|mut f| f.flush().and_then(|()| f.sync_all()))
        .map_err(failed)?;
    std::fs::rename(&partial, &out).map_err(|e| format!("{}: {e}", out.display()))?;
    Ok((out, manifest))
}

fn safe(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('\\')
        && !name.contains(':')
        && name.split('/').all(|p| !matches!(p, "" | "." | ".."))
}

/// Reads the bundle once, checking every file against the manifest. With `into`, also writes the
/// files there; on any error what was written is the caller's to discard.
pub fn read(bundle: &Path, into: Option<&Path>) -> Result<Manifest, String> {
    read_counting(bundle, into, &BTreeMap::new(), &mut |_, _, _, _| {})
}

/// Counts the bytes read from the file under it.
struct Counted<R>(R, std::rc::Rc<std::cell::Cell<u64>>);

impl<R: Read> Read for Counted<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let n = self.0.read(buffer)?;
        self.1.set(self.1.get() + n as u64);
        Ok(n)
    }
}

type Gz = tar::Archive<GzDecoder<std::fs::File>>;

fn parse_manifest(name: &str, bytes: &[u8]) -> Result<Manifest, String> {
    if name != MANIFEST {
        return Err("not a bundle: the manifest is not first".into());
    }
    let parsed: Manifest = serde_json::from_slice(bytes).map_err(|e| format!("manifest: {e}"))?;
    if parsed.format != FORMAT {
        return Err(format!("bundle format {} is not known", parsed.format));
    }
    if !mvf_contract::validate::is_valid_id(&parsed.id)
        || !safe(&parsed.version)
        || parsed.version.contains('/')
    {
        return Err("the manifest has an unusable id or version".into());
    }
    Ok(parsed)
}

fn name_of<R: Read>(entry: &tar::Entry<'_, R>) -> std::io::Result<String> {
    Ok(entry.path()?.to_string_lossy().replace('\\', "/"))
}

/// The manifest alone, without reading further. Nothing is checked against it.
pub fn manifest_of(bundle: &Path) -> Result<Manifest, String> {
    let bad = |why: String| format!("{}: {why}", bundle.display());
    let file = std::fs::File::open(bundle).map_err(|e| bad(e.to_string()))?;
    let mut tar: Gz = tar::Archive::new(GzDecoder::new(file));
    let mut entries = tar.entries().map_err(|e| bad(format!("damaged: {e}")))?;
    let mut entry = entries
        .next()
        .ok_or_else(|| bad("empty".into()))?
        .map_err(|e| bad(format!("damaged: {e}")))?;
    let name = name_of(&entry).map_err(|e| bad(e.to_string()))?;
    if entry.size() > MAX_MANIFEST {
        return Err(bad("the manifest is too large".into()));
    }
    let mut bytes = Vec::new();
    entry
        .read_to_end(&mut bytes)
        .map_err(|e| bad(format!("damaged: {e}")))?;
    parse_manifest(&name, &bytes).map_err(bad)
}

/// Writes `bundle` to `out` without the files whose digest is in `have`; how many those are.
pub fn reduce(bundle: &Path, have: &HashSet<String>, out: &Path) -> Result<usize, String> {
    let bad = |why: String| format!("{}: {why}", bundle.display());
    let damaged = |e: std::io::Error| bad(format!("damaged: {e}"));
    let failed = |e: std::io::Error| format!("{}: {e}", out.display());
    let file = std::fs::File::open(bundle).map_err(|e| bad(e.to_string()))?;
    let mut tar: Gz = tar::Archive::new(GzDecoder::new(file));
    let writer = std::fs::File::create(out).map_err(failed)?;
    let mut reduced = tar::Builder::new(GzEncoder::new(writer, Compression::default()));
    let mut manifest: Option<Manifest> = None;
    let mut omitted = 0;
    for entry in tar.entries().map_err(damaged)? {
        let mut entry = entry.map_err(damaged)?;
        let name = name_of(&entry).map_err(damaged)?;
        if let Some(manifest) = &manifest
            && manifest
                .files
                .get(&name)
                .is_some_and(|d| have.contains(d.trim_start_matches("sha256:")))
        {
            omitted += 1;
            continue;
        }
        let mut header = entry.header().clone();
        let mut bytes = Vec::new();
        entry.read_to_end(&mut bytes).map_err(damaged)?;
        if manifest.is_none() {
            manifest = Some(parse_manifest(&name, &bytes).map_err(bad)?);
        }
        reduced
            .append_data(&mut header, &name, bytes.as_slice())
            .map_err(failed)?;
    }
    reduced
        .into_inner()
        .and_then(GzEncoder::finish)
        .and_then(|mut f| f.flush())
        .map_err(failed)?;
    Ok(omitted)
}

/// Writes a file the bundle left out, from `from`, if it still is what the manifest says.
fn take(from: &Path, digest: &str, to: Option<&Path>) -> std::io::Result<bool> {
    if !from.is_file() {
        return Ok(false);
    }
    let Some(to) = to else { return Ok(true) };
    let bytes = std::fs::read(from)?;
    if Digest::of(&bytes).to_string() != digest {
        return Ok(false);
    }
    if let Some(parent) = to.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(to, &bytes)?;
    #[cfg(unix)]
    std::fs::set_permissions(to, std::fs::metadata(from)?.permissions())?;
    Ok(true)
}

/// [`read`], telling after each file how many of them are done, and how many of the bundle's own
/// bytes have been read of how many. The bytes are what a time left can be told from: one file may
/// be far larger than another.
///
/// A file the bundle leaves out is taken from `base`, by digest.
pub fn read_counting(
    bundle: &Path,
    into: Option<&Path>,
    base: &BTreeMap<String, PathBuf>,
    done: &mut dyn FnMut(usize, usize, u64, u64),
) -> Result<Manifest, String> {
    let bad = |why: String| format!("{}: {why}", bundle.display());
    let file = std::fs::File::open(bundle).map_err(|e| bad(e.to_string()))?;
    let bytes_all = file.metadata().map_err(|e| bad(e.to_string()))?.len();
    let bytes_read = std::rc::Rc::new(std::cell::Cell::new(0));
    let mut tar = tar::Archive::new(GzDecoder::new(Counted(file, bytes_read.clone())));
    let mut manifest: Option<Manifest> = None;
    let mut seen = std::collections::BTreeSet::new();
    let mut unpacked = 0u64;
    for entry in tar.entries().map_err(|e| bad(format!("damaged: {e}")))? {
        let mut entry = entry.map_err(|e| bad(format!("damaged: {e}")))?;
        let name = name_of(&entry).map_err(|e| bad(e.to_string()))?;
        let mode = entry.header().mode().unwrap_or(0o644);
        let regular = entry.header().entry_type().is_file();
        // Refused before its contents are taken into memory.
        match &manifest {
            None if name != MANIFEST => {
                return Err(bad("not a bundle: the manifest is not first".into()));
            }
            None if entry.size() > MAX_MANIFEST => {
                return Err(bad("the manifest is too large".into()));
            }
            Some(_) if !regular || !safe(&name) => {
                return Err(bad(format!("refused entry `{name}`")));
            }
            Some(m) if !m.files.contains_key(&name) => {
                return Err(bad(format!("`{name}` is not in the manifest")));
            }
            _ => {}
        }
        unpacked = unpacked.saturating_add(entry.size());
        if entry.size() > MAX_FILE || unpacked > MAX_UNPACKED {
            return Err(bad(format!("`{name}` makes the bundle too large")));
        }
        let mut bytes = Vec::new();
        entry
            .read_to_end(&mut bytes)
            .map_err(|e| bad(format!("damaged at {name}: {e}")))?;
        let Some(manifest) = &manifest else {
            manifest = Some(parse_manifest(&name, &bytes).map_err(bad)?);
            continue;
        };
        match manifest.files.get(&name) {
            Some(expected) if *expected == Digest::of(&bytes).to_string() => {}
            Some(_) => return Err(bad(format!("`{name}` does not match its digest"))),
            None => return Err(bad(format!("`{name}` is not in the manifest"))),
        }
        if !seen.insert(name.clone()) {
            return Err(bad(format!("`{name}` appears twice")));
        }
        done(
            seen.len(),
            manifest.files.len(),
            bytes_read.get(),
            bytes_all,
        );
        if let Some(into) = into {
            let to = into.join(&name);
            if let Some(parent) = to.parent() {
                std::fs::create_dir_all(parent).map_err(|e| bad(e.to_string()))?;
            }
            std::fs::write(&to, &bytes).map_err(|e| bad(format!("{name}: {e}")))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&to, std::fs::Permissions::from_mode(mode & 0o755))
                    .map_err(|e| bad(format!("{name}: {e}")))?;
            }
            #[cfg(not(unix))]
            let _ = mode;
        }
    }
    // Reading past the last entry checks the gzip trailer.
    std::io::copy(&mut tar.into_inner(), &mut std::io::sink())
        .map_err(|e| bad(format!("damaged: {e}")))?;
    let manifest = manifest.ok_or_else(|| bad("empty".into()))?;
    let mut count = seen.len();
    for (name, digest) in &manifest.files {
        if seen.contains(name) {
            continue;
        }
        let Some(from) = base.get(digest) else {
            return Err(bad(format!("`{name}` is {GONE}")));
        };
        if !safe(name) {
            return Err(bad(format!("refused entry `{name}`")));
        }
        let to = into.map(|d| d.join(name));
        if !take(from, digest, to.as_deref()).map_err(|e| bad(format!("{name}: {e}")))? {
            return Err(bad(format!("`{name}` is {GONE}")));
        }
        count += 1;
        // Copied, not read from the bundle: only the files say how far this is.
        done(count, manifest.files.len(), 0, 0);
    }
    Ok(manifest)
}

/// `<bundle>.sig`.
pub fn signature_of(bundle: &Path) -> PathBuf {
    let mut name = bundle.as_os_str().to_owned();
    name.push(".sig");
    PathBuf::from(name)
}

/// Requires a signature of `manifest` by one of `trusted`, if any is named.
pub fn trust(bundle: &Path, manifest: &Manifest, trusted: &[String]) -> Result<(), String> {
    if trusted.is_empty() {
        return Ok(());
    }
    let mut keys = Vec::new();
    for t in trusted {
        keys.push(if t.starts_with("ed25519:") {
            t.clone()
        } else {
            std::fs::read_to_string(t)
                .map_err(|e| format!("--trust-signer {t}: {e}"))?
                .trim()
                .to_string()
        });
    }
    let file = signature_of(bundle);
    let signature = std::fs::read_to_string(&file).map_err(|e| {
        format!(
            "unsigned: {}: {e} (sign with `mvf bundle --sign <key>` and keep the .sig beside the bundle)",
            file.display()
        )
    })?;
    let signature: serde_json::Value =
        serde_json::from_str(&signature).map_err(|e| format!("{}: {e}", file.display()))?;
    let files = manifest
        .files
        .iter()
        .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
        .collect();
    mvf_management::signing::verify(&keys, &signature, &subject(manifest), &files)
        .map(|_| ())
        .map_err(|e| format!("{}: {e}", bundle.display()))
}

/// What a bundle signature names besides the files.
fn subject(m: &Manifest) -> String {
    format!("bundle {} {} {}-{}", m.id, m.version, m.os, m.arch)
}

fn describe(m: &Manifest) -> String {
    let requires: Vec<String> = m
        .requires
        .iter()
        .map(|(k, v)| format!("\n  requires {k}: {v}"))
        .collect();
    format!(
        "{} {} for {}-{} (mvf {}), {} files, nodes: {}{}",
        m.id,
        m.version,
        m.os,
        m.arch,
        m.mvf,
        m.files.len(),
        m.nodes.keys().cloned().collect::<Vec<_>>().join(", "),
        requires.concat()
    )
}

pub fn run(args: BundleArgs) -> ExitCode {
    let json = args.json;
    let mut written = None;
    let result = match args.command {
        Some(BundleCommand::Inspect { bundle }) => read(&bundle, None).map(|m| describe(&m)),
        Some(BundleCommand::Verify {
            bundle,
            trust_signer,
        }) => read(&bundle, None).and_then(|m| {
            trust(&bundle, &m, &trust_signer)?;
            Ok(format!(
                "{}: {} files verified",
                bundle.display(),
                m.files.len()
            ))
        }),
        None => create(&args.project, args.out.as_deref()).and_then(|(out, manifest)| {
            if let Some(key) = &args.sign {
                let files = manifest
                    .files
                    .iter()
                    .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
                    .collect();
                let signature = mvf_management::signing::sign(key, &subject(&manifest), &files)
                    .map_err(|e| format!("{}: {e}", key.display()))?;
                std::fs::write(signature_of(&out), signature.to_string())
                    .map_err(|e| e.to_string())?;
            }
            written = Some(serde_json::json!({
                "ok": true, "file": out, "id": manifest.id, "version": manifest.version,
                "os": manifest.os, "arch": manifest.arch,
            }));
            let size = std::fs::metadata(&out).map(|m| m.len()).unwrap_or(0);
            Ok(format!(
                "{}\n{} ({} MB)",
                describe(&manifest),
                out.display(),
                size / 1_000_000
            ))
        }),
    };
    if json {
        let (document, code) = match &result {
            Ok(text) => (
                written.unwrap_or_else(|| serde_json::json!({ "ok": true, "text": text })),
                ExitCode::SUCCESS,
            ),
            Err(e) => (
                serde_json::json!({ "ok": false, "code": "bundle.failed", "error": e }),
                ExitCode::from(2),
            ),
        };
        println!("{document}");
        return code;
    }
    match result {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(e) => super::fail(2, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_manifest_too_large_to_hold_is_refused() {
        let file = std::env::temp_dir().join(format!("mvf-manifest-{}.mvf", std::process::id()));
        let writer = std::fs::File::create(&file).expect("file");
        let mut tar = tar::Builder::new(GzEncoder::new(writer, Compression::fast()));
        let mut header = tar::Header::new_gnu();
        header.set_size(MAX_MANIFEST + 1);
        header.set_mode(0o644);
        tar.append_data(
            &mut header,
            MANIFEST,
            std::io::repeat(b' ').take(MAX_MANIFEST + 1),
        )
        .expect("append");
        tar.into_inner()
            .and_then(GzEncoder::finish)
            .expect("finish");
        let refused = read(&file, None).expect_err("refused");
        assert!(refused.contains("too large"), "{refused}");
        let _ = std::fs::remove_file(&file);
    }
}
