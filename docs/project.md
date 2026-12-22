# One command for a whole line: `mvf.yaml`, `mvf up`, `mvf down`

A pipeline says how nodes are connected. A line also needs images, module contracts, model and calibration files,
and somebody watching. `mvf.yaml` names them once; `mvf up` does the rest.

```bash
mvf up              # start, follow the log, Ctrl+C stops
mvf up --tui        # the same with the terminal panel; q stops
mvf up -d           # leave it running; `mvf manage tui` shows it
mvf down            # stop; volumes, live edits and history stay
```

```yaml
name: gasleak
pipeline: pipelines/line.yaml
images:                                   # name -> OCI layout or archive
  acme/app:1.0.0: out/images/app
build: [bash, tools/build.sh]             # your own builder; runs when an image is missing, or with --build
modules: [manifests]                      # contracts (files, or directories of them)
files:                                    # file in an artifact volume -> where it is here
  model/model.xml: models/v3/model.xml
config:                                   # fields that differ from the pipeline's
  camera: { loop: true }
run: [--mode, pipelined]                  # more `mvf run` arguments
egress:                                   # the live stream; nothing is published without this
  nodes: [camera, inspect]                # whose outputs may leave; every node's state does
  listen: ["ws://127.0.0.1:8091"]
  args: []                                # more `mvf-egress serve` arguments, such as --pki DIR
```

Only `name` and `pipeline` are required. Paths are relative to the file. An unknown key is an error.

## What `up` does

1. Imports images that are new or changed.
2. Pins the project's contracts to those images. They go before published modules and are not published: change a
   module, run `mvf up`, and nothing has to be versioned while you develop.
3. Pins the digest of every artifact file whose pipeline entry has none (`"@sha256"`). A written digest stays, and a
   file that differs from it is refused.
4. Deploys, exactly like `mvf deploy apply`. Run again after a change, it replaces only the nodes that changed; run
   again without one, it does nothing. `mvf deploy status|logs|rollback <name>` work on it.
5. Starts `mvf-egress` for this line. It ends with the line. If it cannot start, `up` says so and the line runs.

`build` runs a command from the project file, as `make` would. Read the file of a project you did not write.

`up` does not restart a line after a reboot; that is left to the OS.
