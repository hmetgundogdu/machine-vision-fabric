# Architecture

## Deployment assumptions

- Panel PCs, industrial PCs and NUC-class devices, inside company networks. Windows first.
- A line runs without any central server. A central system only observes and states what it wants.
- Cameras and PLCs talk to the line directly, never through management.

## Parts

| Part | Where | What it does |
|---|---|---|
| Contract | `rust/crates/mvf-contract` | Strict YAML, node contracts, capability negotiation. |
| Graph | `rust/crates/mvf-graph` | Typed graph, primitives, values, volumes. |
| Engine | `rust/crates/mvf-engine` | Serial and pipelined executors, failure policy, checkpoints, live replacement. |
| Workers | `rust/crates/mvf-worker` | Supervised node processes, warm spares, restart. |
| Data plane | `rust/crates/mvf-memory`, `mvf-ipc` | Shared-memory arena and the worker protocol. |
| Management | `rust/crates/mvf-management` | Local authenticated endpoint, events, commands, live stream. |
| SDKs | `src/sdk/{python,cpp,dotnet}` | Write a node in Python, C++ or C#. |

## Typed graph

`NODE(typed output) -> NODE(typed input)`. A data edge carries a frame, tensor, classification,
value or JSON. A control edge carries a `signal` and decides whether a node runs. The two are never
merged. Types are checked when the graph loads and again for every payload at run time.

Flow control (`fork`, `if`, `switch`, `value`, `select`, `loop`) belongs to the engine, not to
modules: see [graph primitives](reference/graph-primitives.md).

## Data plane

Payloads are bytes with a self-describing descriptor in a file-backed shared-memory arena.

- References are offsets, never pointers: every process maps the arena at its own address.
- The descriptor is fixed binary, little-endian, DLPack-compatible; the payload is 64-byte aligned
  and C-contiguous. Readers wrap it in place without copying.
- Every descriptor is validated at the boundary with checked arithmetic. A payload whose type is not
  the edge's type is refused.
- Allocation and reference counts are private to the engine. A node may touch a buffer only while
  the request that carries it is open.

The control protocol is newline-delimited JSON on the node's stdio
([worker protocol](../protocol/worker-v2.md)).

## Lifecycle

A node has three separate health facts: warm-up finished, ready for work, and alive. A slow model
load inside its readiness budget is not a hang.

| Kind of node | Default |
|---|---|
| camera or source, PLC or control, model | resident (loaded at start) |
| short helper | on demand |
| heavy external worker | resident, with optional warm spares |

A crashed node is restarted and, if it keeps state, restored from the last checkpoint.

## Values are per machine

A `value` resolves from its literal, then the machine's binding store (`.mvf/bindings.json`), then
`MVF_BINDING_<KEY>`, then its default. The store is outside the package, so one unchanged package
serves many PCs.

## Telemetry

Optional, best-effort and bounded. When a queue is full, telemetry and previews are dropped, never
production frames.

## Decisions

[docs/adr](adr/). Current direction: [ADR-0010](adr/0010-native-bundles.md).
