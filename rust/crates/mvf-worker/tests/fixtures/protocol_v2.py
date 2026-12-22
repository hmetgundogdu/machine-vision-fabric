"""Speaks JSON lines, as the removed protocol v1 did."""
import json
import sys
import time

sys.stdout.write(json.dumps({"type": "hello", "protocol": 1, "moduleId": "test.v2",
                             "capability": "classifier"}) + "\n")
sys.stdout.flush()
time.sleep(30)
