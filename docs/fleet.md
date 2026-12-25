# Fleet

One server that knows what every line of every PC should be. Each PC's agent connects out to it,
reports what is, and applies what differs, so a site opens no inbound port. Lines start, run and
recover without the server, and it is never part of a production decision.

```bash
mvf fleet init fleet --name fleet.plant            # on the server
mvf fleet enrol fleet pc-3 --site plant-a          # once per PC
mvf fleet user fleet alice --role operator
mvf fleet serve fleet                              # port 7444
```

On the PC, copy `ca.pem` and `clients/pc-3.pem`, `clients/pc-3.key`, then set in `agent.json`:

```json
{ "device": "pc-3", "server": "fleet.plant", "serverPki": "C:/ProgramData/mvf/fleet-pki" }
```

From your own PC (with `ca.pem` and `clients/alice.*`), add `--server fleet.plant --pki pki --as alice`:

```bash
mvf fleet status                                   # inventory, health, desired against actual
mvf fleet rollout knob-line-1.1.0-win-x64.mvf --to pc-1,pc-2,pc-3
mvf fleet stop pc-3 knob-line                      # and: start, restart, rollback
mvf fleet watch pc-3 knob-line                     # its graph and cycles, as lines of JSON
mvf fleet config pc-3 knob-line site.yaml
```

A rollout changes one PC first. The next one only follows after the line has run for 20 seconds on
the new version; if a PC fails to apply it, or the line falls over, the rollout stops there. An
offline PC catches up when it returns. `mvf fleet revoke` refuses a PC or a person from then on.
Every command is in `audit.jsonl`.

A PC downloads only what changed: it tells the server which files it has, and the server makes the
bundle without them (kept for a day for the next PC with the same). Going back with
`rollback` to a version the PC still keeps downloads nothing. A PC or server with an earlier `mvf`
moves the whole bundle. `rollout` still sends the whole bundle to the server.

A PC installs a rolled-out bundle only if it is signed by a signer that PC trusts; see
[bundles from the network](agent.md#bundles-from-the-network). This is a breaking change: sign with
`mvf bundle --sign` and give each PC the key, or opt that PC out, before updating its agent.

A PC applies one change at a time and keeps reporting while it does, however long the download and
start take: `status` shows it online and the change `pending`, with the step it is in and its percent
(`pending: download 45%`). `mvf agent status` on the PC says
[how far it is](agent.md#following-an-update).

A PC owns its settings. `fleet config` sends a site file once: after the PC has applied or refused it,
the server forgets it, so a later `agent config set` on the PC stays through `stop`, `start`,
`rollout` and `rollback`. A file sent to an offline PC still replaces what is there when it returns.

## Certificates

`fleet status` shows the days left of the server's certificate and of each PC's, and warns from 30
days on. On the server, renew with `mvf agent pki renew fleet/pki --name fleet.plant` and restart
it. Run `mvf fleet enrol` or `mvf fleet user` again for a new PC or person certificate and copy it
over; a PC's `site` is kept unless you give another.

## Watching a line

`fleet watch` prints the graph of a line and then its cycles: what every node produced, on which
port, how long it took, and whether the cycle was accepted. Nothing is sent until someone asks, and
it starts within about five seconds.

- State and timing come from every node. What a node produced comes only from the nodes named in the
  project's `egress` section (or a `collect` rule of the PC).
- An `observer` sees state and timing; the data needs an `operator`.
- The stream is sampled, at most two cycles a second; `skipped` counts those left out. Images are
  downscaled to 320×240, a tensor shows its first 64 values, a JSON output over 8 KiB is left out.
- The server keeps the last 40 cycles of a watched line in memory and nothing on disk. Who watches
  what is in `audit.jsonl`.

A line started by an earlier agent cannot be watched until it is restarted.

Charts and alerts: point Prometheus at each agent's `/metrics` ([agent](agent.md)) and use Grafana.
Images go to S3-compatible storage; remote desktop is a VPN's job.
