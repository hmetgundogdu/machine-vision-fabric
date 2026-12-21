#!/usr/bin/env bash
# ADR-0009: the live stream of a real container graph on tcp, ws, tcps and wss; a stuck viewer, a killed
# gateway, and what is reachable from outside. Needs `containers-lab.sh build` first, mvf-egress, mvf-remote.
set -euo pipefail
MVF=${MVF:-mvf}; EGRESS=${EGRESS:-mvf-egress}; REMOTE=${REMOTE:-mvf-remote}
WORK=${WORK:-/var/lib/mvf-lab}
T=$(mktemp -d "$WORK/egress.XXXX")
export MVF_STORE=$WORK/store MVF_STORAGE_DIR=$T/storage MVF_RUNTIME_DIR=$T/run
trap 'kill $(jobs -p) 2>/dev/null || true; wait 2>/dev/null; rm -rf "$T"' EXIT
fail() { echo "FAIL $*"; tail -n 5 "$T"/*.err 2>/dev/null; exit 1; }
wait_for() { for _ in $(seq 100); do grep -q "$2" "$1" 2>/dev/null && return; sleep 0.1; done; fail "no '$2' in $1"; }

cat > "$T/line.yaml" <<'YAML'
apiVersion: mvf.dev/v1alpha1
kind: Pipeline
metadata: { name: stream }
spec:
  volumes: [ { name: out, type: persistent }, { name: marks, type: persistent } ]
  nodes:
    - { id: cam, module: lab.camera@1.0.0, config: { intervalMs: 20 } }
    - { id: a, module: lab.analyze@1.0.0, storage: { data: marks }, config: { gain: 31337 } }
    - { id: rec, module: lab.record@1.0.0, storage: { data: out } }
  edges: { data: [ { from: cam.frame, to: a.frame }, { from: cam.frame, to: rec.frame }, { from: a.result, to: rec.a } ] }
YAML
"$REMOTE" pki init --dir "$T/pki" --host localhost --host 127.0.0.1 >/dev/null
"$REMOTE" pki issue --dir "$T/pki" --name viewer --role previewer >/dev/null
"$REMOTE" pki issue --dir "$T/pki" --name state --role observer >/dev/null
who() { echo "--ca $T/pki/ca.pem --cert $T/pki/clients/$1.pem --key $T/pki/clients/$1.key"; }

"$MVF" run "$T/line.yaml" --manage --egress --egress-node cam --egress-node a > "$T/run.out" 2> "$T/run.err" &
line=$!
for _ in $(seq 100); do "$MVF" manage status 2>/dev/null | grep -q running && break; sleep 0.1; done
serve() {
  "$EGRESS" serve --listen tcp://127.0.0.1:18701 --listen ws://127.0.0.1:18702 --listen tcps://127.0.0.1:18703 \
    --listen wss://127.0.0.1:18704 --pki "$T/pki" 2> "$T/gateway.err" & gateway=$!
  wait_for "$T/gateway.err" "serving wss"
}
serve

echo "== the same records on four transports"
pids=()
for u in tcp:18701 ws:18702 tcps:18703 wss:18704; do
  # shellcheck disable=SC2046
  "$EGRESS" watch "${u%:*}://localhost:${u#*:}" $([[ $u == *s:* && $u != ws:* ]] && who viewer) --records 400 > "$T/${u%:*}.jsonl" & pids+=($!)
done
wait "${pids[@]}" || fail "a viewer"
python3 - "$T" <<'PY'
import json, sys
seen = {}
for u in ("tcp", "ws", "tcps", "wss"):
    rows = [json.loads(l) for l in open(f"{sys.argv[1]}/{u}.jsonl")]
    assert rows[0]["kind"] == "topology" and [n["id"] for n in rows[0]["nodes"]] == ["cam", "a", "rec"], rows[0]
    # The config value shows only where the published node `a` itself puts it into its output.
    assert all("31337" not in json.dumps(r) or r.get("node") == "a" for r in rows), "config leaked"
    seen[u] = {r["seq"]: r for r in rows[1:]}
    s = sorted(seen[u]); assert s == list(range(s[0], s[0] + len(s))), "a gap"
common = set.intersection(*map(set, seen.values()))
assert len(common) > 200 and all(len({json.dumps(seen[u][q]) for u in seen}) == 1 for q in common)
some = [seen["wss"][q] for q in common]
kinds = {(r["node"], r["port"], (r["payload"] or {}).get("media")) for r in some if r["kind"] == "node"}
assert kinds == {("cam", "frame", "image"), ("cam", "truth", "json"), ("a", "result", "json"), ("rec", "", None)}, kinds
print(f"PASS {len(common)} records identical on tcp, ws, tcps, wss; outputs of cam and a, nothing of rec")
PY
# shellcheck disable=SC2046
"$EGRESS" watch wss://localhost:18704 $(who state) --records 200 | grep -q '"media"' && fail "an observer saw an output"
if "$EGRESS" watch wss://localhost:18704 --ca "$T/pki/ca.pem" --records 1 2>/dev/null; then fail "let in without a certificate"; fi
echo "PASS an observer sees state only; without a certificate nobody gets in"

echo "== who listens"
listening=$(ss -ltnpH) # the engine itself must not be among them
grep -q "pid=$line," <<<"$listening" && fail "the engine listens on a network"
grep -q "127.0.0.1:18701.*pid=$gateway," <<<"$listening" || fail "the gateway is not on loopback"
if "$EGRESS" serve --listen ws://0.0.0.0:18709 2> "$T/open.err"; then fail "served the network in the clear"; fi
grep -q -- "--allow-plaintext" "$T/open.err" || fail "no explanation"
code() { python3 - "$@" <<'PY'
import socket, sys
s = socket.create_connection(("127.0.0.1", 18702), 3)
s.sendall(("GET / HTTP/1.1\r\nHost: %s\r\nOrigin: %s\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Version: 13\r\n"
           "Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n" % tuple(sys.argv[1:])).encode())
print(s.recv(100).split()[1].decode())
PY
}
[ "$(code localhost http://localhost:5173)" = 101 ] && [ "$(code localhost https://evil.example)" = 403 ] && [ "$(code evil.example http://localhost)" = 403 ] || fail "origin or host check"
echo "PASS the engine has no listener; no clear text to the network; foreign pages and names refused"

echo "== a stuck viewer, then a killed gateway"
rate() { python3 - "$MVF" <<'PY'
import json, subprocess, sys, time
def look():
    out = subprocess.run([sys.argv[1], "manage", "status", "--json"], capture_output=True, text=True, check=True).stdout
    return json.loads(out)["cycle"], time.monotonic()
(a, t0), _ = look(), time.sleep(4); b, t1 = look()
print(round((b - a) / (t1 - t0), 1))
PY
}
python3 -c "import socket,time; s=socket.create_connection(('127.0.0.1',18701)); time.sleep(60)" & stuck=$!
"$EGRESS" watch tcp://localhost:18701 --summary --records 1500 > "$T/good.json" & good=$!
with=$(rate); wait $good
kill -9 $gateway; wait $gateway 2>/dev/null || true
kill $stuck 2>/dev/null || true
without=$(rate)
serve
"$EGRESS" watch ws://localhost:18702 --records 50 > /dev/null || fail "no stream after the gateway came back"
# `stop` interrupts a camera that waits for its next frame, so the exit code says nothing here.
"$MVF" manage command stop > /dev/null; wait $line || true
grep "  egress: " "$T/run.err" || fail "no egress summary"
python3 - "$T" "$with" "$without" <<'PY'
import glob, json, sys
rows = [json.loads(l)["sequence"] for l in open(glob.glob(sys.argv[1] + "/storage/volumes/stream/out/data/results.jsonl")[0])]
assert rows == list(range(1, len(rows) + 1)), "the line lost a frame"
good, w, wo = json.load(open(sys.argv[1] + "/good.json")), *map(float, sys.argv[2:])
assert good["missing"] == 0 and w >= wo * 0.9, (good, w, wo)
print(f"PASS {len(rows)} frames recorded, none lost; {w} cycles/s with a stuck viewer, {wo} after the gateway was killed; the other viewer missed 0")
PY
[ "$("$MVF" container ls --json)" = "[]" ] || fail "containers left behind"
