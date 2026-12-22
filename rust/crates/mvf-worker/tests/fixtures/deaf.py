"""Handshakes, then never reads stdin again: it does not exit on stdin EOF, so only the OS can stop
it when the host dies (PR_SET_PDEATHSIG on Linux, a kill-on-close Job Object on Windows)."""
from mvf_sdk import channel
import time

wire = channel()
wire.send({"type": "hello", "protocol": 1, "moduleId": "test.deaf",
                             "capability": "classifier"})
time.sleep(600)
