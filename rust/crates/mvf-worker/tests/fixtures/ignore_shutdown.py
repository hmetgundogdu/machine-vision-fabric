"""Answers execute but ignores `shutdown` and stdin EOF: only a forced kill stops it."""
from mvf_sdk import channel
import time

wire = channel()
wire.send({"type": "hello", "protocol": 1, "moduleId": "test.stubborn",
                             "capability": "classifier"})
for msg in wire.messages():
    if msg.get("type") == "execute":
        wire.send({"type": "result", "id": msg["id"],
                                     "classification": {"label": "stubborn"}})
while True:
    time.sleep(1)
