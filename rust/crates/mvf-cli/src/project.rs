//! `mvf up` / `mvf down`: a line from one file, `mvf.yaml`.
//!
//! The file names the pipeline, the config that differs on this machine and who may watch. `up`
//! starts `mvf run` for it, so it adds no second way of running anything.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use mvf_graph::PipelineDocument;
use mvf_management::{Client, Instance, list, runtime_dir};
use serde::Deserialize;
use serde_json::{Map, Value};

/// The project file `mvf up` looks for.
pub const PROJECT_FILE: &str = "mvf.yaml";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Project {
    /// The line's name.
    name: String,
    /// The pipeline, relative to this file like every path here.
    pipeline: PathBuf,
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
    let project: Project =
        mvf_contract::yaml::from_str(&text, &mvf_contract::yaml::YamlLimits::default())
            .map_err(|e| format!("{}: {e}", file.display()))?;
    let dir = file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
        .to_path_buf();
    Ok((project, dir))
}

/// The pipeline to run: the project's own, or a copy beside it with the project's config, so that
/// every relative path still means the same.
fn stage(p: &Project, dir: &Path) -> Result<(PathBuf, Option<PathBuf>), String> {
    let source = dir.join(&p.pipeline);
    let text =
        std::fs::read_to_string(&source).map_err(|e| format!("{}: {e}", source.display()))?;
    if p.config.is_empty() {
        return Ok((source, None));
    }
    let mut doc: PipelineDocument =
        mvf_graph::parse_document(&text).map_err(|e| format!("{}: {e}", source.display()))?;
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
    let staged = source.with_file_name(format!(".mvf-up-{}.yaml", std::process::id()));
    let bytes = serde_json::to_vec_pretty(&doc).map_err(|e| e.to_string())?;
    std::fs::write(&staged, bytes).map_err(|e| format!("{}: {e}", staged.display()))?;
    Ok((staged.clone(), Some(staged)))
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

/// Where `up` keeps the pid and the logs of a line.
fn state_dir(dir: &Path) -> Result<PathBuf, String> {
    let state = dir.join(".mvf").join("up");
    std::fs::create_dir_all(&state).map_err(|e| format!("{}: {e}", state.display()))?;
    Ok(state)
}

/// The registered runtime of process `pid`, if it answers.
fn registered(pid: u32) -> Option<(Instance, Value)> {
    let instance = list(&runtime_dir().ok()?)
        .into_iter()
        .find(|i| i.pid == pid)?;
    let (_, snapshot) = Client::connect(&instance.endpoint, "mvf-up")
        .and_then(|mut c| c.snapshot())
        .ok()?;
    Some((instance, snapshot))
}

/// The line `up -d` left in `state`, if it still runs.
fn left_running(state: &Path) -> Option<(u32, Instance)> {
    let pid = std::fs::read_to_string(state.join("pid"))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    registered(pid).map(|(i, _)| (pid, i))
}

/// Waits until the engine `child` reports its nodes running. `Ok(None)`: it ended first, well.
fn ready(child: &mut Child, log: Option<&Path>) -> Result<Option<Instance>, String> {
    let failed = |why: String| match log.and_then(|l| std::fs::read_to_string(l).ok()) {
        Some(text) => {
            let lines: Vec<&str> = text.lines().collect();
            format!(
                "{why}:\n{}",
                lines[lines.len().saturating_sub(20)..].join("\n")
            )
        }
        None => why,
    };
    // Every node has its own start-up budget and the engine enforces it; this only ends a hang.
    let deadline = Instant::now() + Duration::from_secs(600);
    loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            return if status.success() {
                Ok(None)
            } else {
                Err(failed(format!("the line did not start ({status})")))
            };
        }
        if let Some((instance, snapshot)) = registered(child.id())
            && snapshot["status"] == "running"
        {
            return Ok(Some(instance));
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            return Err(failed("the line was not ready within 600 s".into()));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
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

/// Puts a process in the background: a Ctrl+C or a closed terminal must not reach it.
fn background(command: &mut Command) {
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(command, 0);
    #[cfg(windows)]
    {
        // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP
        std::os::windows::process::CommandExt::creation_flags(command, 0x0000_0008 | 0x0000_0200);
    }
}

/// Starts the gateway for the engine at `endpoint`. It ends by itself when that engine does.
fn gateway(
    e: &Egress,
    dir: &Path,
    endpoint: &str,
    state: &Path,
    detached: bool,
) -> Result<Child, String> {
    let log = state.join("egress.log");
    let out = std::fs::File::create(&log).map_err(|e| format!("{}: {e}", log.display()))?;
    let mut c = Command::new(gateway_program());
    c.args(["serve", "--endpoint", endpoint, "--until-end"])
        .args(e.listen.iter().flat_map(|u| ["--listen", u.as_str()]))
        .args(&e.args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(out);
    if detached {
        background(&mut c);
    }
    let mut child = c
        .spawn()
        .map_err(|e| format!("{}: {e} (the stream needs it)", gateway_program().display()))?;
    // It says so once every listener is open; before that it either works or exits.
    loop {
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        if text.matches("serving ").count() >= e.listen.len() {
            return Ok(child);
        }
        if child.try_wait().ok().flatten().is_some() {
            return Err(format!("egress: {}", text.trim()));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `mvf up`.
pub fn up(file: &Path, detach: bool, tui: bool) -> ExitCode {
    if tui && let Err(e) = super::tui::interactive() {
        return super::fail(2, format!("--tui: {e}"));
    }
    match run_up(file, detach, tui) {
        Ok(code) => code,
        Err(e) => super::fail(1, e),
    }
}

fn run_up(file: &Path, detach: bool, tui: bool) -> Result<ExitCode, String> {
    let (p, dir) = load(file)?;
    let state = state_dir(&dir)?;
    if left_running(&state).is_some() {
        return Err(format!("`{}` already runs; `mvf down` first", p.name));
    }
    let (pipeline, staged) = stage(&p, &dir)?;
    let started = start(&p, &dir, &state, &pipeline, detach, tui);
    // The engine has read the file by now.
    if let Some(staged) = staged {
        let _ = std::fs::remove_file(staged);
    }
    let (mut child, watcher) = started?;
    if detach {
        println!("running in the background; `mvf manage tui` shows it, `mvf down` stops it");
        return Ok(ExitCode::SUCCESS);
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    if let Some(mut watcher) = watcher {
        let _ = watcher.kill();
        let _ = watcher.wait();
    }
    Ok(if status.success() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    })
}

/// Starts the engine and, when the project publishes a stream, its gateway.
fn start(
    p: &Project,
    dir: &Path,
    state: &Path,
    pipeline: &Path,
    detach: bool,
    tui: bool,
) -> Result<(Child, Option<Child>), String> {
    let log = state.join("line.log");
    let mut command = Command::new(std::env::current_exe().map_err(|e| e.to_string())?);
    command
        .arg("run")
        .arg(pipeline)
        .arg("--manage")
        .arg("--audit")
        .arg(state.join("audit.jsonl"))
        .args(run_args(p));
    if tui {
        command.arg("--tui");
    }
    if detach {
        let out = std::fs::File::create(&log).map_err(|e| format!("{}: {e}", log.display()))?;
        command
            .stdin(Stdio::null())
            .stdout(out.try_clone().map_err(|e| e.to_string())?)
            .stderr(out);
        background(&mut command);
    } else {
        // Ctrl+C reaches the engine, which shares this terminal; `up` waits for it.
        let _ = ctrlc::set_handler(|| {});
    }
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    std::fs::write(state.join("pid"), child.id().to_string()).map_err(|e| e.to_string())?;
    let Some(instance) = ready(&mut child, detach.then_some(log.as_path()))? else {
        return Ok((child, None));
    };
    let mut watcher = None;
    if let Some(e) = &p.egress {
        match gateway(e, dir, &instance.endpoint, state, detach) {
            Ok(child) => watcher = Some(child),
            // The line is what matters; it goes on without viewers.
            Err(why) => eprintln!("warning: {why}"),
        }
        println!("live stream: {}", e.listen.join("  "));
    }
    Ok((child, watcher))
}

/// `mvf down`. The gateway sees the engine end and follows.
pub fn down(file: &Path) -> ExitCode {
    match run_down(file) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(e) => super::fail(1, e),
    }
}

fn run_down(file: &Path) -> Result<String, String> {
    let (p, dir) = load(file)?;
    let state = state_dir(&dir)?;
    let Some((pid, instance)) = left_running(&state) else {
        return Ok(format!("`{}` is not running", p.name));
    };
    let reply = Client::connect(&instance.endpoint, "mvf-down")
        .and_then(|mut c| {
            c.command(
                &format!("down-{pid}"),
                "stop",
                serde_json::json!({}),
                Some(60_000),
            )
        })
        .map_err(|e| e.to_string())?;
    // The engine removes its registration when it has stopped its nodes.
    let deadline = Instant::now() + Duration::from_secs(60);
    while registered(pid).is_some() {
        if Instant::now() > deadline {
            return Err(format!("`{}` did not stop: {reply}", p.name));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = std::fs::remove_file(state.join("pid"));
    Ok(format!("`{}` stopped", p.name))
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

    const PIPELINE: &str = "apiVersion: mvf.dev/v1alpha1\nkind: Pipeline\nmetadata: { name: p }\nspec:\n  nodes:\n    - { id: cam, builtin: synthetic-source, config: { frames: 5, width: 4 } }\n";

    #[test]
    fn staging_overrides_config_beside_the_pipeline() {
        let d = temp("stage");
        std::fs::write(d.join("sub/p.yaml"), PIPELINE).expect("write");
        let p = project("name: demo\npipeline: sub/p.yaml\nconfig: { cam: { frames: 9 } }\n")
            .expect("project");
        let (staged, temporary) = stage(&p, &d).expect("stage");
        assert_eq!(temporary.as_deref(), Some(staged.as_path()));
        assert_eq!(staged.parent(), d.join("sub/p.yaml").parent());
        let doc = mvf_graph::parse_document(&std::fs::read_to_string(staged).expect("read"))
            .expect("doc");
        let config = Value::Object(doc.spec.nodes[0].config.clone().expect("config"));
        assert_eq!(config, serde_json::json!({"frames": 9, "width": 4}));

        let p =
            project("name: demo\npipeline: sub/p.yaml\nconfig: { nobody: { a: 1 } }\n").expect("p");
        let e = stage(&p, &d).expect_err("unknown node");
        assert!(e.contains("no node `nobody`"), "{e}");
        let p = project("name: demo\npipeline: sub/p.yaml\n").expect("p");
        assert_eq!(stage(&p, &d).expect("plain").1, None);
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
}
