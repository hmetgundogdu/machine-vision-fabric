"""MVF Python module SDK — control plane over stdio, data plane over shared memory.

A payload is **byte-based and typed**: it lives in the shared-memory arena as
``[descriptor header | payload bytes]`` and reaches the module as a zero-copy
:class:`Payload` (a ``memoryview`` you can also wrap as a numpy array). The type is
self-describing — media type, dtype and shape come from the header — so a module author
knows exactly what an edge carries. There is **no base64**; payloads never travel inline.

A classifier module is a function ``classify(payload: Payload, meta: dict) -> tuple``
returning ``(label, measurement, unit, details)``. An analyzer module may also return a
derived frame plus structured inference metadata from the same input. The SDK owns the
stdio loop and the descriptor decoding. See ``../../../protocol/README.md``. Local only
— no network.
"""
import dataclasses
import sys
import os
import json
import mmap
import queue
import struct
import threading
import time
import itertools

__version__ = "2.1.0"

__all__ = [
    "run_classifier", "run_processor", "run_analyzer", "log", "Payload", "Output",
    "AnalysisOutput", "analysis", "blob", "tensor", "MediaType", "ElementType",
    "node", "Image", "Result", "Tensor", "publish", "subscribe", "request", "Pending",
    "EventRefused", "publishes"
]

# ---- typed-payload descriptor (must match Mvf.Abstractions.PayloadDescriptor) ----

_MAGIC = 0x3146564D          # 'MVF1' little-endian
_VERSION = 1
HEADER_SIZE = 192
_MAX_RANK = 8


class MediaType:
    BLOB = 0
    TENSOR = 1
    IMAGE = 2
    JSON = 3


class ElementType:
    UINT8 = 0
    INT8 = 1
    UINT16 = 2
    INT16 = 3
    UINT32 = 4
    INT32 = 5
    UINT64 = 6
    INT64 = 7
    FLOAT16 = 8
    BFLOAT16 = 9
    FLOAT32 = 10
    FLOAT64 = 11


# element type -> numpy dtype string (bfloat16 has no native numpy dtype and is omitted)
_NUMPY_DTYPE = {
    ElementType.UINT8: "u1", ElementType.INT8: "i1",
    ElementType.UINT16: "u2", ElementType.INT16: "i2",
    ElementType.UINT32: "u4", ElementType.INT32: "i4",
    ElementType.UINT64: "u8", ElementType.INT64: "i8",
    ElementType.FLOAT16: "f2", ElementType.FLOAT32: "f4", ElementType.FLOAT64: "f8",
}

_ELEMENT_SIZE = {
    ElementType.UINT8: 1, ElementType.INT8: 1,
    ElementType.UINT16: 2, ElementType.INT16: 2,
    ElementType.UINT32: 4, ElementType.INT32: 4,
    ElementType.UINT64: 8, ElementType.INT64: 8,
    ElementType.FLOAT16: 2, ElementType.BFLOAT16: 2, ElementType.FLOAT32: 4, ElementType.FLOAT64: 8,
}


class Payload:
    """A typed, byte-based payload read in place from the arena (zero copy)."""

    def __init__(self, media_type, element_type, shape, memory):
        self.media_type = media_type      # MediaType.*
        self.element_type = element_type  # ElementType.*
        self.shape = shape                # tuple of ints
        self.memory = memory              # memoryview over the arena slot (zero copy)

    def __len__(self):
        return len(self.memory)

    def numpy(self):
        """Wrap the payload as a numpy array with no copy (requires numpy)."""
        import numpy as np
        dtype = _NUMPY_DTYPE.get(self.element_type)
        if dtype is None:
            raise ValueError("element type {} has no numpy dtype".format(self.element_type))
        return np.frombuffer(self.memory, dtype=dtype).reshape(self.shape or (len(self.memory) // np.dtype(dtype).itemsize,))

    def bytes(self):
        return bytes(self.memory)


def _read_descriptor(buffer, offset):
    """Parse and structurally validate a descriptor header at ``offset``. Returns (media, elem, shape, length)."""
    magic, version = struct.unpack_from("<IH", buffer, offset)
    if magic != _MAGIC or version != _VERSION:
        raise ValueError("bad payload header (magic/version)")
    media_type = struct.unpack_from("<H", buffer, offset + 12)[0]
    element_type = buffer[offset + 14]
    rank = buffer[offset + 15]
    if rank > _MAX_RANK:
        raise ValueError("payload rank {} exceeds max".format(rank))
    payload_length = struct.unpack_from("<q", buffer, offset + 16)[0]
    shape = tuple(struct.unpack_from("<q", buffer, offset + 24 + i * 8)[0] for i in range(rank))
    return media_type, element_type, shape, payload_length


def _write_descriptor(buffer, offset, media_type, element_type, shape, payload, capacity):
    """Write a descriptor header + payload at ``offset`` (must match Mvf.Abstractions.PayloadDescriptor)."""
    rank = len(shape)
    if rank > _MAX_RANK:
        raise ValueError("output rank {} exceeds max".format(rank))
    element_size = _ELEMENT_SIZE[element_type]
    length = element_size
    for dim in shape:
        length *= dim
    if length != len(payload):
        raise ValueError("output payload is {} bytes but the descriptor implies {}".format(len(payload), length))
    if length > capacity:
        raise ValueError(
            "output payload {} exceeds the reserved slot capacity {}; set run.arenaSlotSize in mvf.yaml".format(length, capacity))

    strides = [0] * rank
    running = element_size
    for i in range(rank - 1, -1, -1):
        strides[i] = running
        running *= shape[i]

    struct.pack_into("<I", buffer, offset, _MAGIC)
    struct.pack_into("<H", buffer, offset + 4, _VERSION)
    buffer[offset + 6] = 1  # flags: C-contiguous
    struct.pack_into("<I", buffer, offset + 8, 0)  # epoch
    struct.pack_into("<H", buffer, offset + 12, media_type)
    buffer[offset + 14] = element_type
    buffer[offset + 15] = rank
    struct.pack_into("<q", buffer, offset + 16, length)
    for i in range(rank):
        struct.pack_into("<q", buffer, offset + 24 + i * 8, shape[i])
        struct.pack_into("<q", buffer, offset + 88 + i * 8, strides[i])
    buffer[offset + HEADER_SIZE:offset + HEADER_SIZE + length] = payload


class Output:
    """A typed payload a transformer emits. Use :func:`blob` or :func:`tensor` to build one."""

    __slots__ = ("data", "media_type", "element_type", "shape")

    def __init__(self, data, media_type, element_type, shape):
        self.data = data  # bytes-like
        self.media_type = media_type
        self.element_type = element_type
        self.shape = tuple(shape)


class AnalysisOutput:
    """The multi-output result of analyzing one payload."""

    __slots__ = ("frame", "label", "measurement", "unit", "details", "value")

    def __init__(self, frame=None, label=None, measurement=None, unit=None, details=None, value=None):
        self.frame = frame
        self.label = label
        self.measurement = measurement
        self.unit = unit
        self.details = details
        self.value = value


def _as_bytes(data):
    """A flat byte view of ``data`` without copying it: the one copy is the write into the arena slot.
    (Only a non-contiguous array has to be packed first.)"""
    if isinstance(data, bytes):
        return data
    view = memoryview(data)
    return view.cast("B") if view.c_contiguous else view.tobytes()


def blob(data):
    """A raw byte blob (u8)."""
    payload = _as_bytes(data)
    return Output(payload, MediaType.BLOB, ElementType.UINT8, (len(payload),))


def tensor(data, element_type, shape, media_type=MediaType.TENSOR):
    """A typed tensor: bytes-like ``data`` with an ``element_type`` and ``shape``."""
    return Output(_as_bytes(data), media_type, element_type, tuple(shape))


def analysis(frame=None, label=None, measurement=None, unit=None, details=None, value=None):
    """Build a multi-output analyzer result."""
    return AnalysisOutput(frame=frame, label=label, measurement=measurement, unit=unit, details=details, value=value)


# ---- control channel: v1 JSON lines or v2 binary frames (#32, protocol/worker-v2.md) ----

class _V2:
    """Protocol v2: length-prefixed binary frames on the inherited stdio pipes.

    At start the channel is moved off the standard descriptors: fd 1 then points at stderr, so a
    stray ``print()`` or a native library writing to stdout lands in the logs instead of corrupting
    the protocol, and fd 0 reads nothing. Logs go to stderr as JSON lines.
    """
    version = 2
    HDR = struct.Struct("<2sBBHHQII")
    EXE = struct.Struct("<QQQQIHH")
    RES = struct.Struct("<IIQQ")
    NONE = 0xFFFFFFFFFFFFFFFF
    KINDS = {"hello": 1, "ready": 2, "result": 4, "error": 5, "configured": 7, "state": 9,
             "restored": 11}

    def __init__(self):
        self.session = os.environ.get("MVF_SESSION", "")
        self.generation = int(os.environ.get("MVF_GENERATION", "1") or 1)
        self.lock = threading.Lock()  # a subscriber answers a ping from its reader thread
        self.inp = os.fdopen(os.dup(0), "rb", buffering=0)
        self.out = os.fdopen(os.dup(1), "wb", buffering=0)
        null = os.open(os.devnull, os.O_RDONLY)
        os.dup2(null, 0)
        os.close(null)
        os.dup2(2, 1)

    def _frame(self, kind, rid, body=b"", flags=0):
        with self.lock:
            self.out.write(self.HDR.pack(b"MV", 2, kind, flags, 0, rid or 0, self.generation, len(body)) + body)

    def send(self, obj):
        t = obj["type"]
        rid = obj.get("id") or 0
        if t == "result":
            flags, out, seq, tail = 0, 0, 0, {}
            if obj.get("exhausted"):
                flags |= 4
            if "frame" in obj:
                frame = obj["frame"]
                if frame is None:
                    flags |= 2
                else:
                    flags |= 1
                    out = int(frame["shm"]["offset"])
                    seq = int(frame.get("sequence") or 0)
                    if frame.get("cameraId") is not None:
                        tail["cameraId"] = frame["cameraId"]
            for key in ("classification", "value", "signals"):
                if obj.get(key) is not None:
                    tail[key] = obj[key]
            body = self.RES.pack(flags | (8 if tail else 0), 0, out, seq)
            if tail:
                body += json.dumps(tail).encode()
            self._frame(4, rid, body)
        elif t in ("hello", "ready"):
            body = dict(obj, protocol=2, session=self.session) if t == "hello" else obj
            self._frame(self.KINDS[t], 0, json.dumps(body).encode())
        elif t == "error":
            self._frame(5, rid, json.dumps({"message": obj.get("message", "")}).encode())
        elif t == "state":
            self._frame(9, rid, flags=1 if obj.get("empty") else 0)
        elif t in ("restored", "configured"):
            self._frame(self.KINDS[t], rid)
        elif t == "log":
            self.log(obj.get("level", "info"), obj.get("message", ""))

    def log(self, level, message):
        _stderr_line(level, message)

    def _read(self, n):
        buf = b""
        while len(buf) < n:
            chunk = self.inp.read(n - len(buf))
            if not chunk:
                return None
            buf += chunk
        return buf

    def messages(self):
        while True:
            h = self._read(24)
            if h is None:
                return
            magic, version, kind, flags, _, rid, generation, length = self.HDR.unpack(h)
            if magic != b"MV" or version != 2:
                raise RuntimeError("protocol v2: bad frame from the engine")
            body = self._read(length) if length else b""
            if length and body is None:
                return
            self.generation = generation
            if kind == 3:
                inp, seq, out, cap, deadline, cl, tl = self.EXE.unpack_from(body)
                camera = body[40:40 + cl].decode()
                content = body[40 + cl:40 + cl + tl].decode()
                msg = {"type": "execute", "id": rid, "deadlineUs": deadline}
                if inp != self.NONE:
                    msg["frame"] = {"cameraId": camera, "sequence": seq, "contentType": content,
                                    "shm": {"offset": inp}}
                if out != self.NONE:
                    msg["out"] = {"offset": out, "capacity": cap}
                if len(body) > 40 + cl + tl:
                    msg["inputs"] = json.loads(body[40 + cl + tl:])
                yield msg
            elif kind == 6:
                yield {"type": "configure", "id": rid, "config": json.loads(body or b"{}")}
            elif kind == 8:
                off, cap = struct.unpack("<QQ", body)
                yield {"type": "checkpoint", "id": rid, "out": {"offset": off, "capacity": cap}}
            elif kind == 10:
                (off,) = struct.unpack("<Q", body[:8])
                yield {"type": "restore", "id": rid, "shm": {"offset": off}}
            elif kind == 12:
                self._frame(13, rid)
            elif kind == 15:
                yield {"type": "shutdown"}
            elif kind == 16:
                yield dict(json.loads(body), type="deliver")
            # kind 14 (cancel): this loop is single-threaded, so a cancel arrives after its request
            # finished; the engine's deadline is what bounds a slow request.


_wire = None
_stderr_lock = threading.Lock()
_handlers = {}  # topic -> the function `subscribe` registered
_published = {}  # topic -> the type `publishes` declared
_pending = {}  # number -> the Pending that waits for the host's answer
_pending_lock = threading.Lock()
_numbers = itertools.count(1)
_frame_thread = None  # the thread a frame is being handled on, while it is


class EventRefused(RuntimeError):
    """The host refused what was published or asked, or the node asked could not answer."""


class Pending:
    """An answer that is still on its way (see :func:`request` and :func:`publish`)."""

    def __init__(self):
        self._done = threading.Event()
        self._answer = None
        self._deadline = 0.0
        self._number = 0

    def done(self):
        """Whether :meth:`result` would return (or raise) without waiting."""
        return self._done.is_set() or time.monotonic() >= self._deadline

    def result(self):
        """Wait for the answer, at most until the timeout it was made with.

        Raises :class:`TimeoutError` when none came and :class:`EventRefused` when the host or the
        other node said no. It never holds a frame: inside the node function of a graph node, ask
        only once :meth:`done` says so, or wait in a handler or a thread of your own.
        """
        if not self.done() and threading.current_thread() is _frame_thread:
            raise RuntimeError("waiting here would hold the frame; check done() first")
        if not self._done.wait(max(0.0, self._deadline - time.monotonic())):
            with _pending_lock:
                _pending.pop(self._number, None)
            raise TimeoutError("no answer in time")
        if not self._answer.get("ok"):
            raise EventRefused(self._answer.get("error") or "refused")
        return self._answer.get("payload", self._answer.get("outcomes"))


def _events_host():
    """Whether the host answers what this node publishes (it says so when the node has topics)."""
    return os.environ.get("MVF_EVENTS") == "1"


def _expect(timeout):
    """A new Pending, registered before anything that could be answered is sent."""
    if not _events_host():
        raise EventRefused("this `mvf` does not answer events: it needs a newer version")
    pending = Pending()
    pending._number = next(_numbers)
    pending._deadline = time.monotonic() + timeout
    with _pending_lock:
        now = time.monotonic()
        for number, old in list(_pending.items()):
            if old._deadline < now:
                del _pending[number]
        _pending[pending._number] = pending
    return pending


def _answered(msg):
    with _pending_lock:
        pending = _pending.pop(msg.get("reply"), None)
    if pending is not None:
        pending._answer = msg
        pending._done.set()


def _stderr_line(level, message):
    """One JSON line on the log channel; whole lines also when several threads write."""
    with _stderr_lock:
        sys.stderr.write(json.dumps({"level": level, "message": message}) + "\n")
        sys.stderr.flush()


def subscribe(topic):
    """Register the decorated function for a topic the project lists this node under
    (``subscribers:``). It is called with the payload.

    Handlers run one at a time, in the order of delivery, on a thread of their own: a slow one holds
    back the node's later messages, not its frames. State shared with the node function needs the
    same care as with any other thread. Delivery is at most once; the current value of a ``state``
    topic arrives when the node starts. For a ``request`` topic what the function returns is the
    answer, and what it raises reaches the one who asked as :class:`EventRefused`.

    Annotate the parameter (and, for a request, the return) with a dataclass or TypedDict and
    ``mvf check`` compares it with the topic; a dataclass parameter arrives as an instance.
    """
    def register(function):
        if topic in _handlers:
            raise ValueError("topic `{}` already has a handler".format(topic))
        _handlers[topic] = function
        return function

    return register


def publishes(topic, kind):
    """Declare the type this node publishes or asks on ``topic`` (a dataclass, TypedDict or
    builtin), at module level, so that ``mvf check`` can compare it with the topic."""
    _published[topic] = kind


def _declared_types():
    """What `--describe` says about payload types, as JSON Schema by topic."""
    from mvf_sdk import _types

    declared = {"publishes": {}, "expects": {}, "replies": {}}
    for topic, kind in _published.items():
        declared["publishes"][topic] = _types.schema(kind, sent=True)
    for topic, handler in _handlers.items():
        payload, answer = _types.of_handler(handler)
        declared["expects"][topic] = _types.schema(payload, sent=False)
        declared["replies"][topic] = _types.schema(answer, sent=True)
    return {what: {t: s for t, s in all.items() if s is not None} for what, all in declared.items()}


def _respond(number, answer):
    message = json.dumps(dict(answer, respond=number), default=_plain)
    if len(message) > 4096:
        message = json.dumps({"respond": number, "error": "the answer is over 4 KiB"})
    _stderr_line("event", message)


def _handle_events(events):
    while True:
        msg = events.get()
        number = msg.get("request")
        try:
            handler = _handlers.get(msg["topic"])
            if handler is None:
                _stderr_line("warn", "no handler for topic `{}`".format(msg["topic"]))
            else:
                from mvf_sdk import _types

                kind = _types.of_handler(handler)[0]
                value = handler(_types.build(kind, msg["payload"]))
                if number is not None:
                    _respond(number, {"payload": value})
        except BaseException as exc:  # a handler must not end the delivery
            _stderr_line("error", "handler of `{}` failed: {!r}".format(msg["topic"], exc))
            if number is not None:
                _respond(number, {"error": "{}: {}".format(type(exc).__name__, exc)[:500]})
        finally:
            _stderr_line("event-done", "")


_mailroom = None  # the engine's requests, once a thread of its own reads the channel


def _start_mailroom():
    """A node that takes part in events is read by a thread of its own, so that mail and answers
    arrive also while a request of the engine is being handled."""
    global _mailroom
    if _mailroom is not None or not (_handlers or _events_host()):
        return
    wire, requests, events = channel(), queue.Queue(), queue.Queue()
    _mailroom = requests

    def read():
        try:
            for msg in wire.messages():
                if msg.get("type") != "deliver":
                    requests.put(msg)
                elif "reply" in msg:
                    _answered(msg)
                else:
                    events.put(msg)
        finally:
            requests.put(None)

    threading.Thread(target=read, name="mvf-read", daemon=True).start()
    threading.Thread(target=_handle_events, args=(events,), name="mvf-events", daemon=True).start()


def _requests():
    """The engine's requests."""
    if _mailroom is None:
        yield from channel().messages()
    else:
        yield from iter(_mailroom.get, None)


def channel():
    """The connection to the engine, taken over from stdio on first use."""
    global _wire
    if _wire is None:
        _wire = _V2()
    return _wire


def _send(obj):
    channel().send(obj)


def publish(topic, payload, confirm=False, timeout=1.0):
    """Publish an event or a new state value on a topic the project declares (``events:``).

    Call it from anywhere in the node, also from a thread of its own, between frames. It never waits
    for whoever reads. A topic, publisher or payload the project does not allow is refused and shows
    as a warning in the node's log. Payloads up to 4 KiB. The topic's ``subscribers`` receive it at
    most once (see :func:`subscribe`).

    With ``confirm=True`` it returns a :class:`Pending` whose result says, for each subscriber,
    whether its mailbox took the message: ``"accepted"`` (not yet handled), ``"full"`` or
    ``"unavailable"``.
    """
    message = {"topic": topic, "payload": payload}
    pending = None
    if confirm:
        pending = _expect(timeout)
        message["ack"] = pending._number
    _say(message)
    return pending


def request(topic, payload, timeout=1.0):
    """Ask the one subscriber of a ``request`` topic. Returns at once with a :class:`Pending`
    whose result is what that node's handler returned.

    ``timeout`` is in seconds. A request that is not handled by then is dropped unhandled; one
    whose handler is already running still runs to its end, so do not repeat a request whose
    handler moves something.
    """
    pending = _expect(timeout)
    _say({"topic": topic, "payload": payload, "request": pending._number,
          "timeoutMs": max(1, int(timeout * 1000))})
    return pending


def _plain(value):
    """A dataclass as the object it stands for."""
    if dataclasses.is_dataclass(value) and not isinstance(value, type):
        return dataclasses.asdict(value)
    raise TypeError("an event payload cannot hold a {}".format(type(value).__name__))


def _say(message):
    message = json.dumps(message, default=_plain)
    if len(message) > 4096:
        raise ValueError("an event payload is at most 4 KiB")
    _stderr_line("event", message)


def log(message, level="info"):
    """Emit a diagnostic log line to the engine (protocol ``{"type":"log"}``).

    Appears in the CLI dashboard (the node's log panel) and, headless, on the engine's stderr — the
    way a module reports what it is doing without polluting the typed data plane. Safe to call from
    ``transform``/``classify``/``on_start``: the stdio loop is single-threaded, so the line is written
    in order and never collides with a result. ``level`` is ``debug``/``info``/``warn``/``error``.
    """
    if _wire is None:
        _stderr_line(level, message)
    else:
        _wire.log(level, message)


def _open_arena(writable=False):
    path = os.environ.get("MVF_ARENA_PATH")
    if not path:
        return None
    flags = os.O_RDWR if writable else os.O_RDONLY
    access = mmap.ACCESS_WRITE if writable else mmap.ACCESS_READ
    fd = os.open(path, flags)
    try:
        return mmap.mmap(fd, 0, access=access)
    finally:
        os.close(fd)


def _read_input(arena_view, frame):
    shm = frame.get("shm")
    if shm is None:
        raise ValueError("frame is missing its shared-memory handle")
    offset = int(shm["offset"])
    media_type, element_type, shape, length = _read_descriptor(arena_view, offset)
    start = offset + HEADER_SIZE
    return media_type, element_type, shape, arena_view[start:start + length]


def _do_checkpoint(msg, request_id, arena_view, on_checkpoint):
    output = on_checkpoint() if on_checkpoint is not None else None
    if output is None:
        _send({"type": "state", "id": request_id, "empty": True})
        return
    out = msg["out"]
    _write_descriptor(
        arena_view, int(out["offset"]), output.media_type, output.element_type,
        output.shape, _as_bytes(output.data), int(out["capacity"]))
    _send({"type": "state", "id": request_id})


def _do_restore(msg, request_id, arena_view, on_restore):
    media_type, element_type, shape, cell = _read_input(arena_view, msg)
    try:
        if on_restore is not None:
            on_restore(Payload(media_type, element_type, shape, cell))
    finally:
        cell.release()
    _send({"type": "restored", "id": request_id})


def _do_configure(msg, request_id, on_configure):
    """Apply a new node config to the running module and acknowledge it.

    Arrives between two ``execute`` messages — this loop is single-threaded and answers in order — so a
    module needs no locking and no frame is ever processed half-configured.

    An exception propagates to the caller's handler and is reported as ``error``; the engine treats that
    as "not applied" and re-opens the node instead, so a module is free to refuse a config it cannot use.
    """
    on_configure(msg.get("config") or {})
    _send({"type": "configured", "id": request_id})


def _serve(module_id, capability, writable, on_execute, on_checkpoint, on_restore, on_start=None,
           on_configure=None, extra_features=()):
    """Shared stdio loop: handshake, dispatch execute + checkpoint/restore, per-request error isolation.

    Readiness (sd_notify-style, see protocol/README.md): when ``on_start`` is given, the module warms up
    (e.g. loads a model, connects a device) *after* the ``hello`` handshake and signals ``ready`` when done.
    The ``hello`` carries ``"ready": false`` so the engine waits (bounded by its startup budget) — a slow
    warmup is a startup concern, not a liveness failure. With no ``on_start`` the module is ready at once.

    Live config (``on_configure``): advertised in the handshake's ``features`` rather than implied by the
    protocol version, because this loop *ignores* a message type it does not know. An engine that assumed
    the capability and sent ``configure`` to an older module would wait forever for a reply, so the module
    has to say so first.
    """
    arena = _open_arena(writable=writable)
    if arena is None:
        raise RuntimeError("MVF_ARENA_PATH is not set — the shared-memory data plane is required.")
    arena_view = memoryview(arena)
    global _wire, _frame_thread
    features = (["configure"] if on_configure is not None else []) + list(extra_features)
    if _handlers or _events_host():
        features.append("events")
    try:
        hello = {"type": "hello", "protocol": 2, "moduleId": module_id, "capability": capability}
        if features:
            hello["features"] = features
        if on_start is not None:
            _send({**hello, "ready": False})
            _start_mailroom()  # warmup may publish and ask
            on_start()  # warmup: load model / connect device / init
            _send({"type": "ready", "moduleId": module_id})
        else:
            _send(hello)
        _start_mailroom()
        for msg in _requests():
            msg_type = msg.get("type")
            if msg_type == "shutdown":
                break

            request_id = msg.get("id")
            try:
                if msg_type == "execute":
                    _frame_thread = threading.current_thread()
                    try:
                        on_execute(msg, request_id, arena_view)
                    finally:
                        _frame_thread = None
                elif msg_type == "checkpoint":
                    _do_checkpoint(msg, request_id, arena_view, on_checkpoint)
                elif msg_type == "restore":
                    _do_restore(msg, request_id, arena_view, on_restore)
                elif msg_type == "configure" and on_configure is not None:
                    _do_configure(msg, request_id, on_configure)
            except Exception as exc:  # report per-request failure, keep serving
                _send({"type": "error", "id": request_id, "message": str(exc)})
    finally:
        arena_view.release()
        arena.close()


def run_classifier(module_id, classify, on_checkpoint=None, on_restore=None, on_start=None,
                   on_configure=None):
    """Run the stdio loop for a classifier module.

    ``classify(payload, meta)`` returns ``(label, measurement, unit, details)`` (last three optional).
    Optional ``on_checkpoint() -> Output|None`` and ``on_restore(payload)`` make the module's state
    survive a restart (see :func:`blob` / :func:`tensor`). Optional ``on_start()`` runs warmup after the
    handshake (load a model / connect a device); the module signals ``ready`` when it returns.
    Optional ``on_configure(config: dict)`` accepts the node's config — once before the first frame, and
    again whenever an operator edits a bound field, without the module being restarted.
    """
    def on_execute(msg, request_id, arena_view):
        frame = msg.get("frame") or {}
        media_type, element_type, shape, cell = _read_input(arena_view, frame)
        try:
            label, measurement, unit, details = classify(Payload(media_type, element_type, shape, cell), frame)
        finally:
            cell.release()
        _send({
            "type": "result",
            "id": request_id,
            "classification": {"label": label, "measurement": measurement, "unit": unit, "details": details},
        })

    writable = on_checkpoint is not None or on_restore is not None
    _serve(module_id, "classifier", writable, on_execute, on_checkpoint, on_restore, on_start,
           on_configure)


def run_processor(module_id, transform, on_checkpoint=None, on_restore=None, on_start=None,
                  on_configure=None):
    """Run the stdio loop for a transformer module (frame in -> new frame out).

    ``transform(payload, meta)`` returns an :class:`Output` (see :func:`blob` / :func:`tensor`) or
    ``None`` to drop the frame. Optional ``on_checkpoint``/``on_restore`` persist module state. Optional
    ``on_start()`` runs warmup after the handshake; the module signals ``ready`` when it returns.
    Optional ``on_configure(config: dict)`` accepts the node's config — once before the first frame, and
    again whenever an operator edits a bound field, without the module being restarted.
    """
    def on_execute(msg, request_id, arena_view):
        frame = msg.get("frame") or {}
        media_type, element_type, shape, cell = _read_input(arena_view, frame)
        try:
            output = transform(Payload(media_type, element_type, shape, cell), frame)
        finally:
            cell.release()

        if output is None:
            _send({"type": "result", "id": request_id, "frame": None})
            return
        out = msg["out"]
        _write_descriptor(
            arena_view, int(out["offset"]), output.media_type, output.element_type,
            output.shape, _as_bytes(output.data), int(out["capacity"]))
        _send({"type": "result", "id": request_id, "frame": {"shm": {"offset": int(out["offset"])}}})

    _serve(module_id, "processor", True, on_execute, on_checkpoint, on_restore, on_start,
           on_configure)


class SourceFrame:
    """One frame produced by a source: its bytes (an :class:`Output`) and its identity."""

    def __init__(self, output, camera_id=None, sequence=None, value=None):
        self.output = output
        self.value = value
        self.camera_id = camera_id
        self.sequence = sequence


def source_frame(data, camera_id=None, sequence=None, value=None):
    """A frame for :func:`run_source`: raw bytes or an :class:`Output` (see :func:`tensor`).
    ``camera_id``/``sequence`` default to the node's own id and a running count; ``value`` is emitted on
    the source's JSON output when its contract declares one (capture metadata, ground truth)."""
    return SourceFrame(data if isinstance(data, Output) else blob(data), camera_id, sequence, value)


def run_source(module_id, produce, on_checkpoint=None, on_restore=None, on_start=None,
               on_configure=None):
    """Run the stdio loop for a source module (no input -> one frame out per cycle).

    ``produce()`` returns a :class:`SourceFrame` (see :func:`source_frame`), or ``None`` when the
    stream is exhausted (the run then ends cleanly, like a folder source running dry). It may block
    until a frame exists, for example while waiting for a camera to upload one; the engine bounds that
    wait only by the contract's ``executeTimeoutMs`` and by cancellation. The frame is written
    straight into the engine-owned output slot.

    The ``source`` capability is a protocol v1 extension: ``execute`` carries only an ``out`` slot,
    and ``result`` carries the frame (``cameraId``, ``sequence``, ``shm``) or ``"exhausted": true``.
    """
    def on_execute(msg, request_id, arena_view):
        produced = produce()
        if produced is None:
            _send({"type": "result", "id": request_id, "exhausted": True})
            return
        output = produced.output if isinstance(produced, SourceFrame) else produced
        out = msg["out"]
        _write_descriptor(
            arena_view, int(out["offset"]), output.media_type, output.element_type,
            output.shape, _as_bytes(output.data), int(out["capacity"]))
        frame = {"shm": {"offset": int(out["offset"])}}
        if isinstance(produced, SourceFrame):
            if produced.camera_id is not None:
                frame["cameraId"] = produced.camera_id
            if produced.sequence is not None:
                frame["sequence"] = int(produced.sequence)
        result = {"type": "result", "id": request_id, "frame": frame}
        if isinstance(produced, SourceFrame) and produced.value is not None:
            result["value"] = produced.value
        _send(result)

    _serve(module_id, "source", True, on_execute, on_checkpoint, on_restore, on_start,
           on_configure)


def run_analyzer(module_id, analyze, on_checkpoint=None, on_restore=None, on_start=None,
                 on_configure=None):
    """Run the stdio loop for an analyzer module (frame in -> multi-output result).

    ``analyze(payload, meta)`` returns an :class:`AnalysisOutput` via :func:`analysis`. Its ``frame``
    must be an :class:`Output` or ``None``; ``label``/``measurement``/``unit``/``details`` produce the
    optional classification output; ``value`` carries structured inference metadata as JSON.
    Optional ``on_checkpoint``/``on_restore`` persist module state. Optional ``on_start()`` runs warmup
    after the handshake; the module signals ``ready`` when it returns. Optional
    ``on_configure(config: dict)`` accepts the node's config — once before the first frame, and again
    whenever an operator edits a bound field, without the module being restarted.
    """
    def on_execute(msg, request_id, arena_view):
        frame = msg.get("frame") or {}
        media_type, element_type, shape, cell = _read_input(arena_view, frame)
        try:
            output = analyze(Payload(media_type, element_type, shape, cell), frame)
        finally:
            cell.release()

        if output is None:
            output = AnalysisOutput()
        if not isinstance(output, AnalysisOutput):
            raise TypeError("analyzer must return AnalysisOutput or None")

        result = {"type": "result", "id": request_id}
        if output.frame is not None:
            out = msg["out"]
            _write_descriptor(
                arena_view, int(out["offset"]), output.frame.media_type, output.frame.element_type,
                output.frame.shape, _as_bytes(output.frame.data), int(out["capacity"]))
            result["frame"] = {"shm": {"offset": int(out["offset"])}}
        else:
            result["frame"] = None

        if output.label is not None:
            result["classification"] = {
                "label": output.label,
                "measurement": output.measurement,
                "unit": output.unit,
                "details": output.details,
            }
        if output.value is not None:
            result["value"] = output.value

        _send(result)

    _serve(module_id, "analyzer", True, on_execute, on_checkpoint, on_restore, on_start,
           on_configure)


class NodeInputs:
    """What a :func:`run_node` handler receives for one cycle.

    ``frame`` is the shared-memory :class:`Payload` (``None`` when the node has no frame input or it is
    absent this cycle). ``values`` holds every other present input by port name: JSON documents, scalars,
    classifications as objects, and control signals as booleans. ``meta`` is the frame's identity
    (``cameraId``, ``sequence``).
    """

    def __init__(self, frame, values, meta):
        self.frame = frame
        self.values = values
        self.meta = meta


class NodeOutput:
    """A :func:`run_node` result; every part is optional (absent = nothing on that port)."""

    def __init__(self, frame=None, value=None, label=None, measurement=None, unit=None, details=None,
                 signals=None):
        self.frame = frame
        self.value = value
        self.label = label
        self.measurement = measurement
        self.unit = unit
        self.details = details
        self.signals = signals


def run_node(module_id, handle, on_checkpoint=None, on_restore=None, on_start=None, on_configure=None):
    """Run a node with any mix of inputs and outputs its contract declares.

    ``handle(inputs: NodeInputs)`` returns a :class:`NodeOutput` or ``None``. This is the general form:
    joins (a frame plus JSON from another node), JSON-only nodes, sinks (return ``None``) and control
    outputs (``signals={"ok": True}``) all use it. The hooks behave as in :func:`run_processor`.
    """
    def on_execute(msg, request_id, arena_view):
        frame = msg.get("frame")
        payload = cell = None
        if frame is not None:
            media_type, element_type, shape, cell = _read_input(arena_view, frame)
            payload = Payload(media_type, element_type, shape, cell)
        try:
            output = handle(NodeInputs(payload, msg.get("inputs") or {}, frame or {}))
            result = {"type": "result", "id": request_id}
            if output is not None:
                if output.frame is not None:
                    out = msg.get("out")
                    if out is None:
                        raise ValueError("this node's contract declares no frame output")
                    _write_descriptor(
                        arena_view, int(out["offset"]), output.frame.media_type, output.frame.element_type,
                        output.frame.shape, _as_bytes(output.frame.data), int(out["capacity"]))
                    result["frame"] = {"shm": {"offset": int(out["offset"])}}
                if output.label is not None:
                    result["classification"] = {"label": output.label, "measurement": output.measurement,
                                                "unit": output.unit, "details": output.details}
                if output.value is not None:
                    result["value"] = output.value
                if output.signals:
                    result["signals"] = {k: bool(v) for k, v in output.signals.items()}
        finally:
            if cell is not None:
                cell.release()
        _send(result)

    _serve(module_id, "analyzer", True, on_execute, on_checkpoint, on_restore, on_start,
           on_configure, extra_features=("inputs",))


from ._declare import node, Image, Result, Tensor  # noqa: E402
