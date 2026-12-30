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

A line whose first install failed stays listed as `failed`, with the reason. `logs` shows what it
wrote, `remove` drops it, and a later `add` under the same name replaces it.

## Limits and who may read

- A bundle from the network is at most 8 GiB, a file in it 4 GiB, and it unpacks to at most 16 GiB.
  An upload nobody comes back for is removed after two days.
- One address holds at most 64 connections to the remote endpoint or the fleet server.
- `logs` needs the previewer role: a node may log what it sees. A PC's certificate cannot read the
  fleet's `status`.
- `mvf keygen` and `mvf agent pki init` restrict who reads `signer.pk8` and `ca.key`. The other keys
  are read by the service: protect their folders yourself.
- Changing a setting over the network needs the operator role and no signature. Do not let a node
  treat a setting as a program or a script to run.

## Following an update

`add` and `rollback` say on stderr how far they are, for this PC and with `--host`: the upload with
its percent, speed and time left, then each step of the PC with how long it took. On a terminal the
running step is one line that changes; elsewhere a new line is written every tenth.

An install, rollback or activation keeps a report of its steps. `status` names one that is running or
failed. `status --json` carries the whole report under `progress`, which stays until the next one:

| Field | What it says |
|---|---|
| `step`, `stepMs` | The running step and how long it has run |
| `steps` | Finished steps, each with its `ms` |
| `before` | How long each step took the last time it succeeded |
| `done`, `all` | Files, while the bundle is checked or unpacked |
| `read`, `bytes` | Bytes of the bundle, while it is downloaded, checked or unpacked |
| `elapsedMs`, `error`, `failedStep` | The total, and why and where it failed |

The steps are `download` (from a fleet server only), `check`, `unpack`, `finalize`, `preflight`,
`stop`, `start` and, when the new version does not start, `restore`. Times are measured on the PC. A
time left can only be told from `read` and `bytes`; the other steps have nothing to count.

## The service

Step by step on a Windows PC: [a line as a service](windows-service.md).

Problems met on real Windows line PCs: [what goes wrong](windows.md).

| | Windows | Linux |
|---|---|---|
| Runs as | service `mvf-agent`, `NT AUTHORITY\LocalService` | systemd unit, user `mvf` |
| Lines and state | `%ProgramData%\mvf` | `/var/lib/mvf` |
| Who may command it | the service account and Administrators | user `mvf` and root |

`mvf agent install --trust-signer keys/signer.pub` makes the PC accept only bundles signed by that
key, whoever adds them.

## Bundles from the network

A bundle is code that runs as the agent. One that arrives over the network (`--host`, or a fleet
[rollout](fleet.md)) is installed only if a signer **this PC** trusts has signed it. A `--trust-signer`
given by the sender does not count. `mvf agent add` run on the PC itself is not affected.

**Breaking change:** earlier versions installed unsigned bundles from the network on a PC that
trusts no signer. Set this up before updating the agent:

```bash
mvf keygen keys                                  # once, where bundles are made
mvf bundle --sign keys/signer.pk8                # writes the .mvf and its .sig
mvf agent install --trust-signer signer.pub      # on the PC
```

The PC keeps the keys in `trusted-signers` in its lines directory, one `ed25519:<hex>` per line.
Installing again without `--trust-signer` keeps them; delete the file to trust nobody.

To accept unsigned bundles from the network on one PC all the same, set
`"allowUnsignedFromNetwork": true` in its `agent.json`. Anyone holding an operator certificate, or
controlling the fleet server, can then run any code on that PC. It has no effect on a PC that
trusts a signer.

## In a user's session (Windows)

A service has no desktop, so a window a node opens is not seen. On a PC with an operator screen,
install the agent for the user who is logged in instead:

```powershell
mvf agent install --user              # starts at logon, in the background, no window
mvf agent install --user --elevated   # the same with administrator rights (elevated prompt)
mvf agent install --user --account PLANT\operator   # for another account, from an admin prompt
mvf agent add my-line.mvf --site site.yaml
mvf agent uninstall --user
```

The agent sits in the notification area: right-click for status, the lines folder, stopping every
line (asked first) and ending the agent; ending it stops no line.

The lines are that user's (`~/.mvf/lines`), and they start when the user logs on, not at boot:
set the PC to log on by itself if it has to come back unattended. One agent per PC: remove the
service first. `--elevated` gives every node administrator rights too.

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

## Remote access

Nothing listens on the network until `agent.json` (in the lines directory) says so:

```json
{
  "site": "plant-a",
  "device": "pc-3",
  "listen": "0.0.0.0:7443",
  "pki": "C:/ProgramData/mvf/pki",
  "metrics": "127.0.0.1:9477"
}
```

```bash
mvf agent pki init pki --name pc-3                        # where you keep the CA
mvf agent pki issue pki alice --role operator             # or observer
mvf agent --host pc-3 --pki pki --as alice status
```

Copy `ca.pem`, `server.pem`, `server.key` and `access.json` to the PC; keep `ca.key` off it. The
connection is TLS 1.3 with client certificates, one address for every line. Every `mvf agent`
command works with `--host`; an observer only reads, and `watch` gives it state and timing but
nothing a node produced. `mvf agent pki revoke` takes effect on the next request, and ends a running
`watch` within seconds. Commands and refusals are written to `audit.jsonl`. `mvf agent --host pc-3 watch <line>`
streams a line's [live records](../protocol/egress-v2.md) for the nodes its `egress` section names.

### Certificate expiry

The agent's certificate and each client certificate are valid for 397 days (the CA for ten years).
`mvf agent status` shows the days left of the certificates the PC uses, `mvf fleet status` those of
the server and of every PC that has connected, and each warns from 30 days on. A command also warns
when its own certificate is about to run out. An expired certificate is refused.

```bash
mvf agent pki renew pki --name pc-3            # new server.pem and server.key, where the CA is
mvf agent pki issue pki alice --role operator  # a new client certificate
```

Copy the new `server.pem` and `server.key` to the PC; the agent picks them up without a restart.
Where `ca.key` is beside them it renews its own certificate 30 days before the end, and a PC's
certificate for a fleet server renews by itself ([certificates](fleet.md#certificates)). The old client
certificate stays valid until it expires; `mvf agent pki revoke pki <its fingerprint>` ends it at
once (revoking by name ends the new one too).

## Updating the agent

A PC that opted in takes a new `mvf` over the agent's own channel, so a new agent feature does not
need a visit. It is off unless `agent.json` says so, and the agent must be restarted once:

```json
{ "selfUpdate": true }
```

```bash
mvf agent update-sign mvf.exe --key keys/signer.pk8   # where releases are made: writes mvf.exe.sig
mvf agent --host pc-3 update mvf.exe                  # or on the PC, without --host
mvf agent --host pc-3 version                         # what runs; "trying", "rejected"
mvf agent --host pc-3 update --revert                 # back to the installed mvf
```

- **Only a signer the PC trusts** (`--trust-signer`, the keys it takes bundles from) may have signed
  it, also where `allowUnsignedFromNetwork` is set. The signature covers the file, the version and
  the platform, so an old or foreign release cannot be passed off. Only a later version is taken.
- **The installed program is never replaced.** With `selfUpdate`, `mvf agent run` (the service, the
  logon start) only watches over the agent: it starts the update as a child of its own. A new agent
  has to answer within 60 seconds and go on for 30; it is started at most twice, counted before each
  start, and then dropped for the agent that ran before. One that proved itself and later keeps
  ending is dropped too. A power cut at any point leaves a PC that starts the same way.
- **Lines are not stopped.** They are processes of their own; a line that is started afterwards uses
  the new `mvf`. An update is refused while a line is being installed or changed.
- The signature is MVF's own, not an Authenticode signature. Endpoint protection that does not let
  an unknown program run stops the update before anything changes, or the new agent is dropped.
- The `mvf` command of the PC and the watching part stay at the installed version until `mvf.exe`
  is replaced by hand; from then on an update that is not later than it is not used.
- One PC at a time: update one, look at `version`, then the next. The fleet server does not
  distribute agents.
- Tested with the agent run in a user session on Windows. **Not tested** under the Windows service
  manager or systemd. macOS is not covered.

## Config

```bash
mvf agent config get knob-line                    # values, what applies live, who changed what
mvf agent config set knob-line inspect.threshold 0.7
mvf agent config revert knob-line
```

A field with a binding in the running version applies live; any other restarts the line, and the old
config comes back if it does not become ready. `--secret` makes a value write-only in `get` and in
the history (it is still stored in the site file on the PC).

## Updates

`mvf agent add` sends the bundle in parts and resumes an interrupted send. With `--at +3600` it is
installed now and activated later, or with `mvf agent activate <line>`.

Only what changed travels. The PC says which files (by SHA-256) the versions it keeps of that line
have; `add` sends the same manifest, so the signature still holds, with only the other files, and the
PC copies the rest from those versions, checking each against the manifest. If one is no longer as it
was, the whole bundle is sent. So is it to a PC with an earlier `mvf`, and for a new line.

For a program that shows its own progress bar, `MVF_PROGRESS=1` adds lines `upload SENT ALL` on
stderr, in bytes of what is sent, which for an update is less than the bundle.

## Collecting results

```json
"collect": {
  "spoolMib": 1024,
  "s3": { "endpoint": "https://storage.plant:9000", "bucket": "mvf",
          "accessKey": "...", "secretKey": "..." },
  "lines": { "knob-line": { "nodes": ["camera", "inspect"], "sampleEvery": 100 } }
}
```

A cycle whose JSON output has `ok: false` (`rejectWhenFalse` names another field) is kept, and every
`sampleEvery`th accepted one. Each record carries site, device, line, bundle version, config
version, cycle and time. It waits on disk, is sent at low priority with `curl` (7.75 or newer), and
is removed once stored; sending it again overwrites the same objects. When the spool is full the
oldest records are dropped and counted in `mvf_collect_dropped_total`. The line never waits.

`metrics` serves Prometheus text at `/metrics`; `mvf agent metrics` prints the same.
