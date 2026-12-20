#!/usr/bin/env bash
# Row 6: traffic + chaos. Row 7: cost + RCA. One bring-up, both rows judged from /api/state.
REPO="$1"; NAME=$(basename "$REPO"); S="E:/alabs-cache/tmp/claude/s/573922906573/scratchpad"; L="$S/row67-$NAME.log"
O='origin: http://127.0.0.1:7700'
cleanup() {
  powershell.exe -NoProfile -Command "Get-Process prodview -ErrorAction SilentlyContinue | Stop-Process -Force" >/dev/null 2>&1
  docker ps -aq --filter "label=prodview" | xargs -r docker rm -f >/dev/null 2>&1
  docker network ls -q --filter name=pv- | xargs -r docker network rm >/dev/null 2>&1
}
st() { curl -s http://127.0.0.1:7700/api/state > "$S/state.json"; }
q() { python -c "import json,sys; s=json.load(open(r'$S/state.json',encoding='utf-8')); $1"; }
load() { curl -s -X POST http://127.0.0.1:7700/api/loadgen -H 'content-type: application/json' -H "$O" -d "$1" >/dev/null; }
cd "$REPO" || exit 1
( /e/alabs-cache/cargo-target/release/prodview.exe up . --no-open > "$L" 2>&1 & )
up=0
for i in $(seq 1 180); do sleep 5; grep -qE "bring-up failed|refusing" "$L" && break; curl -s http://127.0.0.1:7700/api/state 2>/dev/null | grep -q '"login":' && { up=1; break; }; done
[ "$up" = 1 ] || { cleanup; echo "ROW 6: FAIL bring-up"; echo "ROW 7: FAIL bring-up"; exit 0; }
RPS='print(round(sum(v.get("rps",0) for v in (s.get("stats") or {}).values()),2))'
ERR='print(sum(v.get("errors",0) for v in (s.get("stats") or {}).values()))'
load '{"running":true,"mode":"scenarios","users":3,"shape":"steady"}'; sleep 25; st; R1=$(q "$RPS")
load '{"running":true,"mode":"scenarios","users":40,"shape":"steady"}'; sleep 25; st; R2=$(q "$RPS"); E0=$(q "$ERR")
echo "rps: 3 users=$R1  40 users (spike)=$R2"
curl -s -X POST http://127.0.0.1:7700/api/chaos -H 'content-type: application/json' -H "$O" -d '{"action":"db_down","seconds":25}'; echo
sleep 20; st; E1=$(q "$ERR")
echo "--- state during db_down: cost + rca"; q 'print(json.dumps(s.get("cost"))[:400]); print(json.dumps(s.get("rca"))[:700])' | tee "$S/row7.txt"
sleep 40; st; E2=$(q "$ERR"); sleep 20; st; E3=$(q "$ERR")
echo "errors: before=$E0 during=$E1 after-recovery=$E2 20s-later=$E3"
load '{"running":false}'
R6="PASS"
python -c "import sys; sys.exit(0 if $R2 > $R1*1.5 else 1)" || R6="FAIL spike did not raise rps ($R1 -> $R2)"
[ "$E1" -gt "$E0" ] || R6="FAIL db_down produced no errors"
[ $((E3-E2)) -le $(( (E2-E1)/10 + 2 )) ] || R6="FAIL errors kept growing after recovery ($E2 -> $E3)"
cleanup
echo "ROW 6: $R6"
