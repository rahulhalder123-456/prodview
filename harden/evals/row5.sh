#!/usr/bin/env bash
# Row 5: Outside APIs mocked. Start prodview, call the mocked OpenAI API from the app
# container, verify /api/state mock stats, then run the api_down chaos drill and confirm
# the same call now fails. Print exactly one final ROW line and clean up.
REPO="$1"; NAME=$(basename "$REPO"); S="E:/alabs-cache/tmp/claude/s/573922906573/scratchpad"; L="$S/run-$NAME.log"
cleanup() {
  powershell.exe -NoProfile -Command "Get-Process prodview -ErrorAction SilentlyContinue | Stop-Process -Force" >/dev/null 2>&1
  docker ps -aq --filter "label=prodview" | xargs -r docker rm -f >/dev/null 2>&1
  docker network ls -q --filter name=pv- | xargs -r docker network rm >/dev/null 2>&1
}
cd "$REPO" || { cleanup; echo "ROW 5: FAIL cannot cd repo"; exit 1; }
( /e/alabs-cache/cargo-target/release/prodview.exe up . --no-open > "$L" 2>&1 & )
up=0
for i in $(seq 1 180); do
  sleep 5
  grep -qE "bring-up failed|refusing" "$L" 2>/dev/null && break
  curl -s http://127.0.0.1:7700/api/state 2>/dev/null | grep -q '"login":' && { up=1; break; }
done
if [ "$up" != 1 ]; then cleanup; echo "ROW 5: FAIL bring-up"; exit 1; fi
APP=$(docker ps -q --filter "label=prodview" --filter "name=svc" | head -1)
if [ -z "$APP" ]; then cleanup; echo "ROW 5: FAIL no app container"; exit 1; fi
OUT=$(docker exec "$APP" wget -q -O- --header 'content-type: application/json' --post-data '{"model":"x","messages":[]}' https://api.openai.com/v1/chat/completions 2>/dev/null); RC=$?
if [ "$RC" != 0 ] || ! echo "$OUT" | grep -q choices; then cleanup; echo "ROW 5: FAIL mocked api call did not return choices"; exit 1; fi
CALLS=$(curl -s http://127.0.0.1:7700/api/state | python -c "import sys,json; s=json.load(sys.stdin); print((s.get('mock') or {}).get('stats',{}).get('calls',0))" 2>/dev/null)
if [ "${CALLS:-0}" -lt 1 ]; then cleanup; echo "ROW 5: FAIL mock stats calls < 1"; exit 1; fi
curl -s -X POST http://127.0.0.1:7700/api/chaos -H 'content-type: application/json' -H 'origin: http://127.0.0.1:7700' -d '{"action":"api_down","api":"api.openai.com","seconds":30,"percent":100}' >/dev/null
sleep 2
OUT2=$(docker exec "$APP" wget -q -O- --header 'content-type: application/json' --post-data '{"model":"x","messages":[]}' https://api.openai.com/v1/chat/completions 2>/dev/null); RC2=$?
if [ "$RC2" != 0 ] || ! echo "$OUT2" | grep -q choices; then cleanup; echo "ROW 5: PASS"; exit 0; fi
cleanup; echo "ROW 5: FAIL api_down did not break the call"; exit 1

