---
name: mvf
description: Create, check and deploy a machine vision line with MVF (`mvf.yaml`, nodes in Python, C++ or C#). Use when asked to build or change an MVF project, bundle it, or manage lines on edge PCs.
---

# MVF projects

**Never deploy to, stop or change a line on a real production PC without the user's explicit
approval for that action.** That covers `mvf agent` with `--host`, and every `mvf fleet` command
except `status`. Building, checking, running locally with a simulated camera and bundling are safe.
A bundle sent with `--host` or `fleet rollout` must be signed (`mvf bundle --sign`) by a key the PC
trusts; never turn that off (`allowUnsignedFromNetwork`) unless the user asks for it.

## Make a line

1. `mvf new <name>` creates a project that already runs: a three-node line like the one below.
2. Edit `mvf.yaml` and one directory per node under `nodes/`.
3. `mvf check --json` until `ok` is true. Each error has `file`, `line`, `code`, `message`. It also
   installs the nodes' Python packages into `.mvf/`, which may need the network.
4. `mvf run --max-cycles 20 --json` and read the output: `{"log":…}` lines carry what the nodes
   `log()`, the last `{"report":…}` line says how the run ended. (`{"record":…}` lines appear only
   when the flow ends in a recording sink.)
5. `mvf bundle --json` makes the file for the edge PC. It carries its own Python, so unset
   `MVF_PYTHON` first.

Read the user docs instead of guessing: [mvf.yaml](https://github.com/hmetgundogdu/machine-vision-fabric/blob/main/docs/project.md),
[write a node](https://github.com/hmetgundogdu/machine-vision-fabric/blob/main/docs/nodes.md), [bundle and deploy](https://github.com/hmetgundogdu/machine-vision-fabric/blob/main/docs/deploy.md),
[agent](https://github.com/hmetgundogdu/machine-vision-fabric/blob/main/docs/agent.md), [JSON Schema](https://github.com/hmetgundogdu/machine-vision-fabric/blob/main/schemas/mvf.schema.json).

## A three-node line

Each block's first line names its file. The camera is simulated and the `plc` node only logs the
decision: talk to the real PLC (its protocol and library) inside that node, and keep its address in
the node's `config`, overridden per device by the [site file](https://github.com/hmetgundogdu/machine-vision-fabric/blob/main/docs/deploy.md#site-config).

```yaml
# mvf.yaml
name: part-check
version: 1.0.0
nodes:
  camera:  { path: nodes/camera }
  inspect: { path: nodes/inspect, config: { threshold: 0.5 } }
  plc:     { path: nodes/plc }
flow:
  - camera -> inspect -> plc
```

```python
# nodes/camera/main.py
import time

from mvf_sdk import node, Image


@node
def camera(fps: float = 5.0):
    number = 0
    while True:
        value = 220 if number % 2 == 0 else 30
        yield Image(bytes([value]) * (64 * 48), width=64, height=48)
        number += 1
        time.sleep(1 / fps)
```

```python
# nodes/inspect/main.py
from mvf_sdk import node, Image, Result


@node
def inspect(image: Image, threshold: float = 0.8) -> Result:
    score = image.mean() / 255
    return Result(ok=score > threshold, score=score)
```

```python
# nodes/plc/main.py
from mvf_sdk import node, log, Result


@node
def plc(result: Result) -> None:
    log("OK" if result.ok else "REJECT")
```

A node that needs packages has a `pyproject.toml` next to `main.py`; `requirements.lock` is written
for it. Keep preprocessing, inference and postprocessing in one node.

## Windows line PCs

Before putting a line on one, read
[what goes wrong](https://github.com/hmetgundogdu/machine-vision-fabric/blob/main/docs/windows.md).
In short:

- Ask first: is there an operator screen? Then `mvf agent install --user`, not the service, for the
  account that is logged on (`--account` if the prompt is another one's).
- Unsigned `mvf.exe` may be blocked by antivirus. Tell the user; never work around it.
- Node ids are lower-case with `-`. In a `node.yaml`, `runtime: python-node` is a file with `@node`;
  `runtime: python` is a script that serves itself.
- First GPU start is slow: raise `readinessTimeoutMs` (at most 600000) and keep the model cache at a
  fixed path outside the bundle, writable by the account that runs the line.
- Take camera, threshold and PLC values from what runs today, never from an example. Outputs off
  until tested; say that the line then signals nothing.
- Try the bundle with sample images on a developer PC before copying it to the line PC.

## Error codes

| Code | Meaning |
|---|---|
| `project.missing`, `project.yaml` | no `mvf.yaml`, or it is not valid |
| `project.node-missing`, `project.file-missing`, `project.path-outside`, `project.node-kind` | a node's directory or program |
| `project.declaration` | the node's signature cannot be read |
| `python.environment` | interpreter or packages |
| `config.unknown`, `config.type`, `config.required` | a node's config |
| `flow.syntax`, `flow.unknown-node`, `flow.port`, `flow.no-fit`, `flow.ambiguous` | a connection |
| `site.invalid` | the device's site file |
| `graph.*` | the typed graph refused the result |
| `bundle.failed` | packing |

`mvf agent status --json` lists each line's `state`, `version`, camera and result rate.
