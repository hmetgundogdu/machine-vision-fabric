"""Writes into its read-only input payload (forbidden by the protocol) and replies normally."""
from mvf_sdk import channel
import mmap
import os

fd = os.open(os.environ["MVF_ARENA_PATH"], os.O_RDWR)
arena = mmap.mmap(fd, 0)
wire = channel()
wire.send({"type": "hello", "protocol": 1, "moduleId": "test.mutate-input",
                             "capability": "classifier"})
for msg in wire.messages():
    if msg.get("type") == "shutdown":
        break
    if msg.get("type") == "execute":
        offset = msg["frame"]["shm"]["offset"] + 192
        arena[offset] = (arena[offset] + 1) % 256
        wire.send({"type": "result", "id": msg["id"],
                                     "classification": {"label": "mutated"}})
