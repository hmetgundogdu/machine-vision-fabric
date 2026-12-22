# Write a node

A node is a small program that receives typed inputs and returns results.

```python
from mvf_sdk import run_processor, blob

def transform(payload, meta):
    return blob(bytes(255 - b for b in payload.memory))   # read in place from shared memory

run_processor("py.invert", transform)
```

C++ uses `mvf/sdk.hpp` ([`src/sdk/cpp`](../src/sdk/cpp/README.md)); C# builds a worker executable
with [`Mvf.Worker`](../src/sdk/dotnet/Mvf.Worker/README.md). Examples are in [`modules/`](../modules/README.md).

## Contract

Declare ports, artifact and lifecycle in `node.yaml`:

```yaml
apiVersion: mvf.dev/v1alpha1
kind: NodeContract
metadata: { id: py.invert, version: 1.0.0 }
spec:
  ports:
    inputs:  [{ name: frame, channel: data, type: frame }]
    outputs: [{ name: frame, channel: data, type: frame }]
  artifacts:
    - { backend: worker, runtime: python, entry: invert.py, protocol: 1 }
  lifecycle: { replacement: stateless }
```

Keep preprocessing, inference and postprocessing in one node. Split a node only for a separate
failure domain, update cycle, dependency set or language.

Reference: [node contract](reference/node-contract.md), [graph primitives](reference/graph-primitives.md),
[worker protocol](../protocol/worker-v2.md). Run a graph with the terminal panel: [TUI](tui.md).
