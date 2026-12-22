# Bundle and deploy

A bundle is one file per OS and architecture: the project, the pinned Python and every node's
installed packages. The edge PC needs no Python, container runtime or network.

## On your PC

```bash
mvf keygen keys                          # once; keep keys/signer.pk8 private
mvf bundle --sign keys/signer.pk8        # -> knob-line-1.0.0-win-x64.mvf (+ .sig)
mvf bundle inspect knob-line-1.0.0-win-x64.mvf
mvf bundle verify knob-line-1.0.0-win-x64.mvf --trust-signer keys/signer.pub
```

A bundle is made for the OS and architecture it is made on. Build executables first: MVF packs
what your build produced, it does not build. Record what the host needs in `mvf.yaml`:

```yaml
requires:
  gpu driver: Intel Graphics 32.0.101 or newer
```

## On the edge PC

```bash
mvf deploy apply knob-line-1.0.0-win-x64.mvf --site site.yaml --trust-signer signer.pub
mvf deploy status
mvf deploy logs knob-line
mvf deploy stop knob-line                # and: start, rollback
```

- Every file is checked against its SHA-256 before anything changes. Versions are unpacked side by
  side, so an interrupted install leaves the running one alone.
- The new version is validated (nodes, ports, config) while the old one still runs. Only then is
  the line stopped and started again.
- A version whose nodes do not become ready is rolled back to the previous one, with its config.
- The current and previous versions are kept; older ones are removed.

Lines live in `~/.mvf/lines` (`MVF_DEPLOY_DIR`). Nothing restarts them after a reboot yet; that is
the agent ([issue #46](https://github.com/hmetgundogdu/machine-vision-fabric/issues/46)).

## Site config

Camera and PLC addresses and thresholds differ per device. They stay out of the bundle, in a file
given once with `--site`; updates keep it until you give another:

```yaml
nodes:
  inspect: { config: { threshold: 0.7 } }
```

It is validated like the config in `mvf.yaml`. A field that no longer fits fails before the running
version stops.

## Host requirements

| Platform | Oldest system |
|---|---|
| Windows x64 | Windows 10 1809 / Server 2019 |
| Linux x64 | glibc 2.39 (Ubuntu 24.04) |
| macOS arm64 | macOS 13 |

GPU drivers belong to the host. `requires` records them; nothing checks them for you, and a node
that needs a GPU should fail to become ready rather than fall back silently.
