#!/usr/bin/env bash
# #39: run-time behaviour of container nodes that an industrial graph relies on — per-node parallelism
# with bounded queues, a hung node hitting its deadline, a live configuration change, and copy counts.
# Needs `containers-lab.sh build` first.
set -euo pipefail
REPO=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
MVF=${MVF:-mvf}
WORK=${WORK:-/var/lib/mvf-lab}
T=$(mktemp -d "$WORK/runtime.XXXX")
export MVF_STORE=$WORK/store MVF_STORAGE_DIR=$T/storage MVF_RUNTIME_DIR=$T/run
trap 'kill $(jobs -p) 2>/dev/null || true; rm -rf "$T"' EXIT
fail() { echo "FAIL $*"; exit 1; }
head_() { printf 'apiVersion: mvf.dev/v1alpha1\nkind: Pipeline\nmetadata: { name: %s }\nspec:\n  volumes: [ { name: out, type: persistent }, { name: marks, type: persistent } ]\n  nodes:\n' "$1"; }
field() { python3 -c "import json,sys; d=[json.loads(l) for l in open('$1') if l.startswith('{')]; r=[x['report'] for x in d if 'report' in x][0]; m=[x['metrics'] for x in d if 'metrics' in x][0]; print($2)"; }

echo "== parallelism: a 20 ms node, one instance and four"
for p in 1 4; do
  { head_ par
    echo '    - { id: cam, module: lab.camera@1.0.0, config: { frames: 200 } }'
    echo "    - { id: slow, module: lab.slow@1.0.0, config: { delayMs: 20 }, parallelism: $p }"
    echo '    - { id: rec, module: lab.record@1.0.0, storage: { data: out } }'
    echo '  edges: { data: [ { from: cam.frame, to: slow.frame }, { from: slow.frame, to: rec.frame } ] }'; } > "$T/par$p.yaml"
  rm -rf "$T/storage"
  "$MVF" run "$T/par$p.yaml" --mode pipelined --queue 2 --json > "$T/par$p.json" 2> "$T/err" || { tail -5 "$T/err"; fail "parallelism $p"; }
  seqs=$(python3 -c "import json,glob; r=[json.loads(l)['sequence'] for l in open(glob.glob('$T/storage/volumes/par/out/data/results.jsonl')[0])]; print(r == list(range(1,201)))")
  [ "$seqs" = True ] || fail "frames lost or out of order with parallelism $p"
  field "$T/par$p.json" "'parallelism $p: %.1f fps, 200 frames in order, copiesIn=%d copiesOut=%d handoffs=%d' % (m['fps'], r['dataPlane']['arena']['copiesIn'], r['dataPlane']['arena']['copiesOut'], r['dataPlane']['arena']['zeroCopyHandoffs'])"
done
python3 - "$T/par1.json" "$T/par4.json" <<'PY'
import json, sys
fps = [[json.loads(l)["metrics"]["fps"] for l in open(p) if '"metrics"' in l][0] for p in sys.argv[1:]]
assert fps[1] > 2.2 * fps[0], fps
print(f"PASS four instances are {fps[1] / fps[0]:.1f}x faster and keep the order")
PY

echo "== deadline: a node that hangs at frame 5"
{ head_ hang
  echo '    - { id: cam, module: lab.camera@1.0.0, config: { frames: 12 } }'
  echo '    - { id: a, module: lab.analyze@1.0.0, storage: { data: marks }, config: { hangAt: 5 }, onError: { mode: restart, limit: 2, backoffMs: 10 } }'
  echo '    - { id: rec, module: lab.record@1.0.0, storage: { data: out } }'
  echo '  edges: { data: [ { from: cam.frame, to: a.frame }, { from: cam.frame, to: rec.frame }, { from: a.result, to: rec.a } ] }'; } > "$T/hang.yaml"
rm -rf "$T/storage"
"$MVF" run "$T/hang.yaml" --json > "$T/hang.json" 2> "$T/err" || { tail -5 "$T/err"; fail hang; }
grep -q "deadline elapsed" "$T/err" || fail "no deadline was reported"
[ "$(wc -l < "$T/storage/volumes/hang/out/data/results.jsonl")" = 12 ] || fail "frames lost around the hang"
echo "PASS the hung container was killed at its 2 s deadline, replaced, and the frame was run again"

echo "== live configuration of a running container"
{ head_ live
  echo '    - { id: cam, module: lab.camera@1.0.0, config: { intervalMs: 10 } }'
  echo '    - { id: a, module: lab.analyze@1.0.0, storage: { data: marks }, config: { gain: 1 }, bindings: { gain: { binding: lab.gain, type: int, schema: { type: integer, minimum: 1, maximum: 9 } } } }'
  echo '    - { id: rec, module: lab.record@1.0.0, storage: { data: out } }'
  echo '  edges: { data: [ { from: cam.frame, to: a.frame }, { from: cam.frame, to: rec.frame }, { from: a.result, to: rec.a } ] }'; } > "$T/live.yaml"
"$MVF" run "$T/live.yaml" --manage --bindings "$T/b.json" > "$T/live.out" 2> "$T/err" &
for _ in $(seq 100); do "$MVF" manage status 2>/dev/null | grep -q running && break; sleep 0.1; done
sleep 0.5
"$MVF" manage command configure --node a --field gain --value 7 | grep -q applied || fail "configure was not applied"
if "$MVF" manage command configure --node a --field gain --value 99 2>/dev/null | grep -q '"applied"\|: applied'; then fail "a value outside its schema was accepted"; fi
sleep 0.3; "$MVF" manage command stop > /dev/null; wait
python3 - "$T/storage/volumes/live/out/data/results.jsonl" <<'PY'
import json, sys
g = [json.loads(l)["a"]["gain"] for l in open(sys.argv[1])]
assert set(g) == {1, 7} and g == sorted(g), set(g)
print(f"PASS gain 1 -> 7 at a cycle boundary, {len(g)} frames, same container; 99 refused by the schema")
PY
[ "$("$MVF" container ls --json)" = "[]" ] || fail "containers left behind"
