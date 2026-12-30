# MVF worker protocol v2 (control plane, #32)

Length-prefixed binary frames on the child's stdio. (On Windows the child's stdout is a named pipe,
so the host can read it with overlapped I/O. For the child it is an ordinary pipe handle.) Payload
bytes never travel here, only arena offsets. What the messages mean is in
[`README.md`](README.md). Reference implementations: `rust/crates/mvf-ipc` and the SDKs. A program
that writes plain text on stdout instead of frames is refused: protocol v1 is gone.

## Start

The host starts the child with `MVF_PROTOCOL=2`, `MVF_SESSION` (a token for this launch) and
`MVF_GENERATION`. The child answers with a binary `hello` frame that carries the token; a `hello`
without it is refused.

## Channel conventions for SDKs

- **Protect the channel.** The SDK keeps private duplicates of fd 0 and fd 1 for the protocol,
  then points fd 1 at stderr and fd 0 at the null device. A stray `print()` or a native library
  writing to stdout then lands in the logs instead of corrupting the protocol.
- **Logs go to stderr** as one JSON object per line: `{"level": "info", "message": "..."}`.
  Plain stderr lines are logged as `stderr`. Logs never use the control channel.
- **Per platform:**
  - On Windows, set the protocol descriptors to binary mode (no CRLF translation), make them
    non-inheritable, and also repoint the Win32 standard handles (`SetStdHandle`). Code that
    writes through the handles rather than the C runtime then lands in the logs too.
  - On Unix, make the duplicates close-on-exec, so processes the module starts do not hold the
    channel open.
  - A managed runtime must also redirect its own console writer. In .NET that is
    `Console.SetOut` onto stderr: the runtime's `Console.Out` opens its own copy of stdout.
- **Read whole frames.** Buffer the input and parse frames from the buffer. A request then
  costs one `read`.

## Frames

Each frame is a 24-byte header followed by a body. All integers are little-endian.

| Offset | Size | Field |
|---|---|---|
| 0 | 2 | magic `MV` |
| 2 | 1 | version = 2 |
| 3 | 1 | kind |
| 4 | 2 | flags (kind-specific) |
| 6 | 2 | reserved (0) |
| 8 | 8 | id: correlation id (0 = unsolicited) |
| 16 | 4 | generation |
| 20 | 4 | body length (at most 1 MiB) |

**Generation.** Every request carries the node generation. A reply must carry the generation of
its request; a reply with another generation is refused (`stale generation`).

| Kind | Direction | Body |
|---|---|---|
| 1 hello | child → host | JSON `{protocol: 2, moduleId, capability, ready, features, session}` |
| 2 ready | child → host | JSON (optional) |
| 3 execute | host → child | binary, see below |
| 4 result | child → host | binary, see below, plus an optional JSON tail |
| 5 error | child → host | JSON `{message}`; `id` names the failed request |
| 6 configure | host → child | JSON config |
| 7 configured | child → host | empty |
| 8 checkpoint | host → child | `offset u64, capacity u64` |
| 9 state | child → host | empty; flags bit 0 = no state |
| 10 restore | host → child | `offset u64` |
| 11 restored | child → host | empty |
| 12 ping / 13 pong | host → child / reply | empty |
| 14 cancel | host → child | empty; `id` names the request (best effort) |
| 15 shutdown | host → child | empty |
| 16 deliver | host → child | JSON `{topic, source, payload}`; only to a child whose `hello` lists the `events` feature |

**Events.** A child publishes with a log line `{"level": "event", "message": "<JSON of {topic,
payload}>"}`. After each `deliver` it writes `{"level": "event-done", "message": ""}` when its
handler has finished; the host sends no further `deliver` before that. A subscriber keeps reading
stdin while it handles a request.

**Answers.** A host that answers publishes sets `MVF_EVENTS=1` for a node that has topics; such a
node lists `events` in `hello` and reads stdin on a thread of its own. Its event message may then
carry:

| Member | Meaning | Comes back as `deliver` |
|---|---|---|
| `"ack": n` | say what became of this publish | `{reply: n, ok, outcomes: {node: "accepted" \| "full" \| "unavailable"}}` or `{reply: n, ok: false, error}` |
| `"request": n, "timeoutMs": t` | ask the one subscriber of a `request` topic | `{reply: n, ok, payload}` or `{reply: n, ok: false, error}` |

A `deliver` with `reply` is not mail: no `event-done` follows it, and it may arrive while a handler
runs. A request reaches its subscriber as `{topic, source, payload, request: m}`; before its
`event-done` it writes an event message `{"respond": m, "payload": ...}` or
`{"respond": m, "error": "..."}`.

**`execute` body.**

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | input slot offset (`u64::MAX` for a source) |
| 8 | 8 | sequence |
| 16 | 8 | output slot offset (`u64::MAX` = none) |
| 24 | 8 | output slot capacity |
| 32 | 4 | deadline: the remaining budget in µs (0 = none) |
| 36 | 2 | camera id length |
| 38 | 2 | content type length |
| 40 | — | camera id bytes, then content type bytes |
| — | — | optional JSON tail: the values on the node's other inputs, `{"<port>": value}` |

The tail is sent only when the contract declares non-frame inputs, and only to a child whose `hello`
lists the `inputs` feature. Classifications arrive as objects, control signals as booleans, and an
absent optional input has no key. A node without a frame input gets `u64::MAX` as its input offset.

**`result` body.**

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | flags: 1 frame written, 2 frame dropped, 4 source exhausted, 8 JSON tail follows |
| 4 | 4 | reserved |
| 8 | 8 | offset of the written frame |
| 16 | 8 | a source's sequence (0 = default) |
| 24 | — | JSON tail `{classification?, value?, signals?, cameraId?}` when flags bit 8 is set; `signals` is `{"<control port>": bool}` |

A processor's result is 24 bytes and contains no JSON.

## Semantics

- **Ordering and concurrency.**
  - Requests and replies are matched by `id`.
  - The host keeps one request in flight per child. Parallelism is several children (node
    `parallelism`), not several requests on one.
- **Deadlines.** The host enforces them. When the deadline elapses, the child is terminated and
  the node fails with `Timeout`; this covers a frame left half-written. The `deadline` field lets
  a child give up early.
- **Cancellation.** The host stops waiting at once, sends `cancel` and terminates the child.
  Single-threaded SDKs may ignore `cancel`; it arrives after their request finished.
- **Protocol violations.** The child is terminated at once and the node fails with `Protocol`.
  These are:
  - bad magic, wrong version or unknown kind;
  - a body over the limit (refused from the header);
  - a malformed body;
  - a stale generation;
  - a missing launch token.

  The host never tries to resynchronise on a broken stream.
- **Crashes.** An end of stream, inside a frame or not, is reported as the process exit with its
  code or signal.
- **No replay.** The protocol never resends a request. What happens after a crash is the node's
  failure policy. `onError: restart` re-runs the failed cycle on a fresh process: at-least-once
  for that cycle, so a node with external side effects must be idempotent per `sequence` or use
  `skip` / `fail`.
- **Health.** `ping`/`pong` is a liveness probe available to the host. Readiness stays `hello` +
  `ready`.
- **Logs.**
  - A bounded queue (4096 lines) feeds a delivery thread.
  - When the consumer is too slow, new lines are dropped and counted
    (`dropped N log line(s)`). Execution never waits for a log consumer.
