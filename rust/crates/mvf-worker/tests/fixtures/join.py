"""A general node (`run_node`): a frame, a JSON value and a control signal in; a frame, a JSON value and
signals out."""
import sys

from mvf_sdk import NodeOutput, blob, run_node

MODE = {"m": "join"}


def handle(inputs):
    if MODE["m"] == "undeclared":
        return NodeOutput(signals={"nope": True})
    v = inputs.values.get("v")
    first = inputs.frame.memory[0] if inputs.frame is not None else None
    return NodeOutput(value={"seq": inputs.meta.get("sequence"), "first": first, "v": v, "keys": sorted(inputs.values)},
                      signals={"even": inputs.meta.get("sequence", 0) % 2 == 0})


run_node("t.join", handle, on_configure=lambda c: MODE.update(c))
