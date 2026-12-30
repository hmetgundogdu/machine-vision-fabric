# ADR-0011: a typed event fabric beside the graph

- **Status:** Accepted for one PC; delivery to Python nodes
- **Date:** 2026-12-22
- **Issue:** [#21](https://github.com/hmetgundogdu/machine-vision-fabric/issues/21)

## Context

The graph runs one cycle at a time along typed edges. A line also has things that are not part of
a cycle: an operator resets an alarm, a UI shows the current alarm, a node polls a PLC. The Rotary
line does this today with a file: the preview node writes `out/preview/alarm.json` and the PLC
alarm node reads it every 250 ms from its own thread. That is typed state shared between two nodes,
without a type, an owner or a way to see that it is stale.

## Decision

1. **One router inside `mvf run`** (crate `mvf-events`). No broker, no other process, no second
   scheduler: publishing only puts a message in bounded mailboxes, and a node is handed its mail
   over the worker channel it already has.
2. **Topics are declared** with a kind, a JSON Schema (the subset the graph already checks), who may
   publish and who subscribes. Anything else is refused, at load or at publish.
3. **Three kinds.** `event` (something happened), `command` (do this, sent to one node), `state`
   (the latest value; one writer; a subscriber that starts late gets it; only the newest waits).
4. **Delivery is at most once and in order** per publisher and topic. `accepted` means "in the
   subscriber's mailbox", not "handled". A full mailbox refuses the new message, and the publisher
   is told. Only a `best-effort` topic may drop its oldest message instead.
5. **Nothing is replayed.** A subscriber that dies loses its mailbox (counted); on restart it gets
   the current state topics again and nothing else. A node that drives a PLC must reconcile with the
   device; no exactly-once claim is made.
6. **Generations.** A message from an older generation of a node is refused.
7. **The PLC decision stays on the graph** until the event path has been tried on real hardware.

## What runs today

A node publishes with `publish(topic, payload)` (Python) on its log channel, which is read all the
time, so no cycle waits. `mvf run` checks topic, publisher and schema with the router and puts the
message in each subscriber's mailbox.

For each subscribing process the worker backend has a delivery thread. It writes one `deliver`
frame on the child's stdin, offered through the `events` feature of `hello`, and writes the next one
only when the child has said (`event-done`, on the log channel) that the handler finished. The
backlog therefore stays in the bounded mailbox. The SDK reads stdin on its own thread and runs
handlers on another, so a long `execute` does not hold mail back and a slow handler does not hold a
frame back.

A node without ports is not part of the graph: `mvf run` starts it before the engine and stops it
after, and a thread of its own restarts it under its `onError`. The engine and the graph rules are
unchanged. See [project.md](../project.md#events).

**Answers to the publisher.** A publisher that asks (`confirm`, `request`) gets the outcome back as
a `deliver` frame carrying the number it chose, written by a thread of its own so that a handler
waiting for it gets it while other mail is being handled. A host that does this sets `MVF_EVENTS=1`
for the node, so a new SDK under an older host says so instead of waiting, and an older SDK never
receives such a frame. A request is a message whose answer comes back the same way; the caller
chooses the timeout, and the SDK refuses to wait on the thread that is handling a frame.

**Counts** per topic and node (published, delivered, refused, dropped) are in the management
snapshot, and from there in the agent's `status --json` and `/metrics`.

## Not in this slice

Commands and direct messages, per-key state, persistence, routing between PCs, C# and C++ APIs,
subscribing from a replicated node and limits on feedback loops.

## Next steps

1. A simulated camera, inspect, PLC line with a UI node; measurements against the graph-only
   baseline.
2. C# and C++ parity.
3. Show nodes without ports in the node list.
