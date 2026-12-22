# Write a node

A node is a function. Its ports and config come from its signature.

```python
from mvf_sdk import node, Image, Result

@node
def inspect(image: Image, threshold: float = 0.8) -> Result:
    score = image.numpy().mean() / 255
    return Result(ok=score > threshold, score=score)
```

| In the signature | Becomes |
|---|---|
| a parameter of type `Image`, `Tensor`, `Result` or `dict` | an input port with that name |
| any other parameter (`float`, `int`, `str`, `bool`) | config; required without a default |
| returns `Image` / `Tensor` / `Result` or `dict` | the output `image` / `tensor` / `result` |
| returns a `tuple` | one image or tensor, and one result |
| a generator without inputs | a source |

Each node is a directory with `main.py`, and a `pyproject.toml` when it needs packages. Do not call
a serve function: `mvf` imports the file and runs the node. `print` and `mvf_sdk.log` end up in the
line's log.

Keep preprocessing, inference and postprocessing in one node, so GPU data never crosses a process.
Split a node only for a separate failure domain, update cycle, dependency set or language.

## C++ and C#

A node is an executable named with `run` in `mvf.yaml`: `mvf/sdk.hpp`
([`src/sdk/cpp`](../src/sdk/cpp/README.md)) or
[`Mvf.Worker`](../src/sdk/dotnet/Mvf.Worker/README.md). `run_processor`, `run_classifier` and
`run_analyzer` declare their ports themselves; their config is passed through unchecked.

## Without the SDK's declaration

Write a `node.yaml` next to the program. It declares ports, artifact and lifecycle:
[node contract](reference/node-contract.md), [worker protocol](../protocol/worker-v2.md).
The lower-level Python calls (`run_processor`, `run_node`, ...) work the same way; examples are in
[`modules/`](../modules/README.md). Watch a running line with the [terminal panel](tui.md).
