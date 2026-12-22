# The agent

One `mvf-agent` per PC. It starts every installed line that should run, after a reboot too, restarts
one that dies, and is the only thing that manages lines. It is not in the frame path: each line is
its own `mvf run`, so stopping or updating the agent stops no line.

```bash
mvf agent install                              # once, as administrator / root
mvf agent add knob-line-1.0.0-win-x64.mvf      # install and start; also updates a line
mvf agent status                               # every line on this PC
mvf agent stop --all                           # stop the lines on purpose
```

Also: `start`, `stop <line>`, `logs <line>`, `rollback <line>`, `remove <line>`, and `status --json`.
Without an installed agent the same commands work on the lines of your own user, which is how to
try them on a developer PC.

## The service

| | Windows | Linux |
|---|---|---|
| Runs as | service `mvf-agent`, `NT AUTHORITY\LocalService` | systemd unit, user `mvf` |
| Lines and state | `%ProgramData%\mvf` | `/var/lib/mvf` |
| Who may command it | the service account and Administrators | user `mvf` and root |

`mvf agent install --trust-signer keys/signer.pub` makes the PC accept only bundles signed by that
key, whoever adds them.

## Keeping lines healthy

- A dead line is started again after 1, 2, 4, 8 and 16 seconds; after five starts that did not last
  ten minutes it is reported `failed` and left alone until `mvf agent start`.
- `status` shows the state, the camera rate and the result rate separately, the slowest node's p99
  latency and missed deadlines.
- Per line: `--memory-mib`, `--cpus`, `--priority`, `--deadline-ms`, `--disk-quota-mib` (4096 by
  default). Memory and CPU limits cover all processes of the line: a Job Object on Windows, a cgroup
  on Linux. A limit that cannot be applied stops the start.
- Logs are rotated at 10 MiB, two old files kept. A line over its disk quota takes no new version.
- GPU memory and time are not partitioned.

## Operator windows

A service has no desktop. A window a node shows runs in the user's session (`mvf-display-host`); mark
it `required: false` so the line never depends on it.
