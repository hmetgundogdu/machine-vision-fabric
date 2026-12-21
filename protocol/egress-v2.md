# Egress records, version 2

The live stream of a run, as served by `mvf-egress`. Why it is built this way:
[ADR-0009](../docs/rust-runtime/adr-0009-egress.md). The bytes are those of the .NET runtime's version 2; its
TypeScript client (`clients/mvf-egress-client` on `archive/dotnet-legacy`) reads them unchanged.

## Transport

| URL | One record is |
|---|---|
| `tcp://`, `tcps://` | `u32` length, then that many bytes |
| `ws://`, `wss://` | one binary WebSocket message, **without** the length |

The server only sends. The first record a viewer gets is the topology, as soon as a run exists. It comes again
when a new run starts or a live replacement changes a module's version.

## Record

Little-endian. A string is a `u16` byte length and UTF-8.

```text
u16 magic 0x4745 ("EG")   u8 version = 2   u8 kind   16 bytes run id   u32 cycle   u32 seq
```

- `cycle` counts from 0.
- `seq` counts the node and cycle records of a run. **A gap is what was dropped.** Topology has 0.

**Kind 0, cycle:** `u32` cycles completed, `u32` cycles accepted, `u8` this one accepted, `i64` milliseconds since
the run started. A cycle is accepted when a node whose outputs nobody reads (a recorder, a display) ran in it.

**Kind 1, node:**

```text
string node   string port   i64 microseconds   u8 flags (1 = has output, 2 = failed)
i64 bytes     u8 has payload   [192-byte descriptor   payload]
```

- One record per execution or skip. A published node with several outputs sends one record per output, images
  first, all with the same `cycle` and duration: count executions by `(cycle, node)`.
- A skipped node has no output and duration 0. A failed one has flag 2, also when a restart then cured it.
- `port` is empty when there is none, or when an unpublished node has several.
- `bytes` is the size of the output, or -1 when there is none or the node is not published. A size without a
  payload means the payload was left out: too many in flight, or over 32 MiB.
- The descriptor is the arena's own ([worker protocol](worker-v2.md)): `u16` media type at 12 (0 blob, 1 tensor,
  2 image, 3 JSON), `u8` element type at 14, `u8` rank at 15, `i64[8]` shape at 24. The payload follows as the
  node produced it.
- JSON, scalar and classification outputs are UTF-8 JSON with media type 3. Signals are not sent.

**Kind 2, topology:** `string` pipeline, `u32` nodes, `u32` edges:

```text
node: id, display name, kind, category, module, primitive, builtin (strings); u32 inputs, u32 outputs,
      each port: name, channel, type (strings)
edge: id, channel, from node, from port, to node, to port (strings)
```

`kind` is `integration-module`, `embedded-primitive` or `runtime-builtin`; `category` is `source`, `compute`,
`classify`, `flow`, `sink` or `value`. There is no config and no place for it.

## Compatibility

A reader must refuse a version it does not know: an old reader takes an unknown kind for a cycle and shows
nonsense. Adding a field or a kind therefore needs a new version.

## The local side

`mvf-egress` gets the records from the runtime's [management endpoint](management-v1.md): after `hello`, the
request `{"op":"egress"}`, the reply `{"op":"egress","version":2,"payloads":["camera"]}`, and then records with
a length prefix until the run ends. A role below `previewer` gets them without payloads. A runtime that was not
started with `--egress` answers `not-enabled`.
