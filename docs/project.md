# One command for a line: `mvf.yaml`, `mvf up`, `mvf down`

```bash
mvf up              # start in this terminal; Ctrl+C stops it
mvf up --tui        # the same with the terminal panel; q stops
mvf up -d           # leave it running; `mvf manage tui` shows it
mvf down            # stop it; volumes and live edits stay
```

```yaml
name: gasleak
pipeline: pipelines/line.yaml
config:                                   # fields that differ from the pipeline's
  camera: { loop: true }
run: [--mode, pipelined]                  # more `mvf run` arguments
egress:                                   # the live stream; nothing is published without this
  nodes: [camera, inspect]                # whose outputs may leave; every node's state does
  listen: ["ws://127.0.0.1:8091"]
  args: []                                # more `mvf-egress serve` arguments, such as --pki DIR
```

Only `name` and `pipeline` are required. Paths are relative to the file. An unknown key is an error.

`up` starts `mvf run` for the pipeline, so there is no second way of running anything. With `-d`
it returns once every node is ready, and the logs are in `.mvf/up/`. `up` does not restart a line
after a reboot; that is the agent's job ([issue #46](https://github.com/hmetgundogdu/machine-vision-fabric/issues/46)).
