#!/usr/bin/env bash
# #39: deployment lifecycle on real containers — live update with state, a broken update that is
# refused, rollback, offline installation from a bundle with no network, an engine killed with
# SIGKILL, and the same image under ordinary OCI tooling. Needs `containers-lab.sh build` first.
set -euo pipefail
REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
LAB=$REPO/rust/examples/containers
MVF=${MVF:-mvf}
WORK=${WORK:-/var/lib/mvf-lab}
T=$(mktemp -d /var/lib/mvf-lab/deploy.XXXX)
export MVF_STORE=$WORK/store MVF_STORAGE_DIR=$T/storage MVF_DEPLOYMENTS=$T/deployments MVF_RUNTIME_DIR=$T/run
trap '"$MVF" deploy stop lab >/dev/null 2>&1 || true; "$MVF" deploy stop edge >/dev/null 2>&1 || true; rm -rf "$T"' EXIT
pass() { echo "PASS $*"; }
fail() { echo "FAIL $*"; "$MVF" deploy logs lab --tail 15 || true; exit 1; }
counts() { cat "$T"/storage/volumes/lab/*/data/results.jsonl | python3 -c '
import json,sys
rows=[json.loads(l) for l in sys.stdin]; ns=sorted(r["b"]["n"] for r in rows)
print(len(ns), ns[-1], len(set(ns)), ",".join(sorted({r["b"]["version"] for r in rows})))'; }

# Module versions: 1.1.0 is a new image; 1.2.0 never becomes ready.
for m in analyze count; do
  mkdir -p "$T/m/$m"
  sed 's/1\.0\.0/1.1.0/g' "$LAB/modules/$m/module.yaml" > "$T/m/$m/module.yaml"
  "$MVF" module publish "$T/m/$m" --replace >/dev/null
done
sed 's/version: 1.0.0/version: 1.2.0/; s/args: \[analyze\]/args: [no-such-role]/' "$LAB/modules/analyze/module.yaml" > "$T/m/bad.yaml"
"$MVF" module publish "$T/m/bad.yaml" --replace >/dev/null
sed 's/mode: count, count: 60/mode: forever/; s/crashAt: 12/gain: 1/' "$LAB/pipeline.yaml" > "$T/v1.yaml"
sed 's/lab.analyze@1.0.0/lab.analyze@1.1.0/; s/lab.count@1.0.0/lab.count@1.1.0/' "$T/v1.yaml" > "$T/v2.yaml"
sed 's/lab.analyze@1.0.0/lab.analyze@1.2.0/; s/lab.count@1.0.0/lab.count@1.1.0/' "$T/v1.yaml" > "$T/bad.yaml"

echo "== apply, update, refuse, roll back"
"$MVF" deploy apply lab "$T/v1.yaml"
sleep 1; "$MVF" container ls
"$MVF" deploy apply lab "$T/v2.yaml"; sleep 1
if "$MVF" deploy apply lab "$T/bad.yaml" 2> "$T/bad.err"; then fail "a node that never becomes ready was accepted"; fi
grep -q "revision 2 keeps running" "$T/bad.err" && pass "broken update refused, revision 2 keeps running" || { cat "$T/bad.err"; fail refuse; }
"$MVF" deploy status lab | head -1 | grep -q "revision 2 — running" || fail "status after refusal"
"$MVF" deploy rollback lab
# Immediately: the update may still be on probation, which must not get in the way of going back.
"$MVF" deploy apply lab "$T/v2.yaml" >/dev/null
"$MVF" deploy rollback lab | head -1 | grep -q "revision 1 is running" || fail "immediate rollback"
"$MVF" deploy apply lab "$T/v2.yaml" >/dev/null; "$MVF" deploy rollback lab --to 1 >/dev/null
"$MVF" deploy restart lab --node analyze
"$MVF" deploy stop lab
read -r rows top unique versions < <(counts)
[ "$rows" = "$top" ] && [ "$rows" = "$unique" ] || fail "count is not contiguous: rows=$rows top=$top unique=$unique"
[ "$versions" = "1.0.0,1.1.0" ] || fail "versions: $versions"
pass "update, rollback and restart lost no cycle: $rows cycles, each counted once by a stateful container"
[ "$("$MVF" container ls --json)" = "[]" ] || fail "containers left"

echo "== offline bundle into an empty store, no network"
"$MVF" bundle create "$T/v2.yaml" -o "$T/lab.mvfpkg"
( export MVF_STORE=$T/edge/store; unshare -n -- "$MVF" deploy apply edge "$T/lab.mvfpkg" --no-start
  [ "$("$MVF" module ls)" = "" ] || fail "the edge store was not empty"
  "$MVF" deploy start edge; sleep 1; "$MVF" deploy stop edge ) && pass "installed offline from $(du -m "$T/lab.mvfpkg" | cut -f1) MiB and ran"
python3 - "$T/lab.mvfpkg" "$T/bad.mvfpkg" <<'PY'
import sys
b = bytearray(open(sys.argv[1], "rb").read()); b[-200000] ^= 0xFF; open(sys.argv[2], "wb").write(b)
PY
if MVF_STORE=$T/edge2/store "$MVF" deploy apply edge2 "$T/bad.mvfpkg" --no-start 2> "$T/bad.err"; then fail "a corrupted bundle was installed"; fi
grep -qi "digest" "$T/bad.err" && pass "a corrupted bundle is refused: $(head -c 120 "$T/bad.err")" || { cat "$T/bad.err"; fail corrupt; }

echo "== engine killed"
"$MVF" deploy start lab
pid=$("$MVF" deploy status lab --json | python3 -c 'import json,sys; print(json.load(sys.stdin)["state"]["pid"])')
kill -9 "$pid"; sleep 1
"$MVF" deploy status lab | head -1
"$MVF" deploy start lab; "$MVF" deploy logs lab --tail 2000 | grep -c "left by an engine that died" | sed 's/$/ orphan(s) removed/'
"$MVF" deploy stop lab
[ "$("$MVF" container ls --json)" = "[]" ] || fail "containers left after a killed engine"
pass "a killed engine is cleaned up and restarted"

echo "== the same digest under ordinary OCI tooling"
want=$("$MVF" image inspect mvf/lab:1.0.0 | python3 -c 'import json,sys; print(json.load(sys.stdin)["record"]["manifest"]["digest"])')
"$MVF" image export mvf/lab:1.0.0 -o "$T/lab.tar" >/dev/null
got=$(skopeo inspect --format '{{.Digest}}' "oci-archive:$T/lab.tar")
[ "$want" = "$got" ] || fail "digest changed: $want / $got"
skopeo copy -q "oci-archive:$T/lab.tar" containers-storage:localhost/mvf/lab:check
podman run --rm --network none --cgroups=disabled localhost/mvf/lab:check && pass "podman runs $got"
podman rmi -f localhost/mvf/lab:check >/dev/null
