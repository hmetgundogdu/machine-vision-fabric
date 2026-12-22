# MVF

[![CI](https://github.com/hmetgundogdu/machine-vision-fabric/actions/workflows/ci.yml/badge.svg)](https://github.com/hmetgundogdu/machine-vision-fabric/actions/workflows/ci.yml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

**Run machine vision lines on edge PCs, and manage them from anywhere.**

Writing a vision script is easy. Keeping it running on ten edge PCs is not: installing
dependencies, starting after a reboot, changing a threshold, updating without breaking the line.
MVF is being built to do that part: nodes in Python, C++ or C#, connected in a strict typed graph,
shipped as native bundles. No containers. The plan is
[issue #40](https://github.com/hmetgundogdu/machine-vision-fabric/issues/40).

`main` is between releases: the commands below run from a checkout.

## Example

```yaml
# examples/basic/pipeline.yaml: camera -> invert -> record
apiVersion: mvf.dev/v1alpha1
kind: Pipeline
metadata: { name: basic }
spec:
  execution: { policy: legacy-native }
  nodes:
    - { id: cam, builtin: synthetic-source, config: { width: 4, height: 2, frames: 100 } }
    - { id: invert, builtin: invert }
    - { id: sink, builtin: record }
  edges:
    data:
      - { from: cam.frame, to: invert.frame }
      - { from: invert.frame, to: sink.frame }
  run: { maxCycles: 5 }
```

```bash
cargo build --release --manifest-path rust/Cargo.toml -p mvf-cli
rust/target/release/mvf legacy validate examples/basic/pipeline.yaml
rust/target/release/mvf legacy run examples/basic/pipeline.yaml
```

## Learn more

[Install](docs/install.md) · [Write a node](docs/nodes.md) · [Project file](docs/project.md) ·
[Deploy](docs/deploy.md) · [Remote access](docs/agent.md) · [Architecture](docs/architecture.md)

[Apache-2.0](LICENSE)
