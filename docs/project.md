# mvf.yaml

The only YAML file you write. It names the nodes and connects them.

```text
knob-line/
├── mvf.yaml
├── nodes/
│   ├── camera/     main.py, pyproject.toml, requirements.lock
│   ├── inspect/    main.py, pyproject.toml, requirements.lock
│   └── plc/        plc.exe
└── models/
    └── knob.onnx
```

```yaml
# yaml-language-server: $schema=https://raw.githubusercontent.com/hmetgundogdu/machine-vision-fabric/main/schemas/mvf.schema.json
name: knob-line
version: 1.0.0

nodes:
  camera:  { path: nodes/camera }
  inspect: { path: nodes/inspect, config: { model: models/knob.onnx, threshold: 0.8 } }
  plc:     { path: nodes/plc, run: plc }

flow:
  - camera -> inspect -> plc
```

```bash
mvf check           # every mistake, with file and line; starts nothing
mvf run             # in the project directory, or `mvf run <dir>`
mvf run --tui       # with the terminal panel
```

## Nodes

| Key | Meaning |
|---|---|
| `path` | The node's directory: `main.py` with one `@node`, or a program named by `run`. |
| `run` | An executable inside `path` (`.exe` may be left out on Windows). |
| `builtin`, `primitive` | A host builtin, or `fork`, `if`, `switch`, `select`, `value`, `loop` ([primitives](reference/graph-primitives.md)). |
| `config` | Checked against what the node declares. Paths are relative to the project. |
| `onError`, `backpressure`, `parallelism`, `bindings`, `storage`, `network` | As in the [node contract](reference/node-contract.md). |

A `node.yaml` in the node's directory replaces the node's own declaration. It is for programs that
do not use the SDK.

## When a node fails

By default a failure ends the run. `onError: skip` on a node drops its result for that cycle and the
line carries on: the nodes after it do not run, so a PLC node gets nothing for that part.

A node can say what to give instead, in any cycle where a failure, its own or one before it, leaves
it with no result:

```yaml
nodes:
  inspect: { path: nodes/inspect, onError: skip }
  decide:
    path: nodes/decide
    onError: { mode: skip, fallback: { result: { label: OK } } }
```

- Only the project says what stands in; the engine makes nothing up. It is for data outputs
  (`json`, `value`, `classification`), checked when the graph loads.
- **A fallback of OK passes a part that nobody looked at.** Choose it knowing that.
- After `fallbackLimit` cycles in a row (10 unless set, `0` for no limit) the run ends: a line that
  no longer sees anything must not keep on answering.
- Each one is a `Fallback` warning in the line's log, and `mvf agent status` counts them.
- Serial mode only. A branch that was not taken, and a late answer, do not use the fallback.

## Events

Nodes can tell each other what is not part of a cycle's data:

```yaml
events:
  part.rejected: { publishers: [plc], subscribers: [panel], schema: { type: object, required: [score] } }
  door.state:    { kind: state, publishers: [monitor], subscribers: [plc, panel] }
  alarm.reset:   { publishers: [panel], subscribers: [plc] }
```

```python
from mvf_sdk import node, publish, subscribe

@subscribe("door.state")
def door(payload):
    ...

@node
def panel(title: str = "line") -> None:
    publish("alarm.reset", {"by": title})
```

- `publish` works from anywhere in a node, also from a thread of its own. It never waits.
- A topic, publisher or payload the project does not allow is refused with a warning. Accepted
  events show in the line's log as `event` lines.
- A subscriber needs a `@subscribe` handler for the topic, and a handler needs a `subscribers`
  entry; `mvf check` reports either one that is missing.
- **A node without ports** (no inputs, no outputs, not a source) takes part in events only. It is
  not in `flow`. Its function runs once, when the node starts, with its config; it has to return,
  so start a thread for polling.

What delivery promises:

- **At most once, in order** per publisher and topic. Nothing is replayed.
- A node that is not running misses events. A `state` topic (one publisher) keeps its latest value
  and gives it to a subscriber when it starts.
- Each subscriber has a mailbox of 64 messages or 256 KiB. When it is full the new message is
  refused for that subscriber, and the publisher's log warns `mailbox full`.
- Handlers run one at a time, on a thread of their own, beside the node function. A slow handler
  delays that node's later messages, not frames. It shares the process with the node function, so
  CPU-heavy Python work in a handler still competes with it, and shared state needs the usual care.
- When the run ends, mail already accepted is delivered within the node's drain time; the rest is
  lost and counted in the log.

Limits today: only Python program nodes can subscribe (C# and C++ nodes cannot publish or receive);
serial mode only; a node without ports that dies is reported but not restarted, and does not show
in the node list; there are no commands to one node, no acknowledgement to the publisher and
nothing limits two nodes that keep answering each other. Keep safety decisions, such as what the
PLC does, on the graph.

## Flow

`a -> b` connects the two nodes when exactly one output of `a` fits an input of `b`. Otherwise the
error lists the pairs, and you write one: `a.result -> b.left`. MVF never guesses.

The same lines express the rest:

- a `control` output makes a control edge;
- an edge into a `loop` primitive closes the loop: `plc -> cycle`;
- the ports of `fork`, `switch`, `if` and `select` are named by their edges, so write them:
  `route.ok -> save.image`.

## Optional sections

```yaml
volumes: [ { name: results, type: persistent } ]
run: { maxCycles: 100 }
egress:                                   # outputs a run may publish to local readers
  nodes: [camera, inspect]
```

A node hands an image to the next one through a slot of shared memory, 4 MiB unless the project says
otherwise: enough for 1280x1024 RGB, not for 1920x1080. `run: { arenaSlotSize: 8388608 }` makes the
slots 8 MiB; give the largest payload plus 192 bytes, or more. There are at least 16 slots, and they
take their full size in the temporary directory (`/dev/shm` on Linux) while the line runs.

`mvf run` also takes a pipeline file (`kind: Pipeline`), the typed form this file compiles to.

## Python environments

`mvf run` prepares, for each Python node, a private `site-packages` under `.mvf/env/` from the
node's `requirements.lock`. When `pyproject.toml` changes, the lock is written again; commit it.
Two nodes may use conflicting versions.

The interpreter is CPython 3.12, downloaded once per user and checked against a pinned SHA-256.
`MVF_PYTHON` names another one (3.11 or newer).
