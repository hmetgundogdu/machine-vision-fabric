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
mvf fleet config pc-3 knob-line site.yaml          # the whole site file, once
mvf fleet set pc-3 knob-line inspect.threshold 0.85 --based-on 4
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

A command about a line the server has not commanded before leaves it running or stopped as the PC
reports it.

A PC owns its settings. `fleet config` sends a site file once: after the PC has applied or refused it,
the server forgets it, so a later `agent config set` on the PC stays through `stop`, `start`,
`rollout` and `rollback`. A file sent to an offline PC still replaces what is there when it returns.

## Changing one setting

`fleet set` (or the API) asks a PC to change one `node.field`, made against the config version
`fleet status` shows under `CONFIG`:

- The PC applies it once: live for a bound field, otherwise with a restart, and back to the old
  value if the line does not become ready. Its history names the sender, as `fleet:<certificate>`.
- If the config has moved on since that version, because someone changed it on the PC, the request
  is refused as a conflict. Nothing on the PC is overwritten.
- One request per line waits at a time. An offline PC gets it when it returns, unless it expired
  first (a day, or `expiresInSeconds`).
- It starts and stops nothing.
- A PC with an earlier `mvf` is not sent any: the server refuses the request and says so.
- `--secret` (`"secret": true`): the value is never returned or written to a log. A field that was
  ever secret on a PC stays secret. The server keeps the value in `fleet.json` until the PC has
  answered, then forgets it, so protect that directory like the certificates.

## HTTPS API

For applications, the server can offer what `mvf fleet` does as JSON over HTTPS:

```bash
mvf fleet serve fleet --api 0.0.0.0:7445           # off unless asked for
curl --cacert ca.pem --cert clients/alice.pem --key clients/alice.key \
     https://fleet.plant:7445/v1/devices
```

`GET /v1/openapi.json` describes it ([the document](../rust/crates/mvf-cli/src/fleet-openapi.json)).
The server only mediates: there are no accounts, passwords, tokens or web pages. A caller has a
certificate from `fleet user`, with the same two levels as the command line: an `observer` reads, an
`operator` also commands. Revocation applies to the next request. A PC's certificate can neither
read nor command.

A command answers `202`: it is asked of the PC, and `GET` on the line shows when it is done.
`POST` needs `Content-Type: application/json`, so that a web page cannot send one with a browser's
certificate. Setting values are not part of what the server returns: the PC has them
(`mvf agent config get`).

## Certificates

Certificates last 397 days and are renewed 30 days before they end:

- **A PC's** certificate for the fleet server: its agent makes a new key, the server signs it over
  the connection the present certificate opened, and the new pair replaces the old one only after it
  has connected. A renewal that fails is tried again an hour later; until then the PC goes on with
  the one it has. The agent needs to be able to write its `serverPki/clients` folder.
- **The server's own** certificate, for the same names, when `fleet/pki` holds `ca.key`. It is used
  without a restart.
- **An agent's remote endpoint** certificate (`agent.json` `pki`): the same, only where the CA key is.
  Where it is kept off the PC, as recommended, run `mvf agent pki renew` on the CA machine and copy
  `server.pem` and `server.key` over; the agent picks them up without a restart.
- **People's and applications'** certificates are not renewed by themselves: `fleet user` again.

Renewal does not loosen revocation: only a certificate that is admitted at that moment is renewed,
the new one has the same name and role, and `fleet revoke` of a name or of a certificate revokes
what was renewed from it too. A PC that has not been heard from until its certificate ended has to
be enrolled again.

`fleet status` shows the days left of the server's certificate and of each PC's, and warns from 30
days on. A server or a PC with an earlier `mvf` renews nothing.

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
