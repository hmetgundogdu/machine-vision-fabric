# Graph primitives, the loop, values and live operation

Flow control the engine owns. This page covers the pipeline syntax, typing and behaviour.

## Syntax

```yaml
spec:
  nodes:
    - { id: cycle, primitive: loop, config: { mode: forever } }      # until-exhausted | forever | count
    - id: thr
      primitive: value
      config: { type: int, binding: brightness.threshold, literal: 40,
                schema: { type: integer, minimum: 0, maximum: 255 } }
    - id: cam
      builtin: folder-source
      config: { sourceFolder: frames, frameIntervalMs: 250 }
      bindings:                                                       # live-editable module config
        frameIntervalMs: { type: int, binding: cam.interval, schema: { type: integer, minimum: 0 } }
    - { id: fork,  primitive: fork }
    - { id: route, primitive: switch }
    - { id: when,  primitive: if }
    - { id: pick,  primitive: select, config: { mode: one, by: serial, binding: camera.serial } }
  edges:
    data:    [ { from: cam.frame, to: fork.frame }, { from: fork.toRoute, to: route.frame } ]
    control: [ { from: gate.ok, to: when.productPresent } ]
    loop:    [ { from: save, to: cycle } ]                            # node ids; moves no value
```

## Typing

Each primitive gets a synthesized Universal Node Contract (`mvf.primitive.<kind>`). After that, the
same edge rules apply as for every other node.

| primitive | inputs | outputs |
|---|---|---|
| `fork` | `frame: frame` | every port its outgoing data edges name (`frame`) |
| `if` | `frame: frame`, `productPresent: control signal` | `acceptedFrame: frame` |
| `switch` | `frame: frame`, `class: classification` | every port its outgoing edges name; `default` is the fallback |
| `value` | — | `value`: `value` port for a scalar, `json` port for `json` or `shape: list` |
| `select` | `items: json` (list), `criterion` (optional, the element type) | `selected`: element in `mode: one`, list in `mode: many` |
| `loop` | — | — (portless; owned by the executor, never executed) |

Between two primitives, the graph also checks the refined value type: element type plus shape,
spelled `value:int` or `list:json` (internally `control/value:<t>` and `control/list:<t>`). A
mismatch is reported as `graph.edge.value-type-mismatch`. Schemas are enforced with a JSON Schema
subset: `type`, `enum`, `const`, `properties`, `required`, `additionalProperties`, `items`,
`min/maxItems`, numeric bounds, `min/maxLength` and `pattern`. Unknown keywords are ignored. For a
list, the schema applies to each element, and errors carry a path such as
`$[1]: missing required property 'protocol'`.

## Semantics

- **Absence.** A node whose required input is absent, or whose connected control input is absent or
  false, is skipped. Its outputs stay absent for that cycle. This gives the same
  behaviour for a closed `if`, an untaken `switch` branch and a `select` with no match.
- **Loop.** Every node runs every cycle; there is no setup region.
  - `forever`: when a source runs dry, every rewindable source is rewound and the cycle runs again
    from frame 1. The empty pass is not counted. A pass that produced nothing is never rewound.
  - `count`: the run ends after N cycles with `EndReason::LoopCompleted`. Like an exhausted source,
    this clears the checkpoint.
  - A source that cannot rewind leaves `forever` behaving like `until-exhausted`.
- **Pause.** Pause is the loop's running state and applies to the whole graph. While paused, no
  node runs, no cycle is counted, the process stays alive and workers stay warm. Pause is not
  cancel. A graph without a `loop` refuses pause.
- **Values.** Resolution order is `literal` → binding store (`.mvf/bindings.json`) →
  `MVF_BINDING_<KEY>` → `default`. An environment answer is never cached in the store. A `select`
  without a wired criterion or `where` must resolve its binding before cycle 1.
- **On-demand.** A node with `lifecycle.activation: on-demand` starts the first time it runs.
  Restored checkpoint state is handed to it at that moment.

## Live operation (cycle boundaries)

| operation | API (`ControlHandle`) | update-plan step | effect |
|---|---|---|---|
| set a value | `set_value(node, v)` | `{ node, atCycle, action: set, value }` | `value` and `select` only. Type- and schema-checked. The next cycle sees it, with no restart. Persisted to the node's binding. Refused for a `select` whose criterion comes from an edge. |
| edit a module binding | `configure(node, field, v)` | `{ node, atCycle, action: configure, field, value }` | Checked against `bindings`. Applied live when the node can take it: workers that advertise `configure` get the new config in the same process. Otherwise the node is reopened with the new config (a source restarts at frame 1). Persisted. The edit belongs to the node, not to a generation: a live replacement, its rollback and a restart all keep it, and it wins over the value in the pipeline file. |
| pause / resume | `pause(for_ms)`, `resume()` | `{ node: <loop>, atCycle, action: pause, forMs }`, `action: resume` | Whole-graph pause, optionally with automatic resume. |

Every operation is recorded in `RunReport.live`; the `loop` counters are in `RunReport.iteration`.

## Evidence

- `crates/mvf-engine/tests/primitives.rs`: loop, value/select, module bindings, on-demand.
- `crates/mvf-graph/tests/primitives.rs`: typing and every validation code.
- `crates/mvf-worker/tests/recovery.rs`: live `configure`.
