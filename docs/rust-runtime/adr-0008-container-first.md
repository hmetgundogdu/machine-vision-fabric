# ADR-0008: Containers are the only execution unit for application nodes (#39)

Status: accepted, implemented on Linux. Windows (HCS): **BLOCKED**, see [below](#windows).

## Decision

1. **An application node is an OCI image.** A pipeline runs under an execution policy,
   `spec.execution.policy`:
   - `containers` is the default. Every node that is not a graph primitive must have only `oci`
     artifacts.
   - `legacy-native` allows workers, builtins and compute kernels. It exists for migration and as a
     behavioural reference.
2. **There is no fallback, automatic or manual.** The two policies have disjoint commands: `mvf run`,
   `mvf validate`, `mvf bundle` and `mvf deploy` take only `containers` pipelines, `mvf legacy run`
   and `mvf legacy validate` take only `legacy-native` ones. No flag, environment variable or missing
   container runtime converts one into the other.
3. **The policy is enforced twice.** Graph validation refuses native nodes
   (`graph.execution.native-node`). The engine binds its backend registry to the graph's policy once
   (`BackendRegistry::under`), so start, restart, recovery and live replacement all refuse a native
   contract (`negotiation.native-execution-forbidden`).
4. **A contract that lists a container *and* a native artifact is refused**, not silently reduced: an
   alternative that must never run is a fallback waiting to happen.
5. **The engine, the supervisor, the display host and the graph primitives stay host processes.** They
   are infrastructure and hold no application code.

## Who owns what

| Step | Owner | Tool |
|---|---|---|
| Write and test a module | developer | anything; no MVF needed |
| Build the image | developer | any OCI builder (`podman`, `buildah`, `docker`) |
| Publish: contract + image digest | developer | `mvf module publish` |
| Compose a graph, pin files | integrator | `pipeline.yaml` |
| Ship to a machine without a network | integrator | `mvf bundle create` |
| Import, run, update, roll back | MVF on the edge | `mvf deploy …` |
| Create the container | the OS | `crun` or `runc`, driven by MVF |

`mvf up` ([project.md](project.md)) does the last three rows of an integrator in one command, and runs the
project's own build command when an image is missing. MVF itself does not build images, install language runtimes, or implement a container runtime.

## Module contract

`module.yaml` is a node contract whose artifact names an image but no digest. Publishing resolves the
image, pins the digest and stores the contract as `<catalog>/<id>/<version>/node.yaml`. A published
version is immutable. Pipelines refer to `module: <id>@<version>`.

One image can serve several nodes: `args` replaces the image's default command and keeps its
entrypoint. Nodes that share an image share every byte on disk.

```yaml
artifacts: [ { backend: oci, image: "acme/inspect:1.2.0", args: [record] } ]
```

## Node process interface

The protocol ([worker-v2](../../protocol/worker-v2.md)) took exactly one frame in. Graphs made only of
containers need joins, JSON-only nodes, sinks and control outputs, which used to be host builtins. A
node process now takes one shared-memory input plus any number of `json`, `classification`, `value`
and `signal` inputs, and emits `signal` outputs. The child announces this with the `inputs` feature;
older SDKs keep working for the contracts they could serve before. In Python: `mvf_sdk.run_node`.

## Users, files and devices

- **Any `USER`.** Shared files (arena, surfaces, managed volumes) belong to a supplementary group every
  node runs with, so an image does not have to run as root to reach its arena.
- **GPU through CDI.** MVF reads the standard CDI files (`/etc/cdi`, `/var/run/cdi`). A contract that
  targets the GPU must name the device. `fallback: deny` (the default) makes a missing GPU a start
  failure; `fallback: cpu` is logged as a placement note, and the node then receives no accelerator.
  `MVF_TARGET` tells the node what was negotiated. `mvf container cdi` writes a spec for the host's
  Intel GPU.
- **Multi-file artifacts.** An `artifact` volume can pin several files that are mounted together, as
  an OpenVINO model (`.xml` + `.bin`) needs.

## Deployments

`mvf deploy` keeps immutable revisions. Applying a revision to a running deployment compares it with
the current one:

- same nodes, edges, volumes and run settings: only the nodes whose contract or config changed are
  replaced, one by one, by the engine's live replacement;
- anything else: the engine restarts.

A revision that does not become ready is abandoned, nodes already promoted go back, and the old
revision keeps running. `mvf deploy rollback` uses the same path in the other direction.

## Windows

Windows containers need the Host Compute Service, the `Containers` feature and an administrator (or a
Hyper-V Administrators member). MVF has no HCS backend. `mvf host` reports what it found, and `mvf run`
refuses to start with the reasons. **Status on the development machine: BLOCKED**, because the feature
is disabled and HCS answers `0x8037011B` (access denied) to this user, so a backend could neither be
developed against nor verified on it. Writing one unverified would be the fake implementation the
issue forbids.

What the measurements say about choosing Windows images (compressed, from the registry manifests,
2026-12-21):

| Base image | Compressed |
|---|---|
| `python:3.12-alpine` | 18 MB |
| `ubuntu:24.04` | 30 MB |
| `python:3.12-slim-bookworm` | 45 MB |
| `windows/nanoserver:ltsc2025` | 195 MB |
| `windows/servercore:ltsc2025` | 2,356 MB |

Process isolation also ties an image to the host's build (`10.0.26100` here). Python and OpenVINO
wheels generally expect more of Windows than Nano Server offers, so a Windows inference node should be
planned at Server Core size until a smaller base is proven. That is a prediction, not a measurement.

**WSL2 comparison (#27).** The Linux backend runs unchanged in a WSL2 distribution: real `crun`
containers, cgroup limits, restricted networking, bind-mounted display surfaces (WSLg windows stay
empty inside a Remote Desktop session), and
the Intel GPU through `/dev/dxg`. It costs a Linux VM on the machine. It is a development path today;
whether it is acceptable on an edge PC is the site's decision.

## Consequences

- Existing examples and tests that use workers or builtins say `policy: legacy-native`.
- `mvf import` produces legacy pipelines: a migrated graph still needs images before it can be deployed.
- A host without `crun`/`runc` can validate and bundle nothing that needs negotiation; it fails early
  with the reason instead of running something else.
