//! A project: the one `mvf.yaml` a user writes, compiled to the typed pipeline the engine runs.
//!
//! Nothing here runs a graph. The nodes declare their own ports and config (the SDK prints them,
//! `node.yaml` overrides), `flow` is turned into typed edges, and the result goes through the same
//! validation as any other pipeline.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use mvf_contract::{Channel, ContractError, Enforcement, NodeContract, parse_contract, yaml};
use mvf_engine::HostResolver;
use mvf_events::{Kind, Overflow, Topic};
use mvf_graph::{
    ContractResolver, FailureMode, FailurePolicy, FailurePolicySpec, PipelineDocument,
};
use mvf_worker::NodeEnv;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::events::Events;
use super::pyenv;

/// The project file.
pub const PROJECT_FILE: &str = "mvf.yaml";

/// A node's Python file.
const PYTHON_ENTRY: &str = "main.py";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct File {
    name: String,
    version: String,
    nodes: BTreeMap<String, Map<String, Value>>,
    flow: Vec<String>,
    #[serde(default)]
    volumes: Vec<Value>,
    /// Run settings, as in a pipeline (`maxCycles`, `checkpoint`, …).
    #[serde(default)]
    run: Option<Value>,
    /// Who may watch. Nothing is published without it.
    #[serde(default)]
    egress: Option<Egress>,
    /// Topics nodes may publish to (#21).
    #[serde(default)]
    events: BTreeMap<String, EventTopic>,
    /// What the host must have (driver, …); written into the bundle.
    #[serde(default)]
    requires: BTreeMap<String, String>,
}

/// A device's own config, outside the bundle: `nodes.<node>.config`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Site {
    #[serde(default)]
    nodes: BTreeMap<String, SiteNode>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SiteNode {
    #[serde(default)]
    config: Map<String, Value>,
}

/// One topic of the `events` section.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct EventTopic {
    /// `event` (something happened) or `state` (the latest value, one publisher).
    #[serde(default)]
    kind: EventKind,
    publishers: Vec<String>,
    /// Nodes that receive it; each needs a handler (Python `subscribe`).
    #[serde(default)]
    subscribers: Vec<String>,
    /// JSON Schema every payload is checked against (default: any object).
    #[serde(default)]
    schema: Option<Value>,
    /// JSON Schema of the answer to a `request` (default: anything).
    #[serde(default)]
    reply: Option<Value>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
enum EventKind {
    #[default]
    Event,
    State,
    Request,
}

/// The declared topics as the router takes them; every publisher and subscriber has to be a node.
fn topics(
    declared: &BTreeMap<String, EventTopic>,
    nodes: &BTreeMap<String, Map<String, Value>>,
) -> Result<Vec<Topic>, String> {
    declared
        .iter()
        .map(|(name, topic)| {
            let mut ends = topic.publishers.iter().chain(&topic.subscribers);
            if let Some(unknown) = ends.find(|p| !nodes.contains_key(*p)) {
                return Err(format!(
                    "topic `{name}`: the project has no node `{unknown}`"
                ));
            }
            Ok(Topic {
                name: name.clone(),
                kind: match topic.kind {
                    EventKind::Event => Kind::Event,
                    EventKind::State => Kind::State,
                    EventKind::Request => Kind::Request,
                },
                reply: topic.reply.clone(),
                schema: topic
                    .schema
                    .clone()
                    .unwrap_or_else(|| json!({"type": "object"})),
                publishers: topic.publishers.iter().cloned().collect(),
                subscribers: topic.subscribers.iter().cloned().collect(),
                overflow: Overflow::default(),
            })
        })
        .collect()
}

/// The `egress` section: which outputs a run may publish on its local endpoint.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Egress {
    /// Nodes whose outputs may leave the runtime; every node's state does.
    #[serde(default)]
    pub nodes: Vec<String>,
}

/// Contracts the project's nodes declared, in front of the host's builtins.
#[derive(Debug)]
pub struct ProjectResolver {
    contracts: BTreeMap<String, (String, NodeContract)>,
    host: HostResolver,
}

impl ContractResolver for ProjectResolver {
    fn builtin(&self, name: &str) -> Option<NodeContract> {
        self.host.builtin(name)
    }

    fn file(&self, path: &str) -> Result<(String, NodeContract), ContractError> {
        self.host.file(path)
    }

    fn module(&self, id: &str) -> Result<(String, NodeContract), ContractError> {
        match self.contracts.get(id) {
            Some(found) => Ok(found.clone()),
            None => self.host.module(id),
        }
    }
}

/// A compiled project.
#[derive(Debug)]
pub struct Compiled {
    /// The pipeline document.
    pub pipeline: PipelineDocument,
    /// Resolves the pipeline's nodes.
    pub resolver: ProjectResolver,
    /// The environment of every node that is a program.
    pub node_env: BTreeMap<String, NodeEnv>,
    /// The `egress` section.
    pub egress: Option<Egress>,
    /// The `events` section: the topics nodes may publish to.
    pub events: Vec<Topic>,
    /// Nodes without ports that take part in events: not in the graph, run beside it.
    pub residents: Vec<Resident>,
    /// The project's version.
    pub version: String,
    /// The `requires` section.
    pub requires: BTreeMap<String, String>,
    /// Entry point of every node with a `path`, relative to the project.
    pub entries: BTreeMap<String, String>,
    /// How long the line may take to become ready.
    pub ready_seconds: u64,
}

/// A node without ports: it has no place in the graph and lives by events alone.
#[derive(Debug, Clone)]
pub struct Resident {
    pub id: String,
    /// The virtual file the backend resolves the entry against.
    pub source: String,
    /// A worker contract with no ports.
    pub contract: NodeContract,
    pub config: Map<String, Value>,
    /// What to do when it dies; without one the line carries on without it.
    pub on_error: Option<FailurePolicy>,
}

/// Whether `path` names a project (a directory, or an `mvf.yaml`) rather than a pipeline file.
pub fn file_of(path: &Path) -> Option<PathBuf> {
    if path.is_dir() {
        return Some(path.join(PROJECT_FILE));
    }
    (path.file_name()? == PROJECT_FILE).then(|| path.to_path_buf())
}

/// One mistake: where it is, a stable code, and what to do.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Diagnostic {
    pub file: String,
    pub line: usize,
    pub code: String,
    pub message: String,
}

/// Every mistake found, printed as `file:line: what; how to fix it [code]`.
#[derive(Debug)]
pub struct Diagnostics(pub Vec<Diagnostic>);

impl std::fmt::Display for Diagnostics {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let lines: Vec<String> = self
            .0
            .iter()
            .map(|d| format!("{}:{}: {} [{}]", d.file, d.line, d.message, d.code))
            .collect();
        f.write_str(&lines.join("\n"))
    }
}

impl From<Diagnostics> for String {
    fn from(d: Diagnostics) -> String {
        d.to_string()
    }
}

/// A mistake that is not at a place inside the file.
fn whole(file: &Path, code: &str, message: impl std::fmt::Display) -> Diagnostics {
    Diagnostics(vec![Diagnostic {
        file: file.display().to_string(),
        line: 1,
        code: code.into(),
        message: message.to_string(),
    }])
}

struct Report<'a> {
    file: &'a Path,
    text: &'a str,
    errors: Vec<Diagnostic>,
}

impl Report<'_> {
    fn at(&mut self, path: &[&str], code: &str, message: impl std::fmt::Display) {
        // The value itself may be what is missing: fall back to the closest line that exists.
        let line = (0..=path.len())
            .rev()
            .find_map(|n| yaml::line_of(self.text, &path[..n]))
            .unwrap_or(1);
        self.errors.push(Diagnostic {
            file: self.file.display().to_string(),
            line,
            code: code.into(),
            message: message.to_string(),
        });
    }

    fn done(&mut self) -> Result<(), Diagnostics> {
        if self.errors.is_empty() {
            Ok(())
        } else {
            Err(Diagnostics(std::mem::take(&mut self.errors)))
        }
    }
}

/// What a node says about itself (`mvf_sdk`, or a program answering `MVF_DESCRIBE=1`).
#[derive(Debug, Deserialize)]
struct Declaration {
    #[serde(default)]
    inputs: Vec<Port>,
    #[serde(default)]
    outputs: Vec<Port>,
    /// Absent: the program declares no config, so it is passed through unchecked.
    config: Option<BTreeMap<String, Field>>,
    #[serde(default)]
    source: bool,
    /// Topics the program has a handler for.
    #[serde(default)]
    subscribes: Vec<String>,
    #[serde(flatten)]
    types: Types,
}

/// The payload types a program declares, as JSON Schema by topic.
#[derive(Debug, Default, Deserialize)]
struct Types {
    /// What it publishes or asks.
    #[serde(default)]
    publishes: BTreeMap<String, Value>,
    /// What its handlers take.
    #[serde(default)]
    expects: BTreeMap<String, Value>,
    /// What its handlers answer.
    #[serde(default)]
    replies: BTreeMap<String, Value>,
}

#[derive(Debug, Deserialize)]
struct Port {
    name: String,
    #[serde(rename = "type")]
    kind: String,
    #[serde(default = "yes")]
    required: bool,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct Field {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    required: bool,
}

impl Field {
    fn accepts(&self, value: &Value) -> bool {
        match self.kind.as_str() {
            "number" => value.is_number(),
            "integer" => value.is_i64() || value.is_u64(),
            "string" => value.is_string(),
            "boolean" => value.is_boolean(),
            _ => true,
        }
    }
}

/// Asks the node program for its declaration.
fn declaration(mut command: Command) -> Result<Declaration, String> {
    let out = command
        .stdin(Stdio::null())
        .output()
        .map_err(|e| e.to_string())?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    let tail = || {
        let lines: Vec<&str> = stderr.lines().collect();
        lines[lines.len().saturating_sub(12)..].join("\n")
    };
    if !out.status.success() {
        return Err(format!("it failed ({}):\n{}", out.status, tail()));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str(text.lines().last().unwrap_or_default()).map_err(|e| {
        format!(
            "it did not print a declaration ({e}); add `node.yaml`\n{}",
            tail()
        )
    })
}

fn contract_of(id: &str, version: &str, d: &Declaration, runtime: &str, entry: &str) -> Value {
    let port = |p: &Port, input: bool| {
        let mut v = json!({ "name": p.name, "channel": "data", "type": p.kind });
        if input && !p.required {
            v["required"] = json!(false);
        }
        v
    };
    let mut ports = Map::new();
    if !d.inputs.is_empty() {
        ports.insert(
            "inputs".into(),
            d.inputs.iter().map(|p| port(p, true)).collect(),
        );
    }
    if !d.outputs.is_empty() {
        ports.insert(
            "outputs".into(),
            d.outputs.iter().map(|p| port(p, false)).collect(),
        );
    }
    json!({
        "apiVersion": "mvf.dev/v1alpha1",
        "kind": "NodeContract",
        "metadata": { "id": id, "version": version },
        "spec": {
            "ports": ports,
            "artifacts": [ { "backend": "worker", "runtime": runtime, "entry": entry } ],
            "lifecycle": { "readinessTimeoutMs": 60000 },
        },
    })
}

/// One node of the project, resolved.
struct Node {
    /// `None` for a primitive: its ports depend on the edges.
    contract: Option<NodeContract>,
    loops: bool,
}

struct Builder<'a> {
    dir: PathBuf,
    file: &'a File,
    report: Report<'a>,
    contracts: BTreeMap<String, (String, NodeContract)>,
    node_env: BTreeMap<String, NodeEnv>,
    entries: BTreeMap<String, String>,
    types: BTreeMap<String, Types>,
    residents: Vec<Resident>,
    /// The interpreter and SDK, looked for once.
    python: Option<Result<(OsString, PathBuf), String>>,
}

impl Builder<'_> {
    fn python(&mut self) -> Result<(OsString, PathBuf), String> {
        let dir = &self.dir;
        self.python
            .get_or_insert_with(|| Ok((pyenv::interpreter(dir)?, pyenv::sdk(dir)?)))
            .clone()
    }

    /// The contract and environment of a node with a `path`.
    fn program(
        &mut self,
        id: &str,
        path: &str,
        run: Option<&str>,
        config: &Map<String, Value>,
    ) -> Option<NodeContract> {
        let at = ["nodes", id, "path"];
        if !mvf_contract::validate::is_safe_relative_path(path) {
            self.report.at(
                &at,
                "project.path-outside",
                format!("`{path}` leaves the project; use a relative path inside it"),
            );
            return None;
        }
        let home = self.dir.join(path);
        if !home.is_dir() {
            self.report.at(
                &at,
                "project.node-missing",
                format!("node `{id}`: there is no directory `{path}`; create it or correct `path`"),
            );
            return None;
        }
        let entry = match run {
            Some(run) => {
                let with_suffix = format!("{run}{}", std::env::consts::EXE_SUFFIX);
                if home.join(run).is_file() {
                    run.to_string()
                } else if home.join(&with_suffix).is_file() {
                    with_suffix
                } else {
                    self.report.at(
                        &["nodes", id, "run"],
                        "project.file-missing",
                        format!("node `{id}`: there is no file `{path}/{run}`; build it first or correct `run`"),
                    );
                    return None;
                }
            }
            None if home.join(PYTHON_ENTRY).is_file() => PYTHON_ENTRY.to_string(),
            None => {
                self.report.at(
                    &at,
                    "project.file-missing",
                    format!("node `{id}`: `{path}` has no `{PYTHON_ENTRY}`; add it, or name the program with `run`"),
                );
                return None;
            }
        };
        let python = entry.ends_with(".py");
        let mut env = NodeEnv {
            env: vec![("MVF_PROJECT_DIR".into(), self.dir.clone().into())],
            ..NodeEnv::default()
        };
        if python {
            let prepared = self.python().and_then(|(interpreter, sdk)| {
                let venv = self.dir.join(".mvf").join("env").join(id);
                let site = pyenv::prepare(&interpreter, &home, &venv)?;
                Ok((interpreter, sdk, site))
            });
            match prepared {
                Ok((interpreter, sdk, site)) => {
                    env.python = Some(interpreter);
                    env.python_path = site.into_iter().chain([sdk]).collect();
                }
                Err(e) => {
                    self.report
                        .at(&at, "python.environment", format!("node `{id}`: {e}"));
                    return None;
                }
            }
        }
        // The virtual file the engine resolves `entry` against.
        let source = home.join("mvf.node").display().to_string();
        let written = home.join("node.yaml");
        let contract = if written.is_file() {
            std::fs::read_to_string(&written)
                .map_err(|e| e.to_string())
                .and_then(|t| parse_contract(&t).map_err(|e| e.to_string()))
                .map(|mut c| {
                    c.metadata.id = id.to_string();
                    c
                })
                .map_err(|e| format!("{}: {e}", written.display()))
        } else {
            let command = if python {
                let mut c = Command::new(env.python.clone().unwrap_or_default());
                c.args(["-m", "mvf_sdk.host"])
                    .arg(home.join(&entry))
                    .arg("--describe")
                    .env(
                        "PYTHONPATH",
                        std::env::join_paths(&env.python_path).unwrap_or_default(),
                    );
                c
            } else {
                let mut c = Command::new(home.join(&entry));
                c.env("MVF_DESCRIBE", "1");
                c
            };
            declaration(command).and_then(|d| {
                self.check_config(id, &d, config);
                self.check_handlers(id, &d);
                let types = Types {
                    publishes: d.types.publishes.clone(),
                    expects: d.types.expects.clone(),
                    replies: d.types.replies.clone(),
                };
                self.types.insert(id.to_string(), types);
                let runtime = if python { "python-node" } else { "executable" };
                let mut contract = contract_of(id, &self.file.version, &d, runtime, &entry);
                let resident =
                    !d.source && d.inputs.is_empty() && d.outputs.is_empty() && self.takes_part(id);
                // A contract must have a port; a resident's is parsed with one and then removed.
                if resident {
                    contract["spec"]["ports"] = json!({
                        "inputs": [{ "name": "none", "channel": "data", "type": "json" }]
                    });
                }
                parse_contract(&contract.to_string())
                    .map(|mut c| {
                        if resident {
                            c.spec.ports.inputs.clear();
                        }
                        c
                    })
                    .map_err(|e| e.to_string())
            })
        };
        match contract {
            Ok(contract) => {
                self.contracts
                    .insert(id.to_string(), (source, contract.clone()));
                self.node_env.insert(id.to_string(), env);
                self.entries
                    .insert(id.to_string(), format!("{path}/{entry}"));
                Some(contract)
            }
            Err(e) => {
                self.report
                    .at(&at, "project.declaration", format!("node `{id}`: {e}"));
                None
            }
        }
    }

    /// What to do when a node without ports dies: its own `onError`, else the run's for nodes
    /// when that restarts. Without either, the line carries on without it, as it always has.
    fn resident_policy(&mut self, id: &str, spec: &Map<String, Value>) -> Option<FailurePolicy> {
        let parse = |v: &Value| serde_json::from_value::<FailurePolicySpec>(v.clone());
        if let Some(own) = spec.get("onError") {
            return match parse(own) {
                Ok(policy) => {
                    let policy = policy.policy();
                    if policy.fallback.is_some() {
                        self.report.at(
                            &["nodes", id, "onError"],
                            "events.resident",
                            format!("node `{id}` has no ports, so it has no fallback"),
                        );
                    }
                    Some(policy)
                }
                Err(e) => {
                    self.report.at(
                        &["nodes", id, "onError"],
                        "events.resident",
                        format!("node `{id}`: onError: {e}"),
                    );
                    None
                }
            };
        }
        let run = self.file.run.as_ref()?.get("onError")?.get("nodes")?;
        let policy = parse(run).ok()?.policy();
        (policy.mode == FailureMode::Restart).then_some(policy)
    }

    /// What the programs say they send and take has to agree with the topics, and, where a topic
    /// declares no schema, with each other. Payloads are still checked when they are published.
    fn check_types(&mut self) {
        let topics = &self.file.events;
        let mut found = Vec::new();
        for (id, types) in &self.types {
            let mut fail = |at: [&str; 3], code, message: String| {
                found.push((at.map(str::to_string), code, message));
            };
            let declared = [
                ("publishes", &types.publishes),
                ("expects", &types.expects),
                ("replies", &types.replies),
            ];
            for (what, schemas) in declared {
                for (topic, schema) in schemas {
                    if let Err(e) = mvf_graph::values::validate_schema(schema) {
                        let message = format!("node `{id}`: {what} `{topic}`: {e}");
                        fail(["nodes", id, "path"], "events.type", message);
                    }
                }
            }
            for (name, sent) in &types.publishes {
                let Some(topic) = topics.get(name).filter(|t| t.publishers.contains(id)) else {
                    let message = format!(
                        "node `{id}` publishes `{name}`; add it to that topic's `publishers`"
                    );
                    fail(["nodes", id, "path"], "events.not-publisher", message);
                    continue;
                };
                // Without a schema of its own a topic takes any object.
                let object = json!({"type": "object"});
                let taken = topic.schema.as_ref().unwrap_or(&object);
                if let Err(why) = mvf_events::fits(sent, taken, "$") {
                    let message = format!("node `{id}` publishes another type on `{name}`: {why}");
                    fail(["events", name, "publishers"], "events.type", message);
                }
            }
            for (name, taken) in &types.expects {
                let Some(topic) = topics.get(name) else {
                    continue;
                };
                let senders: Vec<(&str, &Value)> = match &topic.schema {
                    Some(schema) => vec![("the topic", schema)],
                    None => topic
                        .publishers
                        .iter()
                        .filter_map(|p| Some((p.as_str(), self.types.get(p)?.publishes.get(name)?)))
                        .collect(),
                };
                for (sender, sent) in senders {
                    if let Err(why) = mvf_events::fits(sent, taken, "$") {
                        let message = format!(
                            "node `{id}` expects another type on `{name}` than {sender} sends: {why}"
                        );
                        fail(["events", name, "subscribers"], "events.type", message);
                    }
                }
            }
            for (name, sent) in &types.replies {
                let reply = topics.get(name).and_then(|t| t.reply.as_ref());
                if let Some(Err(why)) = reply.map(|taken| mvf_events::fits(sent, taken, "$")) {
                    let message = format!("node `{id}` answers `{name}` with another type: {why}");
                    fail(["events", name, "reply"], "events.type", message);
                }
            }
        }
        for (at, code, message) in found {
            self.report.at(&[&at[0], &at[1], &at[2]], code, message);
        }
    }

    /// `resources` of a program node: limits its process is held to.
    fn limited(
        &mut self,
        id: &str,
        mut contract: NodeContract,
        written: &Value,
    ) -> Option<NodeContract> {
        let at = ["nodes", id, "resources"];
        let known = ["memoryMib", "cpuMillis", "pids"];
        let limits = written.as_object().filter(|o| {
            !o.is_empty()
                && o.iter()
                    .all(|(k, v)| known.contains(&k.as_str()) && v.as_u64().is_some_and(|n| n > 0))
        });
        let Some(limits) = limits else {
            let why = format!(
                "node `{id}`: `resources` takes whole numbers above zero for {}",
                known.join(", ")
            );
            self.report.at(&at, "project.resources", why);
            return Some(contract);
        };
        let resources = &mut contract.spec.resources;
        let number = |key: &str| limits.get(key).and_then(Value::as_u64);
        resources.memory_mib = number("memoryMib").or(resources.memory_mib);
        resources.cpu_millis = number("cpuMillis").or(resources.cpu_millis);
        resources.pids = number("pids").or(resources.pids);
        resources.enforcement = Enforcement::Required;
        if let Some(entry) = self.contracts.get_mut(id) {
            entry.1 = contract.clone();
        }
        Some(contract)
    }

    fn takes_part(&self, id: &str) -> bool {
        let id = id.to_string();
        self.file
            .events
            .values()
            .any(|t| t.publishers.contains(&id) || t.subscribers.contains(&id))
    }

    /// Every subscription needs a handler and every handler a subscription: otherwise mail is
    /// silently missing.
    fn check_handlers(&mut self, id: &str, d: &Declaration) {
        let listed: Vec<&String> = self
            .file
            .events
            .iter()
            .filter(|(_, t)| t.subscribers.iter().any(|s| s == id))
            .map(|(name, _)| name)
            .collect();
        for topic in &listed {
            if !d.subscribes.contains(topic) {
                self.report.at(
                    &["events", topic, "subscribers"],
                    "events.no-handler",
                    format!(
                        "node `{id}` subscribes to `{topic}` but has no handler for it: \
                         `subscribe(\"{topic}\")` in the SDK it is written with"
                    ),
                );
            }
        }
        for topic in &d.subscribes {
            if !listed.contains(&topic) {
                self.report.at(
                    &["nodes", id],
                    "events.not-subscribed",
                    format!("node `{id}` handles `{topic}`; add it to that topic's `subscribers`"),
                );
            }
        }
    }

    fn check_config(&mut self, id: &str, d: &Declaration, config: &Map<String, Value>) {
        let Some(fields) = &d.config else { return };
        for (key, value) in config {
            let at = ["nodes", id, "config", key.as_str()];
            match fields.get(key) {
                None => {
                    let known: Vec<&str> = fields.keys().map(String::as_str).collect();
                    self.report.at(
                        &at,
                        "config.unknown",
                        format!(
                            "node `{id}` has no config `{key}`; it takes: {}",
                            if known.is_empty() {
                                "nothing".into()
                            } else {
                                known.join(", ")
                            }
                        ),
                    );
                }
                Some(field) if !field.accepts(value) => self.report.at(
                    &at,
                    "config.type",
                    format!("node `{id}`: `{key}` must be a {}, not {value}", field.kind),
                ),
                Some(_) => {}
            }
        }
        for (key, field) in fields {
            if field.required && !config.contains_key(key) {
                self.report.at(
                    &["nodes", id, "config"],
                    "config.required",
                    format!("node `{id}` needs `config: {{ {key}: <{}> }}`", field.kind),
                );
            }
        }
    }

    /// Resolves every node and returns its pipeline form.
    fn nodes(&mut self) -> (Vec<Value>, BTreeMap<String, Node>) {
        let mut specs = Vec::new();
        let mut nodes = BTreeMap::new();
        for (id, spec) in &self.file.nodes {
            let mut spec = spec.clone();
            let path = spec.remove("path");
            let run = spec.remove("run");
            let primitive = spec.get("primitive").and_then(Value::as_str);
            let loops = primitive == Some("loop");
            let contract = match (path.as_ref().and_then(Value::as_str), primitive) {
                (Some(path), _) => {
                    let config = spec
                        .get("config")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default();
                    let run = run.as_ref().and_then(Value::as_str);
                    let limits = spec.remove("resources");
                    let mut contract = self.program(id, path, run, &config);
                    if let Some(limits) = limits {
                        contract = contract.and_then(|c| self.limited(id, c, &limits));
                    }
                    spec.insert("module".into(), json!(id));
                    contract
                }
                (None, Some(_)) => None,
                (None, None) => match spec.get("builtin").and_then(Value::as_str) {
                    Some(name) => HostResolver::new(&self.dir).builtin(name),
                    None => {
                        self.report.at(
                            &["nodes", id],
                            "project.node-kind",
                            format!("node `{id}` needs `path`, `builtin` or `primitive`"),
                        );
                        None
                    }
                },
            };
            spec.insert("id".into(), json!(id));
            let resident = contract
                .as_ref()
                .filter(|c| c.spec.ports.inputs.is_empty() && c.spec.ports.outputs.is_empty());
            if resident.is_some()
                && let Some(key) = spec
                    .keys()
                    .find(|k| !["id", "module", "config", "onError"].contains(&k.as_str()))
            {
                self.report.at(
                    &["nodes", id, key],
                    "events.resident",
                    format!("node `{id}` has no ports, so it is not in the graph: `{key}` does not apply to it"),
                );
            }
            match (resident, self.contracts.get(id)) {
                (Some(contract), Some((source, _))) => {
                    let source = source.clone();
                    let on_error = self.resident_policy(id, &spec);
                    self.residents.push(Resident {
                        on_error,
                        id: id.clone(),
                        source,
                        contract: contract.clone(),
                        config: spec
                            .get("config")
                            .and_then(Value::as_object)
                            .cloned()
                            .unwrap_or_default(),
                    });
                }
                _ => specs.push(Value::Object(spec)),
            }
            nodes.insert(id.clone(), Node { contract, loops });
        }
        (specs, nodes)
    }
}

/// The ports on one side of a connection: `(name, channel, type)`.
fn ports(node: &Node, output: bool) -> Option<Vec<(String, Channel, String)>> {
    let contract = node.contract.as_ref()?;
    let list = if output {
        &contract.spec.ports.outputs
    } else {
        &contract.spec.ports.inputs
    };
    Some(
        list.iter()
            .map(|p| {
                let kind = serde_json::to_value(p.port_type)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default();
                (p.name.clone(), p.channel, kind)
            })
            .collect(),
    )
}

fn describe_ports(list: &[(String, Channel, String)]) -> String {
    if list.is_empty() {
        return "none".into();
    }
    list.iter()
        .map(|(name, _, kind)| format!("{name} ({kind})"))
        .collect::<Vec<_>>()
        .join(", ")
}

enum Edge {
    Data(String, String),
    Control(String, String),
    Loop(String, String),
}

/// One `from -> to` of the flow. Never guesses: the pair of ports must be the only one that fits.
fn connect(
    nodes: &BTreeMap<String, Node>,
    from: &str,
    to: &str,
) -> Result<Edge, (&'static str, String)> {
    let split = |end: &str| match end.split_once('.') {
        Some((node, port)) => (node.to_string(), Some(port.to_string())),
        None => (end.to_string(), None),
    };
    let ((a, out), (b, input)) = (split(from), split(to));
    let find = |id: &str| {
        nodes.get(id).ok_or_else(|| {
            let known: Vec<&str> = nodes.keys().map(String::as_str).collect();
            (
                "flow.unknown-node",
                format!(
                    "there is no node `{id}`; the nodes are: {}",
                    known.join(", ")
                ),
            )
        })
    };
    let (source, target) = (find(&a)?, find(&b)?);
    if target.loops {
        return Ok(Edge::Loop(a, b));
    }
    let (outputs, inputs) = (ports(source, true), ports(target, false));
    // A primitive names its ports after its edges, so they have to be written out.
    let named = |port: &Option<String>, node: &str| {
        port.clone().ok_or_else(|| {
            (
                "flow.port",
                format!("write the port of `{node}`, as in `{node}.<port>`"),
            )
        })
    };
    let pick =
        |list: &[(String, Channel, String)], port: &Option<String>, node: &str, side: &str| {
            match port {
                Some(p) => {
                    let found: Vec<_> = list.iter().filter(|x| &x.0 == p).cloned().collect();
                    if found.is_empty() {
                        Err((
                            "flow.port",
                            format!(
                                "`{node}` has no {side} `{p}`; it has: {}",
                                describe_ports(list)
                            ),
                        ))
                    } else {
                        Ok(found)
                    }
                }
                None => Ok(list.to_vec()),
            }
        };
    let (from_port, to_port, channel) = match (outputs, inputs) {
        (Some(outputs), Some(inputs)) => {
            let outs = pick(&outputs, &out, &a, "output")?;
            let ins = pick(&inputs, &input, &b, "input")?;
            let fits: Vec<_> = outs
                .iter()
                .flat_map(|o| ins.iter().map(move |i| (o, i)))
                .filter(|(o, i)| o.1 == i.1 && o.2 == i.2)
                .collect();
            match fits.as_slice() {
                [(o, i)] => (o.0.clone(), i.0.clone(), o.1),
                [] => {
                    return Err((
                        "flow.no-fit",
                        format!(
                            "no output of `{a}` fits an input of `{b}`: `{a}` gives {}; `{b}` takes {}",
                            describe_ports(&outs),
                            describe_ports(&ins)
                        ),
                    ));
                }
                many => {
                    let list: Vec<String> = many
                        .iter()
                        .map(|(o, i)| format!("`{a}.{} -> {b}.{}`", o.0, i.0))
                        .collect();
                    return Err((
                        "flow.ambiguous",
                        format!(
                            "`{a} -> {b}` is ambiguous; write one of {}",
                            list.join(", ")
                        ),
                    ));
                }
            }
        }
        (Some(outputs), None) => {
            let outs = pick(&outputs, &out, &a, "output")?;
            let [o] = outs.as_slice() else {
                return Err((
                    "flow.port",
                    format!("write which output of `{a}`: {}", describe_ports(&outs)),
                ));
            };
            (o.0.clone(), named(&input, &b)?, o.1)
        }
        (None, Some(inputs)) => {
            let ins = pick(&inputs, &input, &b, "input")?;
            let [i] = ins.as_slice() else {
                return Err((
                    "flow.port",
                    format!("write which input of `{b}`: {}", describe_ports(&ins)),
                ));
            };
            (named(&out, &a)?, i.0.clone(), i.1)
        }
        (None, None) => (named(&out, &a)?, named(&input, &b)?, Channel::Data),
    };
    let (from, to) = (format!("{a}.{from_port}"), format!("{b}.{to_port}"));
    Ok(match channel {
        Channel::Control => Edge::Control(from, to),
        Channel::Data => Edge::Data(from, to),
    })
}

/// Puts the device's config over the project's. The result is checked like any config.
fn overlay(project: &mut File, site: &Path) -> Result<(), String> {
    let text = std::fs::read_to_string(site).map_err(|e| format!("{}: {e}", site.display()))?;
    let parsed: Site = yaml::from_str(&text, &yaml::YamlLimits::default())
        .map_err(|e| format!("{}: {e}", site.display()))?;
    let known = project.nodes.keys().cloned().collect::<Vec<_>>().join(", ");
    for (id, node) in parsed.nodes {
        let spec = project.nodes.get_mut(&id).ok_or_else(|| {
            let line = yaml::line_of(&text, &["nodes", &id]).unwrap_or(1);
            format!(
                "{}:{line}: the project has no node `{id}`; the nodes are: {known}",
                site.display()
            )
        })?;
        if let Value::Object(config) = spec.entry("config").or_insert_with(|| json!({})) {
            config.extend(node.config);
        }
    }
    Ok(())
}

/// Reads, prepares and validates the project of `file`.
pub fn compile(file: &Path, site: Option<&Path>) -> Result<Compiled, Diagnostics> {
    let text = std::fs::read_to_string(file).map_err(|e| {
        whole(
            file,
            "project.missing",
            format!("{e}; run this in a project directory, or make one with `mvf new <name>`"),
        )
    })?;
    let mut parsed: File = yaml::from_str(&text, &yaml::YamlLimits::default())
        .map_err(|e| whole(file, "project.yaml", e))?;
    if let Some(site) = site {
        overlay(&mut parsed, site).map_err(|e| whole(site, "site.invalid", e))?;
    }
    let parent = file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    // Not `canonicalize`: Python does not take Windows' `\\?\` paths.
    let dir = std::path::absolute(parent).map_err(|e| whole(file, "project.missing", e))?;
    let mut builder = Builder {
        dir: dir.clone(),
        file: &parsed,
        report: Report {
            file,
            text: &text,
            errors: Vec::new(),
        },
        contracts: BTreeMap::new(),
        node_env: BTreeMap::new(),
        entries: BTreeMap::new(),
        residents: Vec::new(),
        types: BTreeMap::new(),
        python: None,
    };
    let (specs, nodes) = builder.nodes();
    // A subscriber is a program: a primitive or a builtin has no handler.
    for (topic, declared) in &parsed.events {
        for id in &declared.subscribers {
            if parsed.nodes.contains_key(id) && !builder.entries.contains_key(id) {
                builder.report.at(
                    &["events", topic, "subscribers"],
                    "events.subscriber",
                    format!("node `{id}` cannot subscribe: only program nodes receive events"),
                );
            }
        }
    }
    builder.check_types();
    // Ports of a node that did not resolve would only produce follow-up errors.
    builder.report.done()?;

    let (mut data, mut control, mut loops) = (Vec::new(), Vec::new(), Vec::new());
    // The flow line of each edge, to point graph errors at it.
    let (mut data_lines, mut control_lines) = (Vec::new(), Vec::new());
    for (line, chain) in parsed.flow.iter().enumerate() {
        let index = line.to_string();
        let ends: Vec<&str> = chain.split("->").map(str::trim).collect();
        if ends.len() < 2 || ends.iter().any(|e| e.is_empty()) {
            builder.report.at(
                &["flow", &index],
                "flow.syntax",
                format!("`{chain}` is not a connection; write `a -> b`"),
            );
            continue;
        }
        if ends[1..ends.len() - 1].iter().any(|e| e.contains('.')) {
            builder.report.at(
                &["flow", &index],
                "flow.syntax",
                "a port in the middle of a chain could mean its input or its output; split the line",
            );
            continue;
        }
        for pair in ends.windows(2) {
            match connect(&nodes, pair[0], pair[1]) {
                Ok(Edge::Data(from, to)) => {
                    data.push(json!({ "from": from, "to": to }));
                    data_lines.push(line);
                }
                Ok(Edge::Control(from, to)) => {
                    control.push(json!({ "from": from, "to": to }));
                    control_lines.push(line);
                }
                Ok(Edge::Loop(from, to)) => loops.push(json!({ "from": from, "to": to })),
                Err((code, e)) => builder.report.at(&["flow", &index], code, e),
            }
        }
    }
    builder.report.done()?;

    let mut spec = json!({
        "nodes": specs,
        "edges": { "data": data, "control": control, "loop": loops },
    });
    if !parsed.volumes.is_empty() {
        spec["volumes"] = json!(parsed.volumes);
    }
    if let Some(run) = &parsed.run {
        spec["run"] = run.clone();
    }
    let document = json!({
        "apiVersion": "mvf.dev/v1alpha1",
        "kind": "Pipeline",
        "metadata": { "name": parsed.name },
        "spec": spec,
    });
    let pipeline = mvf_graph::parse_document(&document.to_string())
        .map_err(|e| whole(file, "project.yaml", e))?;
    let resolver = ProjectResolver {
        contracts: builder.contracts,
        host: HostResolver::new(&dir),
    };
    if let Err(error) = mvf_graph::build_from_document(&pipeline, &resolver) {
        let mvf_graph::GraphError::Invalid(issues) = &error else {
            return Err(whole(file, "graph.invalid", &error));
        };
        let ids: Vec<&String> = parsed.nodes.keys().collect();
        for issue in issues {
            let index = |prefix: &str| -> Option<usize> {
                let rest = issue.path.strip_prefix(prefix)?;
                rest.split(']').next()?.parse().ok()
            };
            let flow = index("spec.edges.data[")
                .and_then(|i| data_lines.get(i))
                .or_else(|| index("spec.edges.control[").and_then(|i| control_lines.get(i)));
            let message = issue.message.clone();
            if let Some(line) = flow {
                builder
                    .report
                    .at(&["flow", &line.to_string()], issue.code, message);
            } else if let Some(id) = index("spec.nodes[").and_then(|i| ids.get(i)) {
                builder.report.at(&["nodes", id], issue.code, message);
            } else {
                builder.report.at(&[], issue.code, message);
            }
        }
        builder.report.done()?;
    }
    let ready_ms: u64 = resolver
        .contracts
        .values()
        .map(|(_, c)| c.spec.lifecycle.readiness_timeout_ms)
        .sum();
    let (node_env, entries) = (builder.node_env, builder.entries);
    let residents = builder.residents;
    let declared = topics(&parsed.events, &parsed.nodes)
        .and_then(|t| Events::new(t.clone()).map(|_| t))
        .map_err(|e| whole(file, "project.events", e))?;
    Ok(Compiled {
        pipeline,
        resolver,
        node_env,
        egress: parsed.egress,
        events: declared,
        residents,
        version: parsed.version,
        requires: parsed.requires,
        entries,
        ready_seconds: ready_ms / 1000 + 30,
    })
}
