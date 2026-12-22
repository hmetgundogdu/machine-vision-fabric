# MVF

[![CI](https://github.com/hmetgundogdu/machine-vision-fabric/actions/workflows/ci.yml/badge.svg)](https://github.com/hmetgundogdu/machine-vision-fabric/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

**Run machine vision lines on edge PCs, and manage them from anywhere.**

Writing a vision script is easy. Keeping it running on ten edge PCs is not: installing
dependencies, starting after a reboot, changing a threshold, updating without breaking the line.
MVF is being built to do that part
([plan](https://github.com/hmetgundogdu/machine-vision-fabric/issues/40)).

- **Write** nodes in Python, C++ or C#, each with its own dependencies.
- **Connect** them in one YAML file.
- **Ship** one file. The edge PC needs no Python and no internet.

## Example

```python
# nodes/inspect/main.py
from mvf_sdk import node, Image, Result

@node
def inspect(image: Image, threshold: float = 0.8) -> Result:
    score = image.numpy().mean() / 255
    return Result(ok=score > threshold, score=score)
```

```yaml
# mvf.yaml
name: knob-line
version: 1.0.0

nodes:
  camera:  { path: nodes/camera }
  inspect: { path: nodes/inspect, config: { threshold: 0.5 } }
  plc:     { path: nodes/plc }

flow:
  - camera -> inspect -> plc
```

```bash
mvf new knob-line   # this project, with a simulated camera
cd knob-line
mvf run             # check, prepare, start; Ctrl+C stops
```

## On the edge PC

```bash
mvf bundle                                            # on your PC: makes one file
mvf agent install                                     # on the edge PC, once
mvf agent add knob-line-1.0.0-win-x64.mvf             # starts now and after every reboot
```

## Learn more

[Install](docs/install.md) · [Write a node](docs/nodes.md) · [mvf.yaml](docs/project.md) ·
[Deploy](docs/deploy.md) · [Agent](docs/agent.md) · [Fleet](docs/fleet.md) · [Architecture](docs/architecture.md) · [Skill for coding agents](skills/mvf/SKILL.md)

[Apache-2.0](LICENSE)
