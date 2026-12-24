# ADR-0011: a typed event fabric beside the graph

- **Status:** Proposed (the router is implemented; nothing is wired into a running line yet)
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

A node publishes with `publish(topic, payload)` (Python). It writes on its log channel, not on the
`publish` frames named below: that channel is read all the time, so a node is heard between cycles
and no cycle waits. `mvf run` checks topic, publisher and schema with the router and logs what it
takes as an `event` line. Nothing subscribes yet; delivery needs the worker frames of step 1.

## Not in this slice

Request/response, per-key state, handler acknowledgement, persistence, routing between PCs, C# and
C++ APIs.

## Next steps

1. Worker protocol frames `publish` / `deliver`, offered through the `hello` features, with a
   reader and a writer of their own so a long `execute` does not hold mail back.
2. Declaration in `mvf.yaml` and in the Python SDK; load-time validation.
3. A simulated camera, inspect, PLC line with a UI node that has no graph edge; measurements against
   the graph-only baseline.
