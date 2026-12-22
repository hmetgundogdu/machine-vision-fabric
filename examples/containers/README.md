# Container-only scenario

Six module contracts, one 18 MB image. The graph has a source, fork, classifier, switch, analyzer with a
control output, a stateful node, joins, two recording sinks (SQLite and JSON lines on persistent
volumes) and a counted loop. The analyzer kills itself at frame 12 and is restarted.

```bash
rust/scripts/containers-lab.sh          # build, publish, run, check the recorded results
rust/scripts/containers-deploy.sh       # live update, refused update, rollback, offline bundle, killed engine
```

Both need Linux, root, `buildah`, `skopeo`, `podman` and `crun` or `runc`. `buildah`, `skopeo` and
`podman` are only development tools here; MVF itself uses `crun`/`runc`.

The image also works without MVF: `podman run --rm mvf/lab:1.0.0` runs its self-test.
