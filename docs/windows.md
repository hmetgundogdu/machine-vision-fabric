# Windows line PCs: what goes wrong

Found while putting a camera line on a managed Windows PC with an operator screen. Each item is the
symptom, the cause and what to do.

## Security software

| Symptom | Cause | Do |
|---|---|---|
| `Access is denied` starting `mvf.exe` | A Defender attack surface reduction rule blocks unsigned, new files | Ask IT to allow the file or sign it with a certificate the company trusts |
| `the file contains a virus or potentially unwanted software` | Defender's machine-learning detection (`...!ml`) on a new unsigned build | Check the file's SHA-256, report it to IT; allow only that file, only with their agreement |

Every new build is a new file and can be stopped again. Never switch protection off or exclude
folders to get past it. Signing options: [#63](https://github.com/hmetgundogdu/machine-vision-fabric/issues/63).

## Service or the user's session

- A service has no desktop: a window a node opens is **never seen**. With an operator screen use
  `mvf agent install --user` ([the agent](agent.md)).
- The user agent starts at **logon**, not at boot. Unattended PCs need automatic logon.
- An elevated prompt is often **another account** than the one logged on. Compare `whoami` with
  `(Get-CimInstance Win32_ComputerSystem).UserName` and install with `--account` for the latter.
- Lines belong to whoever installed them (service: `%ProgramData%\mvf`; user: `~\.mvf`). Adding a
  line for one does not add it for the other.
- `%ProgramData%\mvf` is writable by administrators and the service account only. A file a user's
  line must write there (a model cache) needs `icacls ... /grant` for that account.
- A machine environment variable reaches a service after the PC (or the service manager) restarts.

## GPU and models

- `the line did not start (exit code: 0xc0000005)` with an empty log: a crash, often in the graphics
  driver. The Windows Application event log (id 1000) names the module. Update the driver.
- Compiling models for a GPU the first time can take minutes. Give the node a longer
  `lifecycle.readinessTimeoutMs` (at most 600000).
- Keep the compile cache **outside the bundle**, at a fixed path: a failed or replaced version is
  removed with everything in it, and every start would compile again.
- `MVF_DISABLE_GPU` concerns MVF's own compute nodes only, not a node that uses OpenVINO, CUDA and
  the like.

## Site values

- Never run with the values of an example site file: camera login, thresholds and PLC addresses
  come from what runs on that line today.
- A camera that is refused shows as `failed login` in `mvf agent logs`.
- Keep PLC and other outputs **off** until they are tested physically; say that the line then
  signals nothing, so the old system is not left switched off by mistake.

## Network and commands

- Open inbound ports (camera upload, [remote access](agent.md)) with a firewall rule limited to the
  address that needs them.
- A fleet server needs no inbound port on the line PCs ([fleet](fleet.md)).
- `$env:USERPROFILE` works in PowerShell, `%USERPROFILE%` in `cmd`.
- In PowerShell `*.mvf` also matches a project's `.mvf` folder: name the bundle.
- Stop the agent before replacing `mvf.exe`; a running one holds the file.
