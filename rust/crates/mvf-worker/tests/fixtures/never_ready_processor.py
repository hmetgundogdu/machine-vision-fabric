"""Announces an asynchronous warmup and never finishes it."""
from mvf_sdk import channel
import time

wire = channel()
wire.send({"type": "hello", "protocol": 1, "moduleId": "test.never-ready-processor",
                             "capability": "processor", "ready": False})
while True:
    time.sleep(1)
