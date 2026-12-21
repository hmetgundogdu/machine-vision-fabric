#!/usr/bin/env bash
# #39: the container-only scenario on a Linux host with crun/runc, buildah and root. Builds the lab
# image with an ordinary OCI builder, publishes its modules, runs the graph and checks the results.
#   rust/scripts/containers-lab.sh [build|run|all]       (MVF=path/to/mvf)
set -euo pipefail
REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
LAB=$REPO/rust/examples/containers
MVF=${MVF:-mvf}
WORK=${WORK:-/var/lib/mvf-lab}
export MVF_STORE=$WORK/store MVF_STORAGE_DIR=$WORK/storage
build() {
  mkdir -p "$WORK"
  for v in 1.0.0 1.1.0; do
    buildah build --isolation chroot --layers -q --build-arg VERSION=$v -t mvf/lab:$v -f "$LAB/lab/Containerfile" "$REPO" >/dev/null
    rm -rf "$WORK/lab-$v"
    buildah push -q "mvf/lab:$v" "oci:$WORK/lab-$v:$v"
    "$MVF" image import "$WORK/lab-$v" --name "mvf/lab:$v" >/dev/null
    rm -rf "$WORK/lab-$v"
  done
  [ "$("$MVF" image ls | awk '/^mvf\/lab/ {print $2}' | sort -u | wc -l)" = 2 ] || { echo "the two versions are the same image"; exit 1; }
  for m in "$LAB"/modules/*/; do "$MVF" module publish "$m" --replace | head -1; done
}
run() {
  rm -rf "$MVF_STORAGE_DIR"
  "$MVF" validate "$LAB/pipeline.yaml"
  "$MVF" run "$LAB/pipeline.yaml" > "$WORK/run.out" 2> "$WORK/run.err" || { tail -30 "$WORK/run.err"; exit 1; }
  grep -E "ended|restart|data plane|cycle ms|recover" "$WORK/run.err" || true
  python3 - "$MVF_STORAGE_DIR" <<'PY'
import glob, json, sys
rows = [json.loads(l) for f in glob.glob(sys.argv[1] + "/**/results.jsonl", recursive=True) for l in open(f)]
found = [r for r in rows if r["node"] == "found"]; dark = [r for r in rows if r["node"] == "dark"]
assert [r["sequence"] for r in found] == [s for s in range(1, 61) if s % 5], found[:3]
assert [r["sequence"] for r in dark] == list(range(5, 61, 5))
assert all(r["a"]["x"] == (r["sequence"] * 7) % 288 and r["frameBytes"] == 76800 for r in found)
assert all(r["b"]["n"] == r["sequence"] for r in found + dark), "the count must match every cycle"
print("LAB PASS: 48 joined records, 12 rejects, exactly once each, crash at 12 recovered")
PY
  [ -z "$("$MVF" container ls --json | tr -d '[]')" ] || { echo "containers left behind"; exit 1; }
}
case ${1:-all} in build) build ;; run) run ;; all) build; run ;; esac
