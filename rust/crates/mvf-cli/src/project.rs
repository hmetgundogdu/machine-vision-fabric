//! `mvf up` / `mvf down`: a whole line from one file, `mvf.yaml`.
//!
//! The file names what a line needs besides its pipeline: images, module contracts, the files behind
//! artifact volumes, and who may watch. `up` does the steps an integrator would type one by one —
//! import what is new, pin digests, deploy, serve the stream — through the same code as
//! `mvf image`, `mvf module` and `mvf deploy`, so it adds no second way of running anything.

use std::collections::BTreeMap;
use std::io::{BufRead, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use mvf_contract::VolumeKind;
use mvf_graph::PipelineDocument;
use mvf_oci::{ContentStore, Digest, ImageRecord, Platform};
use serde::Deserialize;
use serde_json::{Map, Value};

use super::{bundle, deploy, module};

/// The project file `mvf up` looks for.
pub const PROJECT_FILE: &str = "mvf.yaml";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Project {
    /// The deployment's name (`mvf deploy …` knows it by this).
    name: String,
    /// The pipeline, relative to this file like every path here.
    pipeline: PathBuf,
    /// Image name -> OCI layout or archive.
    #[serde(default)]
    images: BTreeMap<String, PathBuf>,
    /// The project's own command that produces `images` (any OCI builder). MVF does not build images.
    #[serde(default)]
    build: Vec<String>,
    /// Module contracts, or directories of them. They go before published modules.
    #[serde(default)]
    modules: Vec<PathBuf>,
    /// File in an artifact volume -> where it is here. Its digest is pinned by `up`.
    #[serde(default)]
    files: BTreeMap<String, PathBuf>,
    /// Node -> config fields that differ from the pipeline's.
    #[serde(default)]
    config: BTreeMap<String, Map<String, Value>>,
    /// More `mvf run` arguments, such as `--mode pipelined`.
    #[serde(default)]
    run: Vec<String>,
    /// Who may watch. Nothing is published without it.
    #[serde(default)]
    egress: Option<Egress>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Egress {
    /// Nodes whose outputs may leave the runtime; every node's state does.
    #[serde(default)]
    nodes: Vec<String>,
    /// `tcp://`, `ws://`, `tcps://` or `wss://` addresses for `mvf-egress`.
    listen: Vec<String>,
    /// More `mvf-egress serve` arguments, such as `--pki DIR`.
    #[serde(default)]
    args: Vec<String>,
}

fn load(file: &Path) -> Result<(Project, PathBuf), String> {
    let text = std::fs::read_to_string(file).map_err(|e| {
        format!(
            "{}: {e}\n`mvf up` starts the project of the current directory; name another with --file",
            file.display()
        )
    })?;
    let project = mvf_contract::yaml::from_str(&text, &mvf_contract::yaml::YamlLimits::default())
        .map_err(|e| format!("{}: {e}", file.display()))?;
    let dir = file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let dir = std::fs::canonicalize(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    Ok((project, dir))
}

/// Whether the store already holds what the layout at `path` offers. An archive is always read.
fn unchanged(path: &Path, record: &ImageRecord) -> bool {
    std::fs::read_to_string(path.join("index.json"))
        .is_ok_and(|index| index.contains(record.manifest.digest.as_str()))
}

fn images(p: &Project, dir: &Path, store: &ContentStore, build: bool) -> Result<(), String> {
    let missing = |p: &Project| -> Vec<String> {
        p.images
            .iter()
            .filter(|(name, path)| !dir.join(path).exists() && store.record(name).is_err())
            .map(|(name, _)| name.clone())
            .collect()
    };
    if build && p.build.is_empty() {
        return Err("--build: the project names no `build` command".into());
    }
    if let Some((program, args)) = p.build.split_first()
        && (build || !missing(p).is_empty())
    {
        println!("building images: {}", p.build.join(" "));
        let status = Command::new(program)
            .args(args)
            .current_dir(dir)
            .status()
            .map_err(|e| format!("{program}: {e}"))?;
        if !status.success() {
            return Err(format!("`{}` failed ({status})", p.build.join(" ")));
        }
    }
    if let Some(name) = missing(p).first() {
        return Err(format!(
            "image {name}: neither in the store nor at {}",
            dir.join(&p.images[name]).display()
        ));
    }
    for (name, path) in &p.images {
        let path = dir.join(path);
        if !path.exists() || store.record(name).is_ok_and(|r| unchanged(&path, &r)) {
            continue;
        }
        let r = mvf_oci::import(store, &path, &Platform::host_linux(), Some(name))
            .map_err(|e| format!("image {name}: {e}"))?;
        println!("image {name} {}", &r.manifest.digest.as_str()[..19]);
    }
    Ok(())
}

/// The project's contracts by `id@version` and, for the only version of an id, by `id`.
fn contracts(
    p: &Project,
    dir: &Path,
    store: &ContentStore,
) -> Result<BTreeMap<String, String>, String> {
    let mut found = BTreeMap::new();
    let mut versions: BTreeMap<String, u32> = BTreeMap::new();
    for entry in &p.modules {
        let path = dir.join(entry);
        let mut files = Vec::new();
        if path.is_dir() {
            for e in std::fs::read_dir(&path)
                .map_err(|e| format!("{}: {e}", path.display()))?
                .flatten()
            {
                let e = e.path();
                if e.join("module.yaml").is_file() {
                    files.push(e.join("module.yaml"));
                } else if e.extension().is_some_and(|x| x == "yaml") {
                    files.push(e);
                }
            }
            files.sort();
        } else {
            files.push(path);
        }
        for f in files {
            let (contract, _) = module::pin(store, &f, None)?;
            let m = &contract.metadata;
            let text = mvf_container::package::contract_text(&contract);
            *versions.entry(m.id.clone()).or_default() += 1;
            let label = format!("{}@{}", m.id, m.version);
            if found.insert(label.clone(), text.clone()).is_some() {
                return Err(format!("{label} is defined twice"));
            }
            found.insert(m.id.clone(), text);
        }
    }
    // A bare id with two versions is ambiguous: such a pipeline has to name one.
    found.retain(|k, _| k.contains('@') || versions.get(k) == Some(&1));
    Ok(found)
}

/// Writes the pipeline with the project's contracts, config and pinned files to `out`.
fn stage(
    p: &Project,
    dir: &Path,
    contracts: &BTreeMap<String, String>,
    out: &Path,
) -> Result<PathBuf, String> {
    let source = dir.join(&p.pipeline);
    let text =
        std::fs::read_to_string(&source).map_err(|e| format!("{}: {e}", source.display()))?;
    let mut doc: PipelineDocument =
        mvf_graph::parse_document(&text).map_err(|e| format!("{}: {e}", source.display()))?;
    let base = source.parent().unwrap_or(dir);
    for (node, fields) in &p.config {
        let n = doc
            .spec
            .nodes
            .iter_mut()
            .find(|n| &n.id == node)
            .ok_or_else(|| format!("config: the pipeline has no node `{node}`"))?;
        n.config
            .get_or_insert_default()
            .extend(fields.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    for (i, n) in doc.spec.nodes.iter_mut().enumerate() {
        if let Some(text) = n.module.as_ref().and_then(|m| contracts.get(m)) {
            let name = format!("project/{i}.yaml");
            bundle::write_file(out, &name, text.as_bytes())?;
            (n.module, n.contract) = (None, Some(name));
        } else if let Some(c) = &n.contract {
            let from = base.join(c);
            let bytes = std::fs::read(&from).map_err(|e| format!("{}: {e}", from.display()))?;
            bundle::write_file(out, c, &bytes)?;
        }
    }
    let mut used = Vec::new();
    let mut pin = |file: &str, digest: &mut String| -> Result<(), String> {
        if !mvf_contract::validate::is_safe_relative_path(file) {
            return Err(format!("artifact file `{file}` leaves the package"));
        }
        let from = match p.files.get(file) {
            Some(f) => dir.join(f),
            None => base.join(file),
        };
        used.push(file.to_string());
        let bytes = std::fs::read(&from).map_err(|e| format!("{file}: {}: {e}", from.display()))?;
        // A digest that is written out stays what it is: the engine refuses a file that differs.
        if !digest.starts_with("sha256:") {
            *digest = Digest::of(&bytes).to_string();
        }
        bundle::write_file(out, file, &bytes)
    };
    for v in &mut doc.spec.volumes {
        if v.kind != VolumeKind::Artifact {
            continue;
        }
        if let Some(file) = &v.file {
            pin(file, v.digest.get_or_insert_default())?;
        }
        for f in &mut v.files {
            pin(&f.file, &mut f.digest)?;
        }
    }
    if let Some(stray) = p.files.keys().find(|f| !used.contains(f)) {
        return Err(format!("files: no artifact volume holds `{stray}`"));
    }
    let bytes = serde_json::to_vec_pretty(&doc).map_err(|e| e.to_string())?;
    bundle::write_file(out, "pipeline.yaml", &bytes)?;
    Ok(out.join("pipeline.yaml"))
}

/// The arguments the engine is started with.
fn run_args(p: &Project) -> Vec<String> {
    let mut args = p.run.clone();
    if let Some(e) = &p.egress {
        args.push("--egress".into());
        for n in &e.nodes {
            args.extend(["--egress-node".into(), n.clone()]);
        }
    }
    args
}

/// `mvf-egress`, next to this binary or on the path.
fn gateway_program() -> PathBuf {
    let name = format!("mvf-egress{}", std::env::consts::EXE_SUFFIX);
    std::env::current_exe()
        .ok()
        .and_then(|e| Some(e.parent()?.join(&name)))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| name.into())
}

/// Starts the gateway for the engine at `endpoint`, unless one already serves it. It ends by itself
/// when that engine does.
fn gateway(
    e: &Egress,
    dir: &Path,
    endpoint: &str,
    state: &Path,
    detached: bool,
) -> Result<Option<Child>, String> {
    let marker = state.join("egress.json");
    let mine = serde_json::json!({ "endpoint": endpoint, "listen": e.listen, "args": e.args });
    let previous: Value = std::fs::read(&marker)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    if previous["endpoint"] == mine["endpoint"] {
        if previous == mine && answers(&e.listen) {
            return Ok(None);
        }
        if previous != mine && previous["listen"].as_array().is_some_and(|l| !l.is_empty()) {
            return Err("`egress` changed while the line runs; `mvf down` first".into());
        }
    }
    let log = state.join("egress.log");
    let until = Instant::now() + Duration::from_secs(5);
    loop {
        let out = std::fs::File::create(&log).map_err(|e| format!("{}: {e}", log.display()))?;
        let mut c = Command::new(gateway_program());
        c.args(["serve", "--endpoint", endpoint, "--until-end"])
            .args(e.listen.iter().flat_map(|u| ["--listen", u.as_str()]))
            .args(&e.args)
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(out);
        #[cfg(unix)]
        if detached {
            std::os::unix::process::CommandExt::process_group(&mut c, 0);
        }
        #[cfg(not(unix))]
        let _ = detached;
        let mut child = c
            .spawn()
            .map_err(|e| format!("{}: {e} (the stream needs it)", gateway_program().display()))?;
        // It says so once every listener is open; before that it either works or exits.
        let ready = loop {
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            if text.matches("serving ").count() >= e.listen.len() {
                break true;
            }
            if child.try_wait().ok().flatten().is_some() {
                break false;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        if ready {
            let _ = std::fs::write(&marker, mine.to_string());
            return Ok(Some(child));
        }
        let why = std::fs::read_to_string(&log).unwrap_or_default();
        // The gateway of the previous engine needs a moment to notice its end.
        if !why.contains("in use") || Instant::now() > until {
            return Err(format!("egress: {}", why.trim()));
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

/// Whether something accepts connections on the first address.
fn answers(listen: &[String]) -> bool {
    use std::net::ToSocketAddrs;
    listen
        .first()
        .and_then(|u| u.split_once("://"))
        .and_then(|(_, a)| a.trim_end_matches('/').to_socket_addrs().ok()?.next())
        .is_some_and(|a| std::net::TcpStream::connect_timeout(&a, Duration::from_secs(1)).is_ok())
}

/// Prints the engine's log until Ctrl+C (`true`) or until the engine ends (`false`).
fn follow(line: &deploy::Running, stop: &AtomicBool) -> bool {
    let Ok(mut file) = std::fs::File::open(&line.log) else {
        return false;
    };
    // From now on: how the nodes started is in `mvf deploy logs`.
    let _ = file.seek(SeekFrom::End(0));
    let mut reader = std::io::BufReader::new(file);
    let mut text = String::new();
    loop {
        if stop.load(Ordering::SeqCst) {
            return true;
        }
        // A line is printed once it is whole.
        match reader.read_line(&mut text) {
            Ok(n) if n > 0 => {
                if text.ends_with('\n') {
                    print!("{text}");
                    text.clear();
                }
            }
            _ if !line.alive() => return false,
            _ => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// `mvf up`.
pub fn up(file: &Path, detach: bool, tui: bool, build: bool) -> ExitCode {
    if tui && let Err(e) = super::tui::interactive() {
        return super::fail(2, format!("--tui: {e}"));
    }
    match run_up(file, detach, tui, build) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => super::fail(1, e),
    }
}

fn run_up(file: &Path, detach: bool, tui: bool, build: bool) -> Result<(), String> {
    let (p, dir) = load(file)?;
    let store = ContentStore::open(super::image::default_store()).map_err(|e| e.to_string())?;
    images(&p, &dir, &store, build)?;
    let contracts = contracts(&p, &dir, &store)?;
    let staged = deploy::scratch(&p.name)?;
    let applied = stage(&p, &dir, &contracts, &staged)
        .and_then(|pipeline| deploy::apply(&p.name, &pipeline, Vec::new(), Some(run_args(&p))));
    let _ = std::fs::remove_dir_all(&staged);
    println!("{}", applied?);
    let line = deploy::running(&p.name)?;
    let mut watcher = None;
    if let Some(e) = &p.egress {
        match gateway(e, &dir, &line.endpoint, &line.dir, detach) {
            Ok(child) => watcher = child,
            // The line is what matters; it goes on without viewers.
            Err(why) => eprintln!("warning: {why}"),
        }
        println!("live stream: {}", e.listen.join("  "));
    }
    if detach {
        println!("running in the background; `mvf manage tui` shows it, `mvf down` stops it");
        return Ok(());
    }
    if tui {
        let endpoint = line.endpoint.clone();
        super::tui::run(Arc::new(move || Ok(endpoint.clone())), None)?;
    } else {
        println!("Ctrl+C stops the line");
        let stop = Arc::new(AtomicBool::new(false));
        let flag = stop.clone();
        let _ = ctrlc::set_handler(move || flag.store(true, Ordering::SeqCst));
        if !follow(&line, &stop) {
            println!("the line ended");
        }
    }
    println!("stopping...");
    let stopped = deploy::stop(&p.name);
    if let Some(mut child) = watcher {
        let _ = child.kill();
        let _ = child.wait();
    }
    println!("{}", stopped?);
    Ok(())
}

/// `mvf down`. The gateway sees the engine end and follows.
pub fn down(file: &Path) -> ExitCode {
    match load(file).and_then(|(p, _)| deploy::stop(&p.name)) {
        Ok(t) => {
            println!("{t}");
            ExitCode::SUCCESS
        }
        Err(e) => super::fail(1, e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mvf-project-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("sub")).expect("dir");
        d
    }

    fn project(yaml: &str) -> Result<Project, String> {
        mvf_contract::yaml::from_str(yaml, &mvf_contract::yaml::YamlLimits::default())
            .map_err(|e| e.to_string())
    }

    const PIPELINE: &str = "apiVersion: mvf.dev/v1alpha1\nkind: Pipeline\nmetadata: { name: p }\nspec:\n  volumes:\n    - { name: m, type: artifact, files: [ { file: a/x.bin, digest: \"@sha256\" } ] }\n    - { name: c, type: artifact, file: c.json, digest: \"sha256:00\" }\n  nodes:\n    - { id: cam, module: acme.cam@1.0.0, config: { rate: 5, keep: 1 } }\n    - { id: other, module: acme.other@2.0.0 }\n";

    #[test]
    fn staging_pins_files_overrides_config_and_uses_the_projects_contracts() {
        let d = temp("stage");
        std::fs::write(d.join("sub/p.yaml"), PIPELINE).expect("write");
        std::fs::write(d.join("x-here.bin"), b"weights").expect("write");
        std::fs::write(d.join("sub/c.json"), b"{}").expect("write");
        let p = project("name: demo\npipeline: sub/p.yaml\nfiles: { a/x.bin: x-here.bin }\nconfig: { cam: { rate: 9 } }\n").expect("project");
        let contracts = BTreeMap::from([("acme.cam@1.0.0".to_string(), "contract".to_string())]);
        let out = d.join("out");
        let staged = stage(&p, &d, &contracts, &out).expect("stage");
        let doc = mvf_graph::parse_document(&std::fs::read_to_string(staged).expect("read"))
            .expect("doc");
        let pinned = Digest::of(b"weights").to_string();
        assert_eq!(doc.spec.volumes[0].files[0].digest, pinned);
        assert_eq!(
            std::fs::read(out.join("a/x.bin")).expect("copy"),
            b"weights"
        );
        assert_eq!(
            doc.spec.volumes[1].digest.as_deref(),
            Some("sha256:00"),
            "a written digest is not replaced"
        );
        let cam = &doc.spec.nodes[0];
        let config = Value::Object(cam.config.clone().expect("config"));
        assert_eq!(config, serde_json::json!({"rate": 9, "keep": 1}));
        assert_eq!(cam.module, None);
        let contract = cam.contract.as_ref().expect("contract");
        assert_eq!(std::fs::read(out.join(contract)).expect("c"), b"contract");
        assert_eq!(
            doc.spec.nodes[1].module.as_deref(),
            Some("acme.other@2.0.0")
        );

        for (extra, why) in [
            ("config: { nobody: { a: 1 } }", "no node `nobody`"),
            ("files: { y.bin: x-here.bin }", "a/x.bin"),
            (
                "files: { a/x.bin: x-here.bin, y.bin: x-here.bin }",
                "no artifact volume holds `y.bin`",
            ),
        ] {
            let p = project(&format!("name: demo\npipeline: sub/p.yaml\n{extra}\n")).expect("p");
            let e = stage(&p, &d, &contracts, &d.join("bad")).expect_err(extra);
            assert!(e.contains(why), "{e}");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_mistyped_key_is_an_error_and_egress_becomes_run_arguments() {
        assert!(project("name: a\npipeline: p\negres: {}\n").is_err());
        let p = project("name: a\npipeline: p\nrun: [--mode, pipelined]\negress: { nodes: [cam], listen: [\"ws://127.0.0.1:1\"] }\n").expect("p");
        assert_eq!(
            run_args(&p),
            ["--mode", "pipelined", "--egress", "--egress-node", "cam"]
        );
        assert!(run_args(&project("name: a\npipeline: p\n").expect("p")).is_empty());
    }

    #[test]
    fn a_missing_image_is_named_and_a_failed_build_stops() {
        let d = temp("images");
        let store = ContentStore::open(d.join("store")).expect("store");
        let p = project("name: a\npipeline: p\nimages: { x:1: out/x }\n").expect("p");
        let e = images(&p, &d, &store, false).expect_err("missing");
        assert!(e.contains("image x:1"), "{e}");
        assert!(images(&p, &d, &store, true).is_err_and(|e| e.contains("--build")));
        let broken = Project {
            build: vec!["no-such-builder-here".into()],
            ..p
        };
        let e = images(&broken, &d, &store, false).expect_err("no builder");
        assert!(e.contains("no-such-builder-here"), "{e}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
