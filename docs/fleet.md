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
mvf fleet stop pc-3 knob-line                      # and: start, rollback
mvf fleet config pc-3 knob-line site.yaml
```

A rollout changes one PC first. The next one only follows after the line has run for 20 seconds on
the new version; if a PC fails to apply it, or the line falls over, the rollout stops there. An
offline PC catches up when it returns. `mvf fleet revoke` refuses a PC or a person from then on.
Every command is in `audit.jsonl`.

A PC owns its settings. `fleet config` sends a site file once: after the PC has applied or refused it,
the server forgets it, so a later `agent config set` on the PC stays through `stop`, `start`,
`rollout` and `rollback`. A file sent to an offline PC still replaces what is there when it returns.

Charts and alerts: point Prometheus at each agent's `/metrics` ([agent](agent.md)) and use Grafana.
Images go to S3-compatible storage; remote desktop is a VPN's job.
