#!/usr/bin/env bash
# Row 5: outside APIs are mocked. The app's call to OpenAI gets the mock's answer, the
# dashboard counts it, and the api_down drill makes the same call fail.
REPO="$1"; NAME=$(basename "$REPO"); S="E:/alabs-cache/tmp/claude/s/573922906573/scratchpad"; L="$S/row5-$NAME.log"
cleanup() {
  powershell.exe -NoProfile -Command "Get-Process prodview -ErrorAction SilentlyContinue | Stop-Process -Force" >/dev/null 2>&1
  docker ps -aq --filter "label=prodview" | xargs -r docker rm -f >/dev/null 2>&1
  docker network ls -q --filter name=pv- | xargs -r docker network rm >/dev/null 2>&1
}
fail() { cleanup; echo "ROW 5: FAIL $1"; exit 0; }
cd "$REPO" || fail "no repo"
( /e/alabs-cache/cargo-target/release/prodview.exe up . --no-open > "$L" 2>&1 & )
up=0
for i in $(seq 1 180); do
  sleep 5
  grep -qE "bring-up failed|refusing" "$L" && break
  curl -s http://127.0.0.1:7700/api/state 2>/dev/null | grep -q '"login":' && { up=1; break; }
done
[ "$up" = 1 ] || fail "bring-up"
APP=$(docker ps -q --filter label=prodview --filter name=svc | head -1)
CALL='fetch("https://api.openai.com/v1/chat/completions",{method:"POST",headers:{"content-type":"application/json","authorization":"Bearer sk-test"},body:JSON.stringify({model:"x",messages:[{role:"user",content:"hi"}]}),signal:AbortSignal.timeout(8000)}).then(async r=>{console.log(r.status,(await r.text()).slice(0,200))},e=>console.log("ERR",String(e.cause||e)))'
OUT=$(docker exec "$APP" node -e "$CALL")
echo "first call: $OUT"
echo "$OUT" | grep -q '^200 .*choices' || fail "mocked call did not return 200 with choices: $OUT"
sleep 3
docker exec "$APP" node -e "$CALL" >/dev/null; sleep 3
CALLS=$(curl -s http://127.0.0.1:7700/api/state | python -c "import sys,json; m=json.load(sys.stdin).get('mock') or {}; print(sum(v.get('calls',0) for v in m.values() if isinstance(v,dict)))")
echo "dashboard calls: $CALLS"
[ "${CALLS:-0}" -ge 1 ] || fail "dashboard mock card counted 0 calls"
curl -s -X POST http://127.0.0.1:7700/api/chaos -H 'content-type: application/json' -H 'origin: http://127.0.0.1:7700' \
  -d '{"action":"api_down","api":"api.openai.com","seconds":60}'; echo
sleep 3
OUT2=$(docker exec "$APP" node -e "$CALL")
echo "during api_down: $OUT2"
echo "$OUT2" | grep -qE '^(5[0-9][0-9]|ERR)' || fail "api_down did not break the call: $OUT2"
cleanup; echo "ROW 5: PASS"
