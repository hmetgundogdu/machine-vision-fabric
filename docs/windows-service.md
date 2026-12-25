# A line on a Windows PC, as a service

From a project to a line that starts with the PC. Example: an inspection line whose camera uploads
images to the PC and whose result goes to a PLC. Replace names, ports and addresses with yours.

## Before you start

- Administrator rights on the line PC.
- The Windows files are not signed. A managed PC may refuse `mvf.exe` with "Access is denied"
  (a Defender attack surface reduction rule): ask your IT administrator to allow it
  ([#63](https://github.com/hmetgundogdu/machine-vision-fabric/issues/63)).
- Put `mvf.exe` and `mvf-display-host.exe` in a folder that stays, such as `C:\Program Files\mvf`:
  the service runs the `mvf.exe` that installed it.

## 1. On your PC: one signed file

```powershell
mvf check
mvf keygen keys            # once; keys/signer.pk8 stays private and out of the repository
mvf bundle --sign keys/signer.pk8
```

## 2. The values of this device

Addresses, passwords and thresholds stay out of the bundle, in `site.yaml` on the line PC:

```yaml
nodes:
  camera: { config: { ftpPort: 2121, password: "<set one>" } }
  plc:    { config: { host: 192.0.2.10, enabled: false } }
```

Start with everything that moves hardware switched off.

## 3. The service (elevated PowerShell)

Stop whatever used the camera port or the PLC before: there must be one writer.

```powershell
& "C:\Program Files\mvf\mvf.exe" agent install --trust-signer signer.pub
```

With `--trust-signer` the PC also takes signed updates over the network
([bundles from the network](agent.md#bundles-from-the-network)).

It runs as `NT AUTHORITY\LocalService`, starts with Windows and keeps its data in
`%ProgramData%\mvf`. A line that listens needs its own firewall rule, for example:

```powershell
New-NetFirewallRule -DisplayName "Line FTP" -Direction Inbound -Protocol TCP -LocalPort 2121 -RemoteAddress 192.0.2.20 -Action Allow
```

## 4. The line

```powershell
& "C:\Program Files\mvf\mvf.exe" agent add my-line-1.0.0-win-x64.mvf --site site.yaml --trust-signer signer.pub
```

```powershell
& "C:\Program Files\mvf\mvf.exe" agent status
```

```powershell
& "C:\Program Files\mvf\mvf.exe" agent logs my-line
```

## 5. Before production

1. Reboot; without signing in, the line must be `running`.
2. Compare results with what ran before, outputs still off.
3. Files a node writes are in the line's volumes under `%ProgramData%\mvf`, not in the project.
4. Switch outputs on one at a time, with a physical test:
   `mvf agent config set my-line plc.enabled true` (needs a binding for that field).

Back: `mvf agent stop my-line` and start the old program; between versions
`mvf agent rollback my-line`. See [the agent](agent.md) and [bundle and deploy](deploy.md).
