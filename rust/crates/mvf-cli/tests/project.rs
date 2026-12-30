//! `mvf new`, `mvf check` and `mvf run` on a project, and the message for each common mistake.

use std::path::{Path, PathBuf};
use std::process::Command;

fn mvf(dir: &Path, args: &[&str]) -> (bool, String) {
    let python = if cfg!(windows) { "python" } else { "python3" };
    let out = Command::new(env!("CARGO_BIN_EXE_mvf"))
        .args(args)
        .current_dir(dir)
        // The machine's Python instead of a download; `pyenv` covers the pinned one.
        .env(
            "MVF_PYTHON",
            std::env::var_os("MVF_PYTHON").unwrap_or_else(|| python.into()),
        )
        .env("MVF_RUNTIME_DIR", dir.join("runtime"))
        .output()
        .expect("mvf");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.success(), text)
}

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("mvf-project-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("dir");
    dir
}

fn write(dir: &Path, file: &str, text: &str) {
    let path = dir.join(file);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("dir");
    std::fs::write(path, text).expect("write");
}

/// Needs the package index: the template's `inspect` node depends on numpy.
#[test]
fn a_new_project_checks_and_runs() {
    let root = temp("new");
    let (ok, text) = mvf(&root, &["new", "knob-line"]);
    assert!(ok, "{text}");
    let project = root.join("knob-line");
    let yaml = std::fs::read_to_string(project.join("mvf.yaml")).expect("yaml");
    assert!(yaml.lines().count() <= 15, "{yaml}");
    let (ok, text) = mvf(&project, &["check"]);
    assert!(ok, "{text}");
    assert!(text.contains("3 nodes, 2 data edges"), "{text}");
    let (ok, text) = mvf(&project, &["run", "--max-cycles", "4"]);
    assert!(ok, "{text}");
    assert!(
        text.contains("OK (score") && text.contains("REJECT (score"),
        "{text}"
    );
    let lock = std::fs::read_to_string(project.join("nodes/inspect/requirements.lock"));
    assert!(lock.expect("lock").contains("numpy=="));
    let (ok, _) = mvf(&root, &["new", "knob-line"]);
    assert!(!ok, "a second `new` does not overwrite");
    let _ = std::fs::remove_dir_all(root);
}

const CAMERA: &str = "from mvf_sdk import node, Image\n\n@node\ndef camera(width: int = 4):\n    while True:\n        yield Image(bytes(width), width=width, height=1)\n";
const INSPECT: &str = "from mvf_sdk import node, Image, Result\n\n@node\ndef inspect(image: Image, threshold: float = 0.8) -> Result:\n    return Result(ok=True)\n";
const JOIN: &str = "from mvf_sdk import node, Result\n\n@node\ndef join(left: Result, right: Result) -> None:\n    pass\n";

#[test]
fn every_common_mistake_names_the_file_the_line_and_the_way_out() {
    let dir = temp("errors");
    write(&dir, "nodes/camera/main.py", CAMERA);
    write(&dir, "nodes/inspect/main.py", INSPECT);
    write(&dir, "nodes/join/main.py", JOIN);
    let check = |body: &str| {
        write(
            &dir,
            "mvf.yaml",
            &format!("name: line\nversion: 1.0.0\n{body}"),
        );
        let (ok, text) = mvf(&dir, &["check"]);
        assert!(!ok, "{text}");
        text
    };
    let nodes = "nodes:\n  camera: { path: nodes/camera }\n  inspect: { path: nodes/inspect }\n  join: { path: nodes/join }\n";

    // Ambiguous: a Result fits both inputs of `join`.
    let text = check(&format!(
        "{nodes}flow:\n  - camera -> inspect\n  - inspect -> join\n"
    ));
    assert!(
        text.contains("mvf.yaml:9:") && text.contains("ambiguous"),
        "{text}"
    );
    assert!(text.contains("inspect.result -> join.left"), "{text}");
    assert!(text.contains("inspect.result -> join.right"), "{text}");

    // Wrong type: an image into a Result input.
    let text = check(&format!("{nodes}flow:\n  - camera -> join\n"));
    assert!(
        text.contains("mvf.yaml:8:") && text.contains("image (frame)"),
        "{text}"
    );
    assert!(text.contains("left (json)"), "{text}");

    // Bad config value.
    let text = check(
        "nodes:\n  camera: { path: nodes/camera }\n  inspect:\n    path: nodes/inspect\n    config: { threshold: high }\nflow:\n  - camera -> inspect\n",
    );
    assert!(text.contains("mvf.yaml:7:"), "{text}");
    assert!(text.contains("`threshold` must be a number"), "{text}");

    // Missing file.
    let text = check("nodes:\n  plc: { path: nodes/camera, run: plc.exe }\nflow: []\n");
    assert!(text.contains("mvf.yaml:4:"), "{text}");
    assert!(text.contains("no file `nodes/camera/plc.exe`"), "{text}");
    let _ = std::fs::remove_dir_all(dir);
}

// Events (#21): no packages, only the standard library.

/// Publishes a state while it loads, then one event per frame; `burst` sends many at once.
const SENDER: &str = r#"import time

from mvf_sdk import node, publish, Image

publish("line.mode", {"mode": "auto"})

@node
def camera(burst: int = 1):
    n = 0
    while True:
        for _ in range(burst):
            n += 1
            publish("part.seen", {"n": n})
        time.sleep(0.2)
        yield Image(bytes(4), width=4, height=1)
"#;

/// A graph node that also receives.
const GATE: &str = r#"from mvf_sdk import node, subscribe, Image

def note(text):
    with open("gate.txt", "a") as f:
        f.write(text + "\n")

@subscribe("line.mode")
def mode(payload):
    note("mode " + payload["mode"])

@subscribe("alarm.reset")
def reset(payload):
    note("reset " + str(payload["n"]))

@node
def gate(image: Image) -> None:
    pass
"#;

/// A node without ports.
const PANEL: &str = r#"from mvf_sdk import node, publish, subscribe

def note(text):
    with open("panel.txt", "a") as f:
        f.write(text + "\n")

@subscribe("part.seen")
def seen(payload):
    note("seen " + str(payload["n"]))
    if payload["n"] == 1:
        publish("alarm.reset", {"n": 1})

@node
def panel(title: str = "none") -> None:
    note("setup " + title)
"#;

const CRASHES: &str = "import os\nfrom mvf_sdk import node, subscribe\n\n@subscribe(\"part.seen\")\ndef seen(payload):\n    os._exit(3)\n\n@node\ndef bad() -> None:\n    pass\n";

const SLOW: &str = "import time\nfrom mvf_sdk import node, subscribe\n\n@subscribe(\"part.seen\")\ndef seen(payload):\n    time.sleep(0.05)\n\n@node\ndef slow() -> None:\n    pass\n";

fn read(dir: &Path, file: &str) -> Vec<String> {
    std::fs::read_to_string(dir.join(file))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

#[test]
fn events_reach_graph_nodes_and_nodes_without_ports() {
    let dir = temp("events");
    write(&dir, "nodes/camera/main.py", SENDER);
    write(&dir, "nodes/gate/main.py", GATE);
    write(&dir, "nodes/panel/main.py", PANEL);
    write(&dir, "nodes/bad/main.py", CRASHES);
    write(
        &dir,
        "mvf.yaml",
        r#"name: line
version: 1.0.0
nodes:
  camera: { path: nodes/camera }
  gate: { path: nodes/gate }
  panel: { path: nodes/panel, config: { title: main } }
  bad: { path: nodes/bad }
flow:
  - camera -> gate
events:
  line.mode: { kind: state, publishers: [camera], subscribers: [gate] }
  part.seen: { publishers: [camera], subscribers: [panel, bad] }
  alarm.reset: { publishers: [panel], subscribers: [gate] }
"#,
    );
    for mode in ["serial", "pipelined"] {
        for file in ["panel.txt", "gate.txt"] {
            let _ = std::fs::remove_file(dir.join(file));
        }
        let (ok, text) = mvf(&dir, &["run", "--mode", mode, "--max-cycles", "5"]);
        assert!(ok, "a crashed subscriber does not stop the line: {text}");
        // The camera may run ahead of the cycles in pipelined mode.
        let panel = read(&dir, "panel.txt");
        let expected: Vec<String> = std::iter::once("setup main".to_string())
            .chain((1..panel.len()).map(|n| format!("seen {n}")))
            .collect();
        assert!(
            panel.len() > 5 && panel == expected,
            "{mode}: {panel:?} {text}"
        );
        // Published before `gate` started: the state's latest value reaches it anyway.
        assert_eq!(
            read(&dir, "gate.txt"),
            ["mode auto", "reset 1"],
            "{mode}: {text}"
        );
        assert!(text.contains("no more events are delivered"), "{text}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_slow_subscriber_loses_mail_visibly_and_holds_no_frame() {
    let dir = temp("slow");
    write(&dir, "nodes/camera/main.py", SENDER);
    write(&dir, "nodes/slow/main.py", SLOW);
    let yaml = |subscribers: &str| {
        format!(
            "name: line\nversion: 1.0.0\nnodes:\n  camera: {{ path: nodes/camera, config: {{ burst: 100 }} }}\n  slow: {{ path: nodes/slow }}\nflow: []\nevents:\n  line.mode: {{ kind: state, publishers: [camera] }}\n  part.seen: {{ publishers: [camera]{subscribers} }}\n"
        )
    };
    write(&dir, "mvf.yaml", &yaml(""));
    let (ok, text) = mvf(&dir, &["check"]);
    assert!(!ok && text.contains("add it to that topic"), "{text}");

    write(&dir, "mvf.yaml", &yaml(", subscribers: [slow]"));
    let (ok, text) = mvf(&dir, &["run", "--max-cycles", "3"]);
    assert!(ok, "{text}");
    assert!(text.contains("mailbox full: slow"), "{text}");
    assert!(text.contains("3 cycles"), "{text}");
    let _ = std::fs::remove_dir_all(dir);
}

/// Asks and publishes from its frames, without ever waiting in one.
const ASKS: &str = r#"from mvf_sdk import node, publish, request, Image
import time

def note(text):
    with open("asks.txt", "a") as f:
        f.write(text + "\n")

waiting = {}

@node
def camera():
    n = 0
    while True:
        n += 1
        if n == 2:
            waiting["recipe"] = request("recipe.get", {"name": "m"}, timeout=10)
            waiting["broken"] = request("recipe.get", {"name": "none"}, timeout=10)
            waiting["sent"] = publish("part.seen", {"n": n}, confirm=True, timeout=10)
            try:
                waiting["recipe"].result()
            except RuntimeError as e:
                note("held " + str(e).split(";")[0])
        for key, pending in list(waiting.items()):
            if pending.done():
                del waiting[key]
                try:
                    note("{} {}".format(key, sorted(pending.result().items())))
                except Exception as e:
                    note("{} {}".format(key, type(e).__name__))
        time.sleep(0.05)
        yield Image(bytes(4), width=4, height=1)
"#;

/// A node without ports that answers.
const STORE: &str = r#"import time
from mvf_sdk import node, subscribe

@subscribe("recipe.get")
def recipe(payload):
    time.sleep(0.5)  # so that the asker is certainly still waiting when it tries to wait
    return {"m": {"thread": "M8"}}[payload["name"]]

@subscribe("part.seen")
def seen(payload):
    pass

@node
def store() -> None:
    pass
"#;

/// Dies on the first part it sees, once.
const FLAKY: &str = r#"import os
from mvf_sdk import node, subscribe

@subscribe("part.seen")
def seen(payload):
    if not os.path.exists("died"):
        open("died", "w").close()
        os._exit(3)
    with open("flaky.txt", "a") as f:
        f.write("seen {}\n".format(payload["n"]))

@node
def flaky() -> None:
    pass
"#;

#[test]
fn a_node_asks_another_and_hears_what_became_of_its_mail() {
    let dir = temp("ask");
    write(&dir, "nodes/camera/main.py", ASKS);
    write(&dir, "nodes/store/main.py", STORE);
    write(
        &dir,
        "mvf.yaml",
        r#"name: line
version: 1.0.0
nodes:
  camera: { path: nodes/camera }
  store: { path: nodes/store }
flow: []
events:
  recipe.get: { kind: request, publishers: [camera], subscribers: [store] }
  part.seen: { publishers: [camera], subscribers: [store] }
"#,
    );
    for mode in ["serial", "pipelined"] {
        let _ = std::fs::remove_file(dir.join("asks.txt"));
        let (ok, text) = mvf(&dir, &["run", "--mode", mode, "--max-cycles", "60"]);
        assert!(ok, "{text}");
        let mut got = read(&dir, "asks.txt");
        got.sort();
        assert_eq!(
            got,
            [
                "broken EventRefused",
                "held waiting here would hold the frame",
                "recipe [('thread', 'M8')]",
                "sent [('store', 'accepted')]",
            ],
            "{text}"
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_node_without_ports_that_dies_is_restarted_under_its_policy() {
    let dir = temp("restart");
    write(&dir, "nodes/camera/main.py", SENDER);
    write(&dir, "nodes/flaky/main.py", FLAKY);
    let yaml = |policy: &str| {
        format!(
            "name: line\nversion: 1.0.0\nnodes:\n  camera: {{ path: nodes/camera }}\n  flaky: {{ path: nodes/flaky{policy} }}\nflow: []\nevents:\n  line.mode: {{ kind: state, publishers: [camera] }}\n  part.seen: {{ publishers: [camera], subscribers: [flaky] }}\n"
        )
    };
    write(
        &dir,
        "mvf.yaml",
        &yaml(", onError: { mode: restart, backoffMs: 100 }"),
    );
    let (ok, text) = mvf(&dir, &["run", "--max-cycles", "25"]);
    assert!(ok, "{text}");
    assert!(text.contains("restart 1 in 100 ms"), "{text}");
    assert!(!read(&dir, "flaky.txt").is_empty(), "{text}");

    std::fs::remove_file(dir.join("died")).expect("marker");
    write(&dir, "mvf.yaml", &yaml(", onError: fail"));
    let (ok, text) = mvf(&dir, &["run", "--max-cycles", "100"]);
    assert!(!ok && text.contains("the run ends"), "{text}");
    let _ = std::fs::remove_dir_all(dir);
}

const TYPED_CAMERA: &str = r#"import dataclasses
import time

from mvf_sdk import node, publish, publishes, Image

@dataclasses.dataclass
class Part:
    n: int
    tag: str = "none"

publishes("part.seen", Part)

@node
def camera():
    n = 0
    while True:
        n += 1
        publish("part.seen", Part(n))
        time.sleep(0.05)
        yield Image(bytes(4), width=4, height=1)
"#;

const TYPED_PANEL: &str = r#"import dataclasses

from mvf_sdk import node, subscribe

@dataclasses.dataclass
class Seen:
    n: KIND

@subscribe("part.seen")
def seen(part: Seen):
    with open("typed.txt", "a") as f:
        f.write("{} {}\n".format(type(part).__name__, part.n))

@node
def panel() -> None:
    pass
"#;

#[test]
fn declared_payload_types_are_compared_at_load_and_arrive_typed() {
    let dir = temp("types");
    write(&dir, "nodes/camera/main.py", TYPED_CAMERA);
    let panel = |kind: &str| {
        write(
            &dir,
            "nodes/panel/main.py",
            &TYPED_PANEL.replace("KIND", kind),
        );
    };
    let check = |publishers: &str, schema: &str| {
        write(
            &dir,
            "mvf.yaml",
            &format!(
                "name: line\nversion: 1.0.0\nnodes:\n  camera: {{ path: nodes/camera }}\n  panel: {{ path: nodes/panel }}\nflow: []\nevents:\n  part.seen: {{ publishers: [{publishers}], subscribers: [panel]{schema} }}\n"
            ),
        );
        mvf(&dir, &["check"])
    };
    let numbers = ", schema: { type: object, required: [n], properties: { n: { type: integer } } }";

    panel("int");
    let (ok, text) = check("camera", numbers);
    assert!(ok, "{text}");
    let (ok, text) = mvf(&dir, &["run", "--max-cycles", "3"]);
    assert!(ok, "{text}");
    let got = read(&dir, "typed.txt");
    assert_eq!(got.first().map(String::as_str), Some("Seen 1"), "{text}");

    // The subscriber wants another type than the topic has, or, without a schema, than is sent.
    panel("str");
    for schema in [numbers, ""] {
        let (ok, text) = check("camera", schema);
        assert!(
            !ok && text.contains("expects another type on `part.seen`")
                && text.contains("$.n: may be integer, not string"),
            "{text}"
        );
    }

    // The publisher sends something the topic does not take, or is not one of its publishers.
    panel("str");
    let (ok, text) = check(
        "camera",
        ", schema: { type: object, properties: { n: { type: string } } }",
    );
    assert!(
        !ok && text.contains("publishes another type on `part.seen`"),
        "{text}"
    );
    let (ok, text) = check("panel", "");
    assert!(
        !ok && text.contains("add it to that topic's `publishers`"),
        "{text}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// Reports what the system holds it to, and finds the limits.
const GREEDY: &str = r#"import ctypes
import subprocess
import sys

from mvf_sdk import node, Image

def note(text):
    with open("greedy.txt", "a") as f:
        f.write(text + "\n")

def cpu_rate():
    # The job object information of this process: flags, then the rate.
    info = (ctypes.c_uint32 * 2)()
    ok = ctypes.WinDLL("kernel32").QueryInformationJobObject(
        None, 15, info, ctypes.sizeof(info), None)
    return info[1] if ok else None

@node
def greedy(image: Image) -> None:
    try:
        bytearray(600 * 1024 * 1024)
        note("got memory")
    except MemoryError:
        note("memory refused")
    try:
        subprocess.run([sys.executable, "-c", "pass"], check=True)
        note("started a program")
    except OSError:
        note("program refused")
    note("cpu {}".format(cpu_rate()))
"#;

#[test]
fn a_node_is_held_to_its_resources_or_does_not_start() {
    let dir = temp("limits");
    write(&dir, "nodes/camera/main.py", CAMERA);
    write(&dir, "nodes/greedy/main.py", GREEDY);
    write(
        &dir,
        "mvf.yaml",
        r#"name: line
version: 1.0.0
nodes:
  camera: { path: nodes/camera }
  greedy: { path: nodes/greedy, resources: { memoryMib: 300, cpuMillis: 500, pids: 1 } }
flow:
  - camera -> greedy
"#,
    );
    let (ok, text) = mvf(&dir, &["run", "--max-cycles", "1"]);
    if cfg!(windows) {
        assert!(ok, "{text}");
        assert!(
            text.contains("limited to memory 300 MiB, CPU 500 millicores, 1 process(es)"),
            "{text}"
        );
        let got = read(&dir, "greedy.txt");
        let processors = std::thread::available_parallelism()
            .expect("processors")
            .get();
        let rate = format!("cpu {}", (5000 / processors).max(1));
        assert_eq!(
            got,
            ["memory refused", "program refused", rate.as_str()],
            "{text}"
        );

        // A line that has limits of its own: the node's apply inside them.
        std::fs::remove_file(dir.join("greedy.txt")).expect("remove");
        let line = [
            "run",
            "--max-cycles",
            "1",
            "--limit-memory-mib",
            "4000",
            "--limit-cpus",
            "2",
        ];
        let (ok, text) = mvf(&dir, &line);
        assert!(ok, "{text}");
        let got = read(&dir, "greedy.txt");
        assert_eq!(got[..2], ["memory refused", "program refused"], "{text}");
    } else {
        // Refused rather than run without them.
        assert!(
            !ok && text.contains("resource-limit-unenforceable"),
            "{text}"
        );
    }
    let _ = std::fs::remove_dir_all(dir);
}
