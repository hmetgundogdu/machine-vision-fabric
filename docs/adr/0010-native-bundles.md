# ADR-0010: native bundles are the deployment unit

- **Status:** Accepted
- **Date:** 2026-12-22
- **Issue:** [#40](https://github.com/hmetgundogdu/machine-vision-fabric/issues/40)
- **Supersedes:** [ADR-0008](0008-container-first.md)

## Context

The target PCs run Windows. The container path needs WSL2 there, and GPU inferences stalled under
WSL2 (about 6 % of them, for 0.5 s). What MVF is for is operating many lines: install, start after a
reboot, change config, update and roll back. A container runtime adds nothing to that on these PCs.

## Decision

1. A node is one native process with its own environment.
2. The unit of deployment is one versioned **bundle** per OS and architecture. It carries the
   pipeline, the node executables, a private Python with pinned packages where needed, models and
   default config. The edge PC needs no Python, container runtime or network.
3. A node runs with the permissions of its service account and the host's drivers. MVF makes no
   sandbox claim. A contract field that a native process cannot enforce is rejected.
4. OCI, Docker, WSL, HCS and any new isolation engine are out. The last container runtime is kept
   on the branch
   [`archive/container-runtime`](https://github.com/hmetgundogdu/machine-vision-fabric/tree/archive/container-runtime).
5. No compatibility is kept with the container or .NET project formats. Old commands and formats are
   removed, not deprecated.

## What still applies from earlier decisions

| ADR | Still applies | Does not apply |
|---|---|---|
| [0002](0002-p0-runtime.md) | One negotiation and one replacement protocol for every backend. Vendor-neutral GPU compute (`wgpu`). Measure before claiming. | OCI store, `runc`/`crun`, sandbox-by-default, CDI. |
| [0003](0003-network-fabric.md) | The graph stays local; networking is only for external devices. Sources are worker nodes. Credentials are never logged. | Per-node namespaces, `nftables`, published ports. A native node shares the host network. |
| [0005](0005-storage-fabric.md) | A node declares mounts and the deployment decides the sources. Volume types, lifecycle, digest-pinned artifacts, path safety. | Mount enforcement by a sandbox. A native node runs with its account's file system. |
