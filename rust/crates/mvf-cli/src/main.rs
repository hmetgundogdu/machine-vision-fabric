//! `mvf` — native CLI for the MVF Rust runtime.
//!
//! Exit codes: 0 = run ended normally (cycle limit, source exhausted, cancelled) or validation passed;
//! 1 = a node failed or could not start; 2 = invalid input (YAML, contract, graph, negotiation).
//!
//! Output: sink records go to stdout (text or `--json` lines); node logs and the run summary go to
//! stderr, so stdout stays machine-readable.

mod agent;
mod bundle;
mod collect;
mod events;
mod fleet;
mod line;
mod live;
mod manage;
mod new;
mod progress;
mod project;
mod pyenv;
mod remote;
mod report;
mod resources;
mod service;
mod settings;
mod sync;
#[cfg(windows)]
mod tray;
mod tui;
mod volume;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Args, Parser, Subcommand};
use mvf_engine::{
    BackendRegistry, CancellationToken, ControlHandle, EndReason, Engine, HostResolver,
    HostServices, LogEvent, Logs, Observer, PlannedCommand, Record, Recorder, RunOptions,
    RunReport, default_backends, parse_update_plan,
};
use mvf_worker::WorkerBackend;

#[derive(Debug, Parser)]
#[command(
    name = "mvf",
    version,
    about = "MachineVisionFabric runtime: create, check, run and manage vision lines"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Args)]
struct PipelineArgs {
    /// Project directory, `mvf.yaml`, or a pipeline file. Default: the current directory.
    #[arg(default_value = ".")]
    pipeline: PathBuf,
    /// This device's config, laid over the project's.
    #[arg(long)]
    site: Option<PathBuf>,
    /// The compiled project, when `pipeline` names one.
    #[arg(skip)]
    project: Option<std::sync::Arc<project::Compiled>>,
    /// Module root searched for `<dir>/node.yaml` (repeatable). Default: the nearest `modules/`
    /// directory above the pipeline, plus `MVF_MODULE_PATH`.
    #[arg(long = "modules")]
    modules: Vec<PathBuf>,
    /// Shared-memory arena slot size in bytes, header included (default 4 MiB).
    #[arg(long)]
    arena_slot_size: Option<usize>,
    /// Number of shared-memory arena slots (default 16).
    #[arg(long)]
    arena_slots: Option<usize>,
    /// Machine-local binding store (`value`/`select`/module bindings). Default:
    /// `<pipeline dir>/.mvf/bindings.json`. Environment `MVF_BINDING_<KEY>` answers too.
    #[arg(long)]
    bindings: Option<PathBuf>,
}

/// Arguments of `mvf run`.
#[derive(Debug, Args)]
struct RunArgs {
    #[command(flatten)]
    args: PipelineArgs,
    /// Most committed memory of this run and the processes it starts.
    #[arg(long)]
    limit_memory_mib: Option<u64>,
    /// Most processors' worth of CPU time.
    #[arg(long)]
    limit_cpus: Option<u32>,
    /// `high`, `normal` or `low` scheduling priority.
    #[arg(long, value_parser = ["high", "normal", "low"])]
    priority: Option<String>,
    /// With --manage: node executions longer than this are counted as missed deadlines.
    #[arg(long)]
    deadline_ms: Option<u64>,
    /// Override `spec.run.maxCycles`.
    #[arg(long)]
    max_cycles: Option<u64>,
    /// Emit JSON lines (`{"record":…}` per sink record, then `{"report":…}`).
    #[arg(long)]
    json: bool,
    /// Live-update plan (`kind: UpdatePlan`) applied while the pipeline runs.
    #[arg(long)]
    updates: Option<PathBuf>,
    /// Verify the run: normal end, every cycle delivered exactly once and in order to each
    /// recording sink (frame sequence == cycle), no leaked arena slot. Exit code 3 on failure.
    #[arg(long)]
    verify: bool,
    /// With --verify: required number of promoted replacements.
    #[arg(long)]
    expect_promotions: Option<usize>,
    /// With --verify: required number of rollbacks.
    #[arg(long)]
    expect_rollbacks: Option<usize>,
    /// With --verify: largest acceptable cut-over pause of any promotion or rollback.
    #[arg(long)]
    max_cutover_us: Option<u64>,
    /// Fail unless this host provides the GPU compute backend.
    #[arg(long)]
    require_gpu: bool,
    /// Capture node state every N completed cycles (overrides `run.checkpoint.everyCycles`).
    #[arg(long)]
    checkpoint_every: Option<u64>,
    /// Durable checkpoint directory; a run that finds one resumes after its last epoch.
    #[arg(long)]
    checkpoint_dir: Option<PathBuf>,
    /// `serial` (one cycle at a time) or `pipelined` (stage-parallel, bounded queues).
    #[arg(long, value_enum, default_value_t = Mode::Serial)]
    mode: Mode,
    /// Pipelined: depth of each inter-stage queue (default 2).
    #[arg(long)]
    queue: Option<usize>,
    /// Serve live observation and commands on a local endpoint only this OS user can reach
    /// (#33); see `mvf manage`.
    #[arg(long)]
    manage: bool,
    /// Show the interactive dashboard while the pipeline runs (#35); implies --manage. `q` or
    /// ctrl+c stops the run. To watch a runtime without owning it, use `mvf manage tui`.
    #[arg(long)]
    tui: bool,
    /// With --manage: the audit log of commands (default `<pipeline dir>/.mvf/audit.jsonl`).
    #[arg(long)]
    audit: Option<PathBuf>,
    /// With --manage: allow capped image previews of this node's output (repeatable). Nothing
    /// is previewed unless named here.
    #[arg(long = "preview")]
    preview: Vec<String>,
    /// With --manage: publish the run (graph, cycles, node timings) as a live stream on the local endpoint,
    /// the process that serves it to viewers. Nothing is published by default.
    #[arg(long)]
    egress: bool,
    /// With --egress: also publish this node's outputs, images and JSON (repeatable). No node's
    /// output leaves the runtime unless named here.
    #[arg(long = "egress-node")]
    egress_node: Vec<String>,
    /// With --manage: let operators upload node packages and stage them in
    /// `<pipeline dir>/.mvf/staged` (activated with the `replace` command).
    #[arg(long)]
    allow_uploads: bool,
    /// With --allow-uploads: stage only packages signed by this key (`ed25519:<hex>`, or a
    /// `signer.pub` file; repeatable). Without it, packages are trusted for who uploaded them.
    #[arg(long = "trust-signer")]
    trust_signer: Vec<String>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Create a project that already runs, with a simulated camera.
    New {
        /// Directory to create; its name is the project's name.
        directory: PathBuf,
    },
    /// Find every mistake in a project or pipeline without starting the line.
    Check {
        #[command(flatten)]
        args: PipelineArgs,
        /// One JSON document: `{ok, errors: [{file, line, code, message}]}`.
        #[arg(long)]
        json: bool,
    },
    /// Run a project (or a pipeline) until a limit, the end of its source, failure or Ctrl+C.
    Run(Box<RunArgs>),
    /// List the builtins and backends this host provides.
    Host,
    /// Pack a project into one offline file; `inspect` and `verify` read one.
    Bundle(bundle::BundleArgs),
    /// Install, start, update and roll back the lines of this PC; `install` makes it a service.
    Agent {
        #[command(flatten)]
        target: agent::Target,
        #[command(subcommand)]
        command: agent::AgentCommand,
    },
    /// See and control every PC from one place.
    Fleet {
        #[command(subcommand)]
        command: fleet::FleetCommand,
    },
    /// Make a signing key for bundles and packages.
    Keygen {
        /// Directory for `signer.pk8` (keep it private) and `signer.pub`.
        directory: PathBuf,
    },
    /// Observe a running `mvf run --manage` (#33): list, status, watch.
    Manage {
        #[command(subcommand)]
        command: manage::ManageCommand,
    },
    /// Retained volumes and pinned artifacts (#31): list, inspect, delete explicitly.
    Volume {
        /// Storage root (default: `MVF_STORAGE_DIR` or the per-user default).
        #[arg(long, global = true)]
        storage: Option<std::path::PathBuf>,
        #[command(subcommand)]
        command: volume::VolumeCommand,
    },
}

/// `mvf … | head` closes our stdout early. That is not a failure, and not worth a panic message; but
/// a running engine must not exit over it, because it has child processes to stop.
fn quiet_on_closed_stdout() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let message = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .unwrap_or_default();
        if message.starts_with("failed printing to stdout") {
            std::process::exit(0);
        }
        default(info);
    }));
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if !matches!(cli.command, Command::Run(_)) {
        quiet_on_closed_stdout();
    }
    match cli.command {
        Command::New { directory } => match new::create(&directory) {
            Ok(()) => {
                println!(
                    "created {0}; try:\n  cd {0}\n  mvf run",
                    directory.display()
                );
                ExitCode::SUCCESS
            }
            Err(e) => fail(2, e),
        },
        Command::Check { mut args, json } => {
            if json {
                return check_json(args);
            }
            if let Err(code) = open_project(&mut args) {
                return code;
            }
            validate(&args)
        }
        Command::Run(mut args) => {
            if args.json
                && let Some(file) = project::file_of(&args.args.pipeline)
                && let Err(errors) = project::compile(&file, args.args.site.as_deref())
            {
                println!("{}", serde_json::json!({ "errors": errors.0 }));
                return ExitCode::from(2);
            }
            if let Err(code) = open_project(&mut args.args) {
                return code;
            }
            run_command(*args)
        }
        Command::Manage { command } => manage::run(command),
        Command::Bundle(args) => bundle::run(args),
        Command::Keygen { directory } => match mvf_management::signing::keygen(&directory) {
            Ok(id) => {
                println!("{id}");
                ExitCode::SUCCESS
            }
            Err(e) => fail(2, e),
        },
        Command::Agent { target, command } => agent::run(command, &target),
        Command::Fleet { command } => fleet::run(command),
        Command::Host => host(),
        Command::Volume { storage, command } => volume::run(
            &storage
                .unwrap_or_else(|| mvf_storage::StorageService::from_env().root().to_path_buf()),
            command,
        ),
    }
}

/// `mvf check --json`: the same checks, as one document.
fn check_json(mut args: PipelineArgs) -> ExitCode {
    let errors = match project::file_of(&args.pipeline) {
        Some(file) => match project::compile(&file, args.site.as_deref()) {
            Ok(compiled) => {
                args.pipeline = file;
                args.project = Some(std::sync::Arc::new(compiled));
                Vec::new()
            }
            Err(errors) => errors.0,
        },
        None => Vec::new(),
    };
    let mut report = serde_json::json!({ "ok": errors.is_empty(), "errors": errors });
    if report["ok"] == true
        && let Err(e) = build(&args)
    {
        report = serde_json::json!({ "ok": false, "errors": [{
            "file": args.pipeline.display().to_string(), "line": 1,
            "code": "graph.invalid", "message": e,
        }]});
    }
    println!("{report}");
    if report["ok"] == true {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    }
}

/// Builds the engine of `args` without starting it.
fn build(args: &PipelineArgs) -> Result<(), String> {
    let services = services_for(args, HostServices::default());
    let graph = match &args.project {
        Some(p) => mvf_graph::build_from_document(&p.pipeline, &p.resolver),
        None => {
            let text = std::fs::read_to_string(&args.pipeline).map_err(|e| e.to_string())?;
            let doc = mvf_graph::parse_document(&text).map_err(|e| e.to_string())?;
            mvf_graph::build_from_document(&doc, &resolver(args))
        }
    }
    .map_err(|e| e.to_string())?;
    let registry = backends_of(args, &graph);
    Engine::build(graph, &registry, &services)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Compiles the project `args` names, if it names one.
fn open_project(args: &mut PipelineArgs) -> Result<(), ExitCode> {
    if let Some(file) = project::file_of(&args.pipeline) {
        let compiled = project::compile(&file, args.site.as_deref()).map_err(|e| fail(2, e))?;
        args.pipeline = file;
        args.project = Some(std::sync::Arc::new(compiled));
    } else if args.site.is_some() {
        return Err(fail(2, "--site needs a project, not a pipeline file"));
    }
    Ok(())
}

fn run_command(command: RunArgs) -> ExitCode {
    let RunArgs {
        args,
        limit_memory_mib,
        limit_cpus,
        priority,
        deadline_ms,
        max_cycles,
        json,
        updates,
        verify,
        expect_promotions,
        expect_rollbacks,
        max_cutover_us,
        require_gpu,
        checkpoint_every,
        checkpoint_dir,
        mode,
        queue,
        manage,
        tui,
        audit,
        preview,
        egress,
        egress_node,
        allow_uploads,
        trust_signer,
    } = command;
    // A project that publishes a stream is managed; the gateway starts with the line.
    let published = args.project.as_ref().and_then(|p| p.egress.clone());
    let (manage, egress, egress_node) = match published {
        Some(e) => (true, true, e.nodes),
        None => (manage, egress, egress_node),
    };
    let limits = mvf_worker::limits::Limits {
        memory_mib: limit_memory_mib,
        cpus: limit_cpus,
        high_priority: priority.and_then(|p| (p != "normal").then_some(p == "high")),
    };
    // Before any child exists, so that the limits cover all of them.
    if !limits.is_empty()
        && let Err(e) = mvf_worker::limits::apply(&limits)
    {
        return fail(2, format!("resource limits: {e}"));
    }
    if !egress && !egress_node.is_empty() {
        return fail(2, "--egress-node needs --egress");
    }
    if egress && !(manage || tui) {
        return fail(2, "--egress needs --manage");
    }
    if require_gpu && gpu_context().is_none() {
        return fail(
            2,
            "--require-gpu: this host provides no GPU compute backend",
        );
    }
    run(
        &args,
        RunOptions {
            max_cycles,
            checkpoint_every,
            checkpoint_dir,
            pipelined: mode == Mode::Pipelined,
            queue,
            ..RunOptions::default()
        },
        json,
        updates.as_deref(),
        verify.then_some(Expectations {
            promotions: expect_promotions,
            rollbacks: expect_rollbacks,
            max_cutover_us,
        }),
        (manage || tui).then_some(ManageOptions {
            audit,
            preview,
            egress: egress.then_some(egress_node),
            uploads: allow_uploads,
            trusted: trust_signer,
            tui,
            deadline_ms,
        }),
    )
}

/// The host GPU, opened once (`None` without a hardware adapter or with `MVF_DISABLE_GPU=1`).
fn gpu_context() -> Option<mvf_compute::GpuContext> {
    static GPU: std::sync::OnceLock<Option<mvf_compute::GpuContext>> = std::sync::OnceLock::new();
    GPU.get_or_init(|| {
        if std::env::var_os("MVF_DISABLE_GPU").is_some() {
            return None;
        }
        mvf_compute::GpuContext::new(&mvf_compute::GpuConfig::default()).ok()
    })
    .clone()
}

/// Every backend this host provides: in-process and worker always; the GPU compute backend when a
/// hardware adapter exists (`MVF_DISABLE_GPU=1` turns it off); the host
/// when `runc`/`crun` is installed (images from `MVF_STORE`, state under `~/.mvf/state`).
fn host_backends() -> BackendRegistry {
    backends_for(None, true)
}

fn uses_compute(graph: &mvf_graph::Graph) -> bool {
    graph.nodes.iter().any(|n| {
        let artifacts = &n.contract.spec.artifacts;
        artifacts
            .iter()
            .any(|a| a.backend() == mvf_contract::BackendKind::Compute)
    })
}

/// The backends of one run. Looking for a GPU loads its driver, and a broken one can take the
/// process down, so a project that has no compute node never looks. A pipeline file still does: a
/// live replacement may bring a compute node in.
fn backends_of(args: &PipelineArgs, graph: &mvf_graph::Graph) -> BackendRegistry {
    let node_env = args.project.as_ref().map(|p| &p.node_env);
    backends_for(node_env, args.project.is_none() || uses_compute(graph))
}

/// [`host_backends`], with each project node in its own environment.
fn backends_for(
    node_env: Option<&std::collections::BTreeMap<String, mvf_worker::NodeEnv>>,
    gpu_wanted: bool,
) -> BackendRegistry {
    let mut worker = WorkerBackend::from_env();
    for (id, env) in node_env.into_iter().flatten() {
        worker = worker.with_node_env(id, env.clone());
    }
    let mut registry = default_backends().with(worker);
    if gpu_wanted && let Some(gpu) = gpu_context() {
        registry = registry.with(mvf_compute::ComputeBackend::new(gpu));
    }
    registry
}

/// A running node without ports, with what stopping it needs.
struct RunningResident {
    id: String,
    drain: std::time::Duration,
    handle: Box<dyn mvf_engine::NodeHandle>,
}

fn start_residents(
    args: &PipelineArgs,
    services: &HostServices,
    cancel: &CancellationToken,
) -> Result<Vec<RunningResident>, String> {
    let Some(project) = args.project.as_ref().filter(|p| !p.residents.is_empty()) else {
        return Ok(Vec::new());
    };
    let registry = backends_for(Some(&project.node_env), false);
    let mut running = Vec::new();
    for node in &project.residents {
        let lifecycle = &node.contract.spec.lifecycle;
        let drain = std::time::Duration::from_millis(lifecycle.drain_timeout_ms);
        // It moves no payloads, but the SDK maps an arena: a tiny one of its own.
        let mut own = services.clone();
        own.arena_cell = Default::default();
        own.arena_config.slot_size = 4096;
        own.arena_config.slot_count = 1;
        let started = registry
            .instantiate(&mvf_engine::InstantiateRequest {
                node_id: &node.id,
                contract: &node.contract,
                origin: &mvf_graph::ContractOrigin::File(node.source.clone()),
                config: &node.config,
                generation: 1,
                services: &own,
                storage: &[],
                target: mvf_contract::Target::Cpu,
            })
            .and_then(|(mut handle, _)| {
                handle.start(&mvf_engine::LifecycleContext {
                    node_id: &node.id,
                    generation: 1,
                    budget: std::time::Duration::from_millis(lifecycle.readiness_timeout_ms),
                    cancel,
                })?;
                Ok(handle)
            });
        match started {
            Ok(handle) => running.push(RunningResident {
                id: node.id.clone(),
                drain,
                handle,
            }),
            Err(e) => {
                stop_residents(running, cancel);
                return Err(format!("node `{}`: {e}", node.id));
            }
        }
    }
    Ok(running)
}

fn stop_residents(running: Vec<RunningResident>, cancel: &CancellationToken) {
    for mut node in running.into_iter().rev() {
        node.handle.stop(&mvf_engine::LifecycleContext {
            node_id: &node.id,
            generation: 1,
            budget: node.drain,
            cancel,
        });
    }
}

fn fail(code: u8, message: impl std::fmt::Display) -> ExitCode {
    eprintln!("error: {message}");
    ExitCode::from(code)
}

fn resolver(args: &PipelineArgs) -> HostResolver {
    let base = args
        .pipeline
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut resolver = HostResolver::new(base);
    let mut roots = args.modules.clone();
    if let Some(env) = std::env::var_os("MVF_MODULE_PATH") {
        roots.extend(std::env::split_paths(&env));
    }
    if roots.is_empty()
        && let Some(found) = HostResolver::discover_module_root(base, 6)
    {
        roots.push(found);
    }
    for root in roots {
        resolver = resolver.with_module_root(root);
    }
    resolver
}

/// Host services for a pipeline: package directory and arena sizing from the arguments.
fn services_for(args: &PipelineArgs, base: HostServices) -> HostServices {
    let mut services = base;
    services.package_dir = args
        .pipeline
        .parent()
        .map(|p| {
            if p.as_os_str().is_empty() {
                Path::new(".")
            } else {
                p
            }
        })
        .and_then(|p| std::fs::canonicalize(p).ok());
    if let Some(size) = args.arena_slot_size {
        services.arena_config.slot_size = size;
    }
    if let Some(n) = args.arena_slots {
        services.arena_config.slot_count = n;
    }
    let store = args.bindings.clone().unwrap_or_else(|| {
        services
            .package_dir
            .as_deref()
            .unwrap_or(Path::new("."))
            .join(".mvf/bindings.json")
    });
    services.bindings = std::sync::Arc::new(mvf_engine::Bindings::file(store));
    services
}

fn load_engine(args: &PipelineArgs, services: &HostServices) -> Result<Engine, ExitCode> {
    load_engine_for(args, services, None, 0)
}

/// With `pipelined_queue`, the arena is sized from the graph (unless `--arena-slots` was given):
/// stage-parallel runs keep a queue's worth of frames in flight per edge. `previews` (the number
/// of `--preview` nodes) adds the slots a sampled frame can hold while it is handed to the preview
/// thread: one in transit per node, one queued and one being downscaled.
fn load_engine_for(
    args: &PipelineArgs,
    services: &HostServices,
    pipelined_queue: Option<usize>,
    held: usize,
) -> Result<Engine, ExitCode> {
    let graph = match &args.project {
        Some(project) => mvf_graph::build_from_document(&project.pipeline, &project.resolver),
        None => {
            let text = std::fs::read_to_string(&args.pipeline)
                .map_err(|e| fail(2, format!("{}: {e}", args.pipeline.display())))?;
            let doc = mvf_graph::parse_document(&text).map_err(|e| fail(2, e))?;
            mvf_graph::build_from_document(&doc, &resolver(args))
        }
    }
    .map_err(|e| fail(2, e))?;
    let mut services = services.clone();
    // `--arena-slot-size` is for trying; the pipeline's own setting is what an agent runs with.
    if let Some(size) = graph.arena_slot_size
        && args.arena_slot_size.is_none()
    {
        services.arena_config.slot_size = size;
    }
    if let Some(queue) = pipelined_queue
        && args.arena_slots.is_none()
    {
        let held = if held == 0 { 0 } else { held + 2 };
        services.arena_config.slot_count =
            mvf_engine::pipelined::arena_slots_for(&graph, queue, services.arena_config.slot_count)
                + held;
    }
    let registry = backends_of(args, &graph);
    Engine::build(graph, &registry, &services).map_err(|e| fail(2, e))
}

/// Execution mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Mode {
    /// One cycle at a time.
    Serial,
    /// Stage-parallel with bounded inter-stage queues.
    Pipelined,
}

fn validate(args: &PipelineArgs) -> ExitCode {
    let engine = match load_engine(args, &services_for(args, HostServices::default())) {
        Ok(e) => e,
        Err(code) => return code,
    };
    let graph = engine.graph();
    println!(
        "pipeline `{}`: {} nodes, {} data edges, {} control edges — valid",
        graph.name,
        graph.nodes.len(),
        graph.data_edges.len(),
        graph.control_edges.len()
    );
    for (node, stats) in graph.nodes.iter().zip(engine.stats()) {
        println!(
            "  {:<16} {:<32} backend={}",
            node.id,
            format!(
                "{}@{}",
                node.contract.metadata.id, node.contract.metadata.version
            ),
            stats.backend
        );
    }
    ExitCode::SUCCESS
}

fn print_record(record: &Record, json: bool) {
    if json {
        println!("{}", serde_json::json!({ "record": record }));
    } else {
        println!(
            "cycle={} node={} gen={} port={} {}",
            record.cycle,
            record.node,
            record.generation,
            record.port,
            serde_json::to_string(&record.value).unwrap_or_default()
        );
    }
}

fn print_log(event: &LogEvent, json: bool) {
    if json {
        eprintln!("{}", serde_json::json!({ "log": event }));
    } else {
        eprintln!(
            "[{} gen={} {}] {}",
            event.node, event.generation, event.level, event.message
        );
    }
}

fn print_report(report: &RunReport, json: bool) {
    if json {
        println!("{}", serde_json::json!({ "report": report }));
        return;
    }
    eprintln!(
        "run `{}` ended: {} after {} cycles in {:.1} ms (startup {:.1} ms, cycles {:.1} ms)",
        report.pipeline,
        serde_json::to_string(&report.end).unwrap_or_default(),
        report.cycles_completed,
        report.wall_time_ms,
        report.startup_ms,
        report.cycles_ms
    );
    for n in &report.nodes {
        eprintln!(
            "  {:<16} backend={:<10} gen={} executed={} skipped={} total={}us max={}us",
            n.id, n.backend, n.generation, n.executed, n.skipped, n.total_us, n.max_us
        );
    }
    if let Some(it) = &report.iteration {
        eprintln!(
            "  loop mode={} rewinds={} pauses={} paused={:.1}ms",
            serde_json::to_string(&it.mode)
                .unwrap_or_default()
                .trim_matches('"'),
            it.rewinds,
            it.pauses,
            it.paused_ms
        );
    }
    for e in &report.live {
        eprintln!(
            "  live {:<12} {:<14} at cycle {:<4} {}{}{}",
            serde_json::to_string(&e.kind)
                .unwrap_or_default()
                .trim_matches('"'),
            e.node.as_deref().unwrap_or("-"),
            e.cycle,
            e.field
                .as_deref()
                .map(|f| format!("field={f} "))
                .unwrap_or_default(),
            if e.persisted { "persisted " } else { "" },
            e.message.as_deref().unwrap_or_default()
        );
    }
    for e in &report.replacements {
        eprintln!(
            "  replace {:<10} {:<12} at cycle {:<4} gen {} -> {} {}{}{}",
            e.node,
            serde_json::to_string(&e.kind)
                .unwrap_or_default()
                .trim_matches('"'),
            e.cycle,
            e.from_generation,
            e.to_generation
                .map(|g| g.to_string())
                .unwrap_or_else(|| "-".into()),
            e.code.map(|c| format!("[{c}] ")).unwrap_or_default(),
            e.preparation_ms
                .map(|p| format!("prep={p:.1}ms "))
                .unwrap_or_default(),
            e.cutover_us
                .map(|c| format!("cutover={c}us"))
                .unwrap_or_default(),
        );
    }
    if let Some(a) = &report.data_plane.arena {
        eprintln!(
            "  data plane: copiesIn={} copiesOut={} transformWrites={} zeroCopyHandoffs={} inUse={}",
            a.copies_in, a.copies_out, a.transform_writes, a.zero_copy_handoffs, a.in_use
        );
    }
}

/// Submits scripted update steps at the boundary before their cycle.
struct PlanDriver {
    control: ControlHandle,
    steps: Vec<(u64, PlannedCommand)>,
    last: std::time::Instant,
    cycle_ms: Vec<f64>,
}

impl Observer for PlanDriver {
    fn cycle_completed(&mut self, cycle: u64) {
        let now = std::time::Instant::now();
        self.cycle_ms.push((now - self.last).as_secs_f64() * 1e3);
        self.last = now;
        for (at, command) in &self.steps {
            if *at == cycle + 1 {
                command.submit(&self.control);
            }
        }
    }
}

fn load_plan(path: &Path, args: &PipelineArgs) -> Result<Vec<(u64, PlannedCommand)>, ExitCode> {
    let text =
        std::fs::read_to_string(path).map_err(|e| fail(2, format!("{}: {e}", path.display())))?;
    let base = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut plan_resolver = HostResolver::new(base);
    for root in resolver(args).module_roots() {
        plan_resolver = plan_resolver.with_module_root(root);
    }
    parse_update_plan(&text, &plan_resolver)
        .map_err(|e| fail(2, format!("{}: {e}", path.display())))
}

/// What `--verify` requires besides the always-on checks.
#[derive(Debug, Clone, Copy)]
struct Expectations {
    promotions: Option<usize>,
    rollbacks: Option<usize>,
    max_cutover_us: Option<u64>,
}

fn verify(report: &RunReport, services: &HostServices, expect: Expectations, json: bool) -> bool {
    use mvf_engine::{RecordedValue, ReplacementEventKind};
    let mut checks: Vec<(&str, bool, String)> = Vec::new();
    let normal = matches!(
        report.end,
        EndReason::CycleLimit { .. } | EndReason::SourceExhausted { .. }
    );
    checks.push((
        "normal-end",
        normal,
        serde_json::to_string(&report.end).unwrap_or_default(),
    ));

    let mut per_sink: std::collections::BTreeMap<String, Vec<(u64, u64)>> = Default::default();
    for r in services.recorder.records() {
        if let RecordedValue::Frame { sequence, .. } = r.value {
            per_sink
                .entry(format!("{}.{}", r.node, r.port))
                .or_default()
                .push((r.cycle, sequence));
        }
    }
    let expected: Vec<(u64, u64)> = (1..=report.cycles_completed).map(|c| (c, c)).collect();
    checks.push((
        "recorded-sink",
        !per_sink.is_empty(),
        format!("{} recording sink port(s)", per_sink.len()),
    ));
    for (sink, seen) in &per_sink {
        checks.push((
            "every-cycle-exactly-once-in-order",
            *seen == expected,
            format!(
                "{sink}: {} records for {} cycles",
                seen.len(),
                report.cycles_completed
            ),
        ));
    }
    let in_use = report.data_plane.arena.map(|a| a.in_use).unwrap_or(0);
    checks.push((
        "no-leaked-arena-slot",
        in_use == 0,
        format!("inUse={in_use}"),
    ));
    let count =
        |k: ReplacementEventKind| report.replacements.iter().filter(|e| e.kind == k).count();
    if let Some(n) = expect.promotions {
        let got = count(ReplacementEventKind::Promoted);
        checks.push(("promotions", got == n, format!("expected {n}, got {got}")));
    }
    if let Some(n) = expect.rollbacks {
        let got = count(ReplacementEventKind::RolledBack);
        checks.push(("rollbacks", got == n, format!("expected {n}, got {got}")));
    }
    if let Some(limit) = expect.max_cutover_us {
        let worst = report
            .replacements
            .iter()
            .filter_map(|e| e.cutover_us)
            .max()
            .unwrap_or(0);
        checks.push((
            "cutover-pause",
            worst <= limit,
            format!("max {worst} us (limit {limit} us)"),
        ));
    }
    let plc: Vec<u64> = services
        .recorder
        .records()
        .iter()
        .filter(|r| r.port == "plc")
        .map(|r| r.cycle)
        .collect();
    if !plc.is_empty() {
        let unique: std::collections::BTreeSet<u64> = plc.iter().copied().collect();
        checks.push((
            "plc-no-duplicate-commit",
            unique.len() == plc.len() && plc.len() as u64 == report.cycles_completed,
            format!(
                "{} commits for {} cycles",
                plc.len(),
                report.cycles_completed
            ),
        ));
    }
    if let Some(g) = gpu_context().filter(|_| report.nodes.iter().any(|n| n.backend == "compute")) {
        let m = g.metrics();
        checks.push((
            "no-leaked-device-memory",
            m.allocated == 0,
            format!("allocated={}", m.allocated),
        ));
    }
    let pass = checks.iter().all(|(_, ok, _)| *ok);
    if json {
        let list: Vec<_> = checks
            .iter()
            .map(|(name, ok, detail)| serde_json::json!({"check": name, "pass": ok, "detail": detail}))
            .collect();
        println!(
            "{}",
            serde_json::json!({ "verify": { "pass": pass, "checks": list } })
        );
    } else {
        for (name, ok, detail) in &checks {
            eprintln!(
                "  verify {:<36} {} {detail}",
                name,
                if *ok { "PASS" } else { "FAIL" }
            );
        }
        eprintln!("VERIFY {}", if pass { "PASS" } else { "FAIL" });
    }
    pass
}

/// What `run --manage` serves.
#[derive(Debug, Clone)]
struct ManageOptions {
    deadline_ms: Option<u64>,
    audit: Option<PathBuf>,
    preview: Vec<String>,
    /// Publish the run, and the outputs of these nodes.
    egress: Option<Vec<String>>,
    uploads: bool,
    trusted: Vec<String>,
    /// Show the TUI over the run (`run --tui`).
    tui: bool,
}

fn run(
    args: &PipelineArgs,
    mut options: RunOptions,
    json: bool,
    updates: Option<&Path>,
    expect: Option<Expectations>,
    manage: Option<ManageOptions>,
) -> ExitCode {
    let tui = manage.as_ref().is_some_and(|m| m.tui);
    if tui && let Err(e) = tui::interactive() {
        return fail(2, format!("--tui: {e}"));
    }
    let feed = manage.is_some().then(|| {
        mvf_management::Feed::new(
            mvf_management::RuntimeInfo {
                pipeline: String::new(),
                version: env!("CARGO_PKG_VERSION").into(),
                mode: if options.pipelined {
                    "pipelined"
                } else {
                    "serial"
                }
                .into(),
            },
            mvf_management::FeedConfig {
                deadline_us: manage
                    .as_ref()
                    .and_then(|m| m.deadline_ms)
                    .map(|ms| ms * 1000),
                ..mvf_management::FeedConfig::default()
            },
        )
    });
    let log_feed = feed.clone();
    // Events a node publishes are checked against the project's topics before anyone sees them.
    let topics = args.project.as_ref().map(|p| p.events.clone());
    let published_events = match events::Events::new(topics.unwrap_or_default()) {
        Ok(e) => e,
        Err(e) => return fail(2, format!("events: {e}")),
    };
    let subscribed = args.project.as_ref().is_some_and(|p| {
        !p.residents.is_empty() || p.events.iter().any(|t| !t.subscribers.is_empty())
    });
    if subscribed && options.pipelined {
        return fail(
            2,
            "events are delivered in serial mode only; run without pipelined mode",
        );
    }
    let router = published_events.router();
    let services = services_for(
        args,
        HostServices {
            events: Some(router),
            logs: Logs::streaming(move |e| {
                let e = &published_events.admit(e.clone());
                // Under --tui the logs are on the dashboard; printing would tear the screen.
                if !tui {
                    print_log(e, json);
                }
                if let Some(f) = &log_feed {
                    f.log(e);
                }
            }),
            ..HostServices::with_recorder(Recorder::streaming(move |r| {
                if !tui {
                    print_record(r, json);
                }
            }))
        },
    );
    let queue = options.pipelined.then(|| {
        options
            .queue
            .unwrap_or(mvf_engine::pipelined::DEFAULT_QUEUE)
    });
    // Slots the preview and egress threads may hold on to while the graph runs on.
    let held = manage.as_ref().map_or(0, |m| {
        let egress = m.egress.as_ref().is_some_and(|n| !n.is_empty());
        let frames = mvf_management::EgressConfig::default().frames_in_flight;
        m.preview.len() + if egress { frames } else { 0 }
    });
    let mut engine = match load_engine_for(args, &services, queue, held) {
        Ok(e) => e,
        Err(code) => return code,
    };
    let steps = match updates.map(|p| load_plan(p, args)).transpose() {
        Ok(s) => s.unwrap_or_default(),
        Err(code) => return code,
    };
    let cancel = CancellationToken::new();
    let handler_token = cancel.clone();
    // Ctrl+C requests a clean stop at the next cycle boundary.
    let _ = ctrlc::set_handler(move || handler_token.cancel());
    let mut driver = PlanDriver {
        control: engine.control(),
        steps,
        last: std::time::Instant::now(),
        cycle_ms: Vec::new(),
    };
    options.cancel = cancel.clone();
    // Management (#33): the endpoint opens before the run and closes after the final status.
    let mut egress = None;
    let mut managed = match &feed {
        Some(feed) => {
            let backends: Vec<(String, String)> = engine
                .stats()
                .into_iter()
                .map(|s| (s.id, s.backend))
                .collect();
            feed.set_topology(&mvf_management::Topology::of(engine.graph(), &backends));
            feed.watch_arena(services.arena_cell.clone());
            let m = manage.clone().unwrap_or(ManageOptions {
                audit: None,
                preview: Vec::new(),
                egress: None,
                uploads: false,
                trusted: Vec::new(),
                tui: false,
                deadline_ms: None,
            });
            let mut trusted = Vec::new();
            for t in &m.trusted {
                let id = if t.starts_with("ed25519:") {
                    t.clone()
                } else {
                    match std::fs::read_to_string(t) {
                        Ok(s) => s.trim().to_string(),
                        Err(e) => return fail(2, format!("--trust-signer {t}: {e}")),
                    }
                };
                if let Err(e) = mvf_management::upload::parse_key(&id) {
                    return fail(2, format!("--trust-signer {t}: {e}"));
                }
                trusted.push(id);
            }
            if !trusted.is_empty() && !m.uploads {
                return fail(2, "--trust-signer needs --allow-uploads");
            }
            let package = services
                .package_dir
                .clone()
                .unwrap_or_else(|| PathBuf::from("."));
            let audit = m
                .audit
                .clone()
                .unwrap_or_else(|| package.join(".mvf/audit.jsonl"));
            let published = m.egress.clone().unwrap_or_default();
            for (flag, nodes) in [("--preview", &m.preview), ("--egress-node", &published)] {
                if let Some(unknown) = nodes
                    .iter()
                    .find(|n| !engine.graph().nodes.iter().any(|g| &g.id == *n))
                {
                    return fail(2, format!("{flag}: no node `{unknown}` in this pipeline"));
                }
            }
            if m.egress.is_some() {
                let config = mvf_management::EgressConfig {
                    payload_nodes: published,
                    ..mvf_management::EgressConfig::default()
                };
                match mvf_management::EgressHub::start(config) {
                    Ok(hub) => {
                        egress = Some(mvf_management::EgressTap::new(hub.clone(), engine.graph()));
                        feed.enable_egress(hub);
                    }
                    Err(e) => return fail(2, format!("--egress: {e}")),
                }
            }
            if !m.preview.is_empty() {
                feed.enable_previews(mvf_management::PreviewConfig {
                    nodes: m.preview.clone(),
                    ..mvf_management::PreviewConfig::default()
                });
            }
            let control = mvf_management::Control {
                handle: engine.control(),
                cancel: cancel.clone(),
                resolver: std::sync::Arc::new(resolver(args)),
            };
            match mvf_management::Server::start(
                feed.clone(),
                mvf_management::ServerOptions {
                    control: Some(control),
                    audit: Some(audit.clone()),
                    uploads: m.uploads.then(|| mvf_management::UploadOptions {
                        trusted: trusted.clone(),
                        ..mvf_management::UploadOptions::new(
                            package.join(".mvf/staged"),
                            ".mvf/staged",
                        )
                    }),
                    ..mvf_management::ServerOptions::default()
                },
            ) {
                Ok(server) => {
                    eprintln!(
                        "  management endpoint: {} (audit: {}; previews: {}; egress: {}; uploads: {})",
                        server.endpoint(),
                        audit.display(),
                        if m.preview.is_empty() {
                            "none".to_string()
                        } else {
                            m.preview.join(", ")
                        },
                        match &m.egress {
                            None => "off".to_string(),
                            Some(n) if n.is_empty() => "state only".to_string(),
                            Some(n) => format!("state, and the outputs of {}", n.join(", ")),
                        },
                        match (m.uploads, trusted.len()) {
                            (false, _) => "off".to_string(),
                            (true, 0) => "allowed, unsigned".to_string(),
                            (true, n) => format!("signed by {n} trusted signer(s) only"),
                        }
                    );
                    let tap = mvf_management::Tap::new(
                        feed.clone(),
                        engine.graph().nodes.iter().map(|n| n.id.clone()),
                    );
                    Some((server, tap))
                }
                Err(e) => return fail(2, format!("--manage: {e}")),
            }
        }
        None => None,
    };
    // `run --tui`: the dashboard is a management client of this very runtime. Quitting it stops the
    // run; a crash in it restores the terminal and leaves the run going.
    let dashboard = match &managed {
        Some((server, _)) if tui => {
            let endpoint = server.endpoint().to_string();
            let stop = cancel.clone();
            let discover: tui::Discover = std::sync::Arc::new(move || Ok(endpoint.clone()));
            std::thread::Builder::new()
                .name("mvf-tui".into())
                .spawn(move || {
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        tui::run(discover, Some(Box::new(move || stop.cancel())))
                    }))
                    .unwrap_or_else(|_| Err("the TUI crashed; the run went on without it".into()))
                })
                .ok()
        }
        _ => None,
    };
    // Nodes without ports run beside the graph: up before it, so they miss nothing it publishes,
    // and down after it, so they get its last events.
    let residents = match start_residents(args, &services, &cancel) {
        Ok(r) => r,
        Err(e) => return fail(1, e),
    };
    let report = match &mut managed {
        Some((_, tap)) => {
            let mut tee = mvf_management::Tee::new(&mut driver, tap);
            let report = match &mut egress {
                Some(e) => engine.run(&options, &mut mvf_management::Tee::new(&mut tee, e)),
                None => engine.run(&options, &mut tee),
            };
            tap.finish(&report);
            if let Some(e) = &mut egress {
                e.finish(&report);
            }
            if let Some(hub) = feed.as_ref().and_then(|f| f.egress()) {
                hub.drain(std::time::Duration::from_millis(500));
                let s = hub.stats();
                eprintln!(
                    "  egress: {} records published, {} dropped, {} payloads left out",
                    s.published, s.dropped, s.payloads_dropped
                );
            }
            report
        }
        None => engine.run(&options, &mut driver),
    };
    stop_residents(residents, &cancel);
    // The dashboard keeps showing the final state until the operator leaves it.
    if let Some(Ok(Err(e))) = dashboard.map(|d| d.join()) {
        eprintln!("mvf: {e}");
    }
    drop(managed);
    print_report(&report, json);
    print_metrics(&report, &mut driver.cycle_ms, json);
    if let Some(expect) = expect
        && !verify(&report, &services, expect, json)
    {
        return ExitCode::from(3);
    }
    match report.end {
        EndReason::NodeFailed { .. } | EndReason::StartFailed { .. } => ExitCode::from(1),
        _ => ExitCode::SUCCESS,
    }
}

/// Cycle latency percentiles, throughput and GPU counters of a run.
fn print_metrics(report: &RunReport, cycle_ms: &mut [f64], json: bool) {
    // The first cycle includes lazy start-up (pipeline compilation, arena creation).
    let steady = if cycle_ms.len() > 1 {
        &mut cycle_ms[1..]
    } else {
        cycle_ms
    };
    steady.sort_by(|a, b| a.total_cmp(b));
    let pct = |p: f64| {
        steady
            .get(((steady.len().max(1) - 1) as f64 * p).round() as usize)
            .copied()
            .unwrap_or(0.0)
    };
    let fps = if report.cycles_ms > 0.0 {
        report.cycles_completed as f64 / (report.cycles_ms / 1e3)
    } else {
        0.0
    };
    let computed = report.nodes.iter().any(|n| n.backend == "compute");
    let gpu = computed
        .then(gpu_context)
        .flatten()
        .map(|g| (g.info().name.clone(), g.metrics()));
    let metrics = serde_json::json!({
        "cycleMs": { "p50": pct(0.5), "p95": pct(0.95), "p99": pct(0.99), "max": pct(1.0) },
        "fps": fps,
        "gpu": gpu.as_ref().map(|(name, m)| serde_json::json!({ "adapter": name, "counters": m })),
    });
    if json {
        println!("{}", serde_json::json!({ "metrics": metrics }));
    } else {
        eprintln!(
            "  cycle ms p50={:.3} p95={:.3} p99={:.3} max={:.3}  fps={fps:.1}",
            pct(0.5),
            pct(0.95),
            pct(0.99),
            pct(1.0)
        );
        if let Some((name, m)) = gpu {
            eprintln!("  gpu {name}: {m:?}");
        }
    }
}

fn host() -> ExitCode {
    let out = serde_json::json!({
        "builtins": mvf_engine::builtins::builtin_names(),
        "backends": host_backends().capabilities(),
    });
    println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
    ExitCode::SUCCESS
}
