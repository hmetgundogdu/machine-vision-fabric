# Rules for this repository

One rule set for every contributor and coding agent. `CLAUDE.md` only imports this file.

## Product

MVF runs machine vision lines on edge PCs (panel, industrial and NUC class), Windows first, Linux
and macOS too. A line must run without a central server. The plan is
[issue #40](https://github.com/hmetgundogdu/machine-vision-fabric/issues/40); the decisions are in
[docs/adr](docs/adr/) and [docs/architecture.md](docs/architecture.md).

## Three rules

1. **Simple first.** Write nodes with the SDK, connect them in one file, `mvf run`. A feature that
   makes this case longer is redesigned or left out.
2. **One door.** Everything outside a PC reaches its lines through the agent (`mvf-agent`).
3. **Production does not depend on management.** Camera and PLC traffic never passes through it.

## Architecture

- The engine is Rust (`rust/`, the `mvf` executable).
- A node is one native process. No containers, no OCI, no WSL
  ([ADR-0010](docs/adr/0010-native-bundles.md)).
- Node SDKs: Python, C++ and C# (`src/sdk/`).
- The graph is strict and typed. Data edges and control edges stay separate. Types are checked when
  the graph loads and again at run time. No loose object passing.
- Preprocessing, inference and postprocessing belong in one node, so GPU data never crosses a
  process. Split a node only for a separate failure domain, update cycle, dependency set or
  language.
- Telemetry and uploads are optional and never block the frame path.
- Simulators first: nothing may need real cameras or PLCs to be tested.
- Keep vendor SDKs behind adapter nodes, out of the core.

## Working

- Before a pull request: `cargo fmt --all -- --check`,
  `cargo clippy --workspace --all-targets --locked -- -D warnings`, `cargo test --workspace --locked`
  (in `rust/`), and `python tools/check_links.py`.
- Never delete or weaken a test to make it pass.
- Say what was not tested. Never count it as passed.
- Never deploy to or change a production line without the owner's explicit approval.
- A change to behaviour updates its page under `docs/`.
- One version for the CLI and every SDK: see [docs/versioning.md](docs/versioning.md).
