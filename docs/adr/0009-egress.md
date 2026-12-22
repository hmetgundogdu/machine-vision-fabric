# ADR-0009: Realtime egress — a local stream in the runtime, a gateway process for the network

Status: accepted, implemented. Builds on [ADR-0007](0007-runtime-management.md) and does not change it.

## Context

The .NET runtime could publish a run live to viewers outside the machine
([design](https://github.com/hmetgundogdu/machine-vision-fabric/blob/archive/container-runtime/docs/realtime-egress-design.md)): the graph, cycles, node timings and frames. The Rust runtime could
not. Management does not replace it: it is JSON at 10 Hz, and its previews are capped at 160×120.

The .NET runtime opened its TCP, WebSocket or UDP socket inside the process that runs the line. ADR-0007
rules that out here: no network listener and no TLS stack in the runtime.

## Decision

1. **Two processes.**
   - The **runtime** offers the run as binary records on its existing local management endpoint (op
     `egress`). It reuses that endpoint's owner check, roles, audit and discovery.
   - **`mvf-egress`** is a separate, optional process. It reads that stream as an ordinary client and serves
     it on `tcp://`, `ws://`, `tcps://` and `wss://`, any number at once, the same bytes on each.
   - A gateway that crashes, hangs or is compromised reaches the runtime only through the local endpoint. The
     `mvf` binary still links no TLS.
   - **Rejected:** listeners in the runtime (ADR-0007); widening `mvf-remote`, whose job is commands and whose
     protocol is lines of JSON; shared memory between the two processes, which would let a gateway hold the
     line's arena slots.
2. **The record format is the .NET runtime's version 2, unchanged** ([protocol](../../protocol/egress-v2.md)),
   so existing viewers work. A WebSocket message is one record; on TCP a `u32` length precedes it.
3. **Nothing is published by default.** `mvf run --manage --egress` publishes state only: the graph, cycles,
   and each node's duration, output and failure. A node's **outputs** leave only if the node is named with
   `--egress-node`. **Config never leaves**: the record types have no place for it.
4. **The line never waits.**
   - Engine thread: builds nothing without a viewer. With one, it offers items to a bounded queue (1024) and
     drops when it is full. At most 2 frames and 64 JSON documents are in flight; beyond that the record goes
     out without its payload.
   - Encoder thread: copies a frame once out of the arena and gives the slot back.
   - Per viewer: a bounded buffer, in the runtime and again in the gateway. When it is full, the oldest records
     go, never the graph.
   - Every loss is counted (run summary, gateway log), and a viewer sees it as a gap in the sequence number.
5. **Exposure is explicit.**
   - The gateway listens only where `--listen` says.
   - `tcp` and `ws` on an address other machines can reach need `--allow-plaintext`.
   - `tcps` and `wss` use the certificates and access list of `mvf-remote pki`: TLS 1.3, client certificate
     required, revocation at the next connection. Role `previewer` sees outputs, `observer` state only.
   - Browsers rarely have a client certificate. `--allow-anonymous` drops that requirement; the stream is then
     encrypted but open to anyone who reaches the address.
   - WebSocket checks `Host` (against DNS rebinding) and `Origin` (browsers let any page open a socket to
     anywhere). Pages from the viewer's own machine may connect; others need `--allow-origin`.

## Consequences

- One more process to start. It can start, stop and restart at any time; viewers stay connected while the
  runtime restarts.
- Each frame is copied out of the arena once, and once more through the local socket. Only while somebody
  watches.
- In the pipelined executor published nodes are sampled, as previews are: at most one execution per node in
  flight, so not every frame arrives.
- **Not included:** UDP and automatic discovery. UDP cannot carry frames and has no connection to protect;
  the .NET beacon announced a stream to the whole network, which contradicts point 5. A viewer needs the URL.
- **Not included:** any conversion. An image arrives as the node produced it, with its type and shape. A viewer
  that only shows encoded pictures cannot show raw RGB.
