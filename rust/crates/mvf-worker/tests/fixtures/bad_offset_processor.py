"""A processor that points at a slot it does not own (offset 0)."""
from mvf_sdk import channel

wire = channel()
wire.send({"type": "hello", "protocol": 1, "moduleId": "test.bad-offset",
                             "capability": "processor"})
for msg in wire.messages():
    if msg.get("type") == "shutdown":
        break
    if msg.get("type") == "execute":
        wire.send({"type": "result", "id": msg["id"],
                                     "frame": {"shm": {"offset": 0}}})
