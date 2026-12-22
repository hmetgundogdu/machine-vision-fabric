"""A processor that writes a corrupt descriptor header into its output slot."""
from mvf_sdk import channel
import mmap
import os

fd = os.open(os.environ["MVF_ARENA_PATH"], os.O_RDWR)
arena = mmap.mmap(fd, 0)
wire = channel()
wire.send({"type": "hello", "protocol": 1, "moduleId": "test.bad-header",
                             "capability": "processor"})
for msg in wire.messages():
    if msg.get("type") == "shutdown":
        break
    if msg.get("type") == "execute":
        offset = msg["out"]["offset"]
        arena[offset:offset + 8] = b"NOTMVF1!"
        wire.send({"type": "result", "id": msg["id"],
                                     "frame": {"shm": {"offset": offset}}})
