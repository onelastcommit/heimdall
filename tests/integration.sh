#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
bin="$root/target/release/heimdall"
HEIMDALL_STATE=$(mktemp -d)
export HEIMDALL_STATE HEIMDALL_NETWORK=heimdall-ci
HEIMDALL_UID=$(id -u)
HEIMDALL_GID=$(id -g)
export HEIMDALL_UID HEIMDALL_GID
config="$root/tests/fixture/heimdall.toml"
compose=(docker compose -f "$root/deploy/caddy/compose.yml")
url=http://127.0.0.1:8099/
failures="$HEIMDALL_STATE/failures"
load=

cleanup() {
  [ -n "$load" ] && kill "$load" 2>/dev/null || true
  [ -n "${watcher:-}" ] && kill "$watcher" 2>/dev/null || true
  docker ps -aq --filter label=heimdall.app=fixture | xargs -r docker rm -f >/dev/null
  "${compose[@]}" logs --no-color --tail 50 >"$HEIMDALL_STATE/caddy.log" 2>&1 || true
  "${compose[@]}" down >/dev/null 2>&1 || true
  docker network rm heimdall-ci >/dev/null 2>&1 || true
}
trap cleanup EXIT

build() {
  docker build -q -t "heimdall-fixture:$1" --build-arg RELEASE="$1" ${2:+--build-arg HEALTH="$2"} "$root/tests/fixture" >/dev/null
}
serving() { curl -sf --max-time 5 -H 'Host: fixture.test' "$url"; }
expect() {
  local got
  got=$(serving || true)
  if [ "$got" != "$1" ]; then
    echo "expected $1, got '$got'"
    exit 1
  fi
  echo "serving $1"
}

docker network create heimdall-ci >/dev/null
mkdir -p "$HEIMDALL_STATE/caddy" "$HEIMDALL_STATE/caddy-state"
"${compose[@]}" up -d --quiet-pull
for _ in $(seq 30); do
  [ -S "$HEIMDALL_STATE/caddy/admin.sock" ] && break
  sleep 1
done
[ -S "$HEIMDALL_STATE/caddy/admin.sock" ] || { "${compose[@]}" logs; echo "Caddy never opened its admin socket"; exit 1; }

build v1
build v2
build v3 missing-health

"$bin" deploy "$config" --env ci --release v1
expect v1

: >"$failures"
(
  while true; do
    serving >/dev/null || echo "$(date +%T.%N) failed" >>"$failures"
    sleep 0.05
  done
) &
load=$!

"$bin" deploy "$config" --env ci --release v2
expect v2

if "$bin" deploy "$config" --env ci --release v3; then
  echo "a release that never became healthy was deployed"
  exit 1
fi
expect v2

"$bin" rollback "$config" --env ci
expect v1

"$bin" deploy "$config" --env ci --release v1
expect v1

kill "$load"
load=
"$bin" status "$config" --env ci

watchlog="$HEIMDALL_STATE/watch.log"
"$bin" watch --interval 1 >"$watchlog" 2>&1 &
watcher=$!
docker stop fixture-ci-web-v1 >/dev/null
for _ in $(seq 20); do
  serving >/dev/null && break
  sleep 1
done
kill "$watcher"
cat "$watchlog"
grep -q "restarting fixture-ci-web-v1" "$watchlog" || { echo "the watcher never restarted the stopped container"; exit 1; }
expect v1
echo "the watcher brought a stopped container back"

unknown=$(curl -s -o /dev/null -w '%{http_code}' -H 'Host: nobody.test' "$url")
if [ "$unknown" != 404 ]; then
  echo "an unknown host got $unknown, not 404"
  exit 1
fi
echo "unknown hosts get 404"

if [ -s "$failures" ]; then
  echo "requests failed during the switch:"
  cat "$failures"
  exit 1
fi
echo "no request failed across two deploys, a refused deploy and a rollback"
