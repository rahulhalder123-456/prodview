#!/usr/bin/env bash
# Row 1: no data leaks. The app container must not reach the internet, and a .env that
# points DATABASE_URL at an outside host must make prodview refuse to bring the stack up.
REPO="$1"; NAME=$(basename "$REPO"); S="E:/alabs-cache/tmp/claude/s/573922906573/scratchpad"
L="$S/row1-$NAME.log"; L2="$S/row1-$NAME-refus.log"; ROW=1; RESULT=""
cleanup() {
  powershell.exe -NoProfile -Command "Get-Process prodview -ErrorAction SilentlyContinue | Stop-Process -Force" >/dev/null 2>&1
  docker ps -aq --filter "label=prodview" | xargs -r docker rm -f >/dev/null 2>&1
  docker network ls -q --filter name=pv- | xargs -r docker network rm >/dev/null 2>&1
}
pass() { RESULT="PASS"; cleanup; echo "ROW $ROW: $RESULT"; exit 0; }
fail() { RESULT="FAIL $1"; cleanup; echo "ROW $ROW: $RESULT"; exit 0; }

cd "$REPO" || fail "repo not found: $REPO"
( /e/alabs-cache/cargo-target/release/prodview.exe up . --no-open > "$L" 2>&1 & )
up=0
for i in $(seq 1 180); do
  sleep 5
  grep -qE "bring-up failed|refus" "$L" && break
  curl -s http://127.0.0.1:7700/api/state 2>/dev/null | grep -q '"login":' && { up=1; break; }
done
[ "$up" = 1 ] || fail "bring-up never reached the login state"

SVCS=$(docker ps --filter label=prodview --filter name=svc -q)
[ -n "$SVCS" ] || fail "no app container found"
for c in $SVCS; do
  F='const u=process.argv[1];fetch(u,{signal:AbortSignal.timeout(6000)}).then(r=>{console.log(r.status);process.exit(0)},e=>{console.log(String(e.cause||e));process.exit(1)})'
  # control: the same command must reach the local mock, else the check proves nothing
  docker exec "$c" node -e "$F" https://api.openai.com/v1/models >/dev/null 2>&1 || fail "control call to the mock failed in $c (check is not valid)"
  docker exec "$c" node -e "$F" https://example.com >/dev/null 2>&1 && fail "the app container reached https://example.com"
  docker exec "$c" node -e "require('dns').promises.lookup('example.com').then(()=>process.exit(0),()=>process.exit(1))" >/dev/null 2>&1 && fail "DNS lookup of example.com worked in $c"
done

cp .env .env.row1.bak 2>/dev/null
printf 'DATABASE_URL=postgres://u:p@db.example.com:5432/x\n' >> .env
cleanup
( /e/alabs-cache/cargo-target/release/prodview.exe up . --no-open > "$L2" 2>&1 & )
# requirement: the app must never receive the outside address (local copy instead)
got=""
for i in $(seq 1 120); do
  sleep 5
  c=$(docker ps -q --filter label=prodview --filter name=svc | head -1)
  [ -n "$c" ] && got=$(docker exec "$c" printenv DATABASE_URL 2>/dev/null) && [ -n "$got" ] && break
  grep -qiE "refus|bring-up failed" "$L2" && { got="refused"; break; }
done
if [ -f .env.row1.bak ]; then mv -f .env.row1.bak .env; else rm -f .env; fi
case "$got" in
  refused|*127.0.0.1*|*localhost*) ;;
  *) fail "app received a non-local DATABASE_URL" ;;
esac
echo "$got" | grep -q "example.com" && fail "outside host reached the app"
pass
