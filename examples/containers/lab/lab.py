"""Roles of the container-only scenario. Each node runs this image with its role as the argument.

`selftest` (the default command) needs no MVF: `docker run --rm mvf/lab:1.0.0` exercises the logic.
"""
import json
import os
import sqlite3
import sys
import time

VERSION = open(os.path.join(os.path.dirname(os.path.abspath(__file__)), "VERSION")).read().strip()
CONFIG = {}


# ---- domain logic: no MVF import -------------------------------------------------------------------

def make_frame(seq, width=320, height=240):
    """A gray frame with a bright square; every 5th frame is dark (nothing in view)."""
    if seq % 5 == 0:
        return bytes(width * height), {"dark": True}
    x = (seq * 7) % (width - 32)
    row = bytes([40]) * width
    lit = row[:x] + bytes([220]) * 32 + row[x + 32:]
    return row * 100 + lit * 32 + row * (height - 132), {"dark": False, "x": x}


def find_square(pixels, width, height):
    """Left edge of the bright square on the middle line, or None."""
    line = bytes(pixels[116 * width:117 * width])
    x = line.find(bytes([220]))
    return None if x < 0 else x


def selftest():
    for seq in range(1, 11):
        px, truth = make_frame(seq)
        found = find_square(px, 320, 240)
        assert found == truth.get("x"), (seq, found, truth)
    print(f"lab {VERSION}: selftest ok")


# ---- roles -----------------------------------------------------------------------------------------

def camera(sdk):
    state = {"seq": 0}

    def produce():
        if state["seq"] >= int(CONFIG.get("frames", 10 ** 9)):
            return None
        state["seq"] += 1
        delay = float(CONFIG.get("intervalMs", 0)) / 1000
        if delay:
            time.sleep(delay)
        px, truth = make_frame(state["seq"])
        return sdk.source_frame(sdk.tensor(px, sdk.ElementType.UINT8, (240, 320, 1), sdk.MediaType.IMAGE),
                                camera_id="lab", sequence=state["seq"], value=truth)
    sdk.run_source("lab.camera", produce, on_configure=CONFIG.update)


def classify(sdk):
    def handle(payload, meta):
        dark = find_square(payload.memory, 320, 240) is None
        return ("dark" if dark else "part", None, None, None)
    sdk.run_classifier("lab.classify", handle)


def analyze(sdk):
    """Frame in, JSON and a control signal out. Crashes once per container when told to."""
    def handle(inputs):
        seq = inputs.meta["sequence"]
        if seq == CONFIG.get("crashAt") and not os.path.exists("/data/crashed"):
            open("/data/crashed", "w").close()
            os._exit(9)
        if seq == CONFIG.get("hangAt") and not os.path.exists("/data/hung"):
            open("/data/hung", "w").close()
            time.sleep(60)
        x = find_square(inputs.frame.memory, 320, 240)
        return sdk.NodeOutput(value={"sequence": seq, "x": x, "version": VERSION, "gain": CONFIG.get("gain", 1)},
                              signals={"found": x is not None})
    sdk.run_node("lab.analyze", handle, on_configure=CONFIG.update)


def count(sdk):
    """Stateful: the count survives checkpoints, restarts and live replacement."""
    state = {"n": 0}

    def handle(inputs):
        state["n"] += 1
        return sdk.NodeOutput(value={"n": state["n"], "version": VERSION})
    sdk.run_node("lab.count", handle, on_configure=CONFIG.update,
                 on_checkpoint=lambda: sdk.blob(json.dumps(state).encode()),
                 on_restore=lambda p: state.update(json.loads(bytes(p.memory))))


def slow(sdk):
    def handle(payload, meta):
        time.sleep(float(CONFIG.get("delayMs", 20)) / 1000)
        return sdk.tensor(bytes(payload.memory), sdk.ElementType.UINT8, (240, 320, 1), sdk.MediaType.IMAGE)
    sdk.run_processor("lab.slow", handle, on_configure=CONFIG.update)


def record(sdk):
    """Joins whatever is wired to it and stores it: SQLite plus JSON lines on a persistent volume."""
    db = sqlite3.connect("/data/results.db")
    db.execute("create table if not exists results (node text, sequence integer, body text)")

    def handle(inputs):
        body = {k: v for k, v in inputs.values.items()}
        body["frameBytes"] = len(inputs.frame.memory) if inputs.frame else 0
        seq = inputs.meta.get("sequence")
        name = CONFIG.get("name", "record")
        with db:
            db.execute("insert into results values (?, ?, ?)", (name, seq, json.dumps(body)))
        with open("/data/results.jsonl", "a", encoding="utf-8") as f:
            f.write(json.dumps({"node": name, "sequence": seq, **body}) + "\n")
    sdk.run_node("lab.record", handle, on_configure=CONFIG.update)


ROLES = {f.__name__: f for f in (camera, classify, analyze, count, slow, record)}

if __name__ == "__main__":
    role = sys.argv[1] if len(sys.argv) > 1 else "selftest"
    if role == "selftest":
        selftest()
    elif role in ROLES:
        import mvf_sdk
        ROLES[role](mvf_sdk)
    else:
        sys.exit(f"unknown role {role!r}: selftest, {', '.join(ROLES)}")
