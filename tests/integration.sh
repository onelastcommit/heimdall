#!/usr/bin/env bash
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
bin="$root/target/release/heimdall"
HEIMDALL_STATE=$(mktemp -d)
export HEIMDALL_STATE HEIMDALL_NETWORK=heimdall-ci
HEIMDALL_UID=$(id -u)
HEIMDALL_GID=$(id -g)
export HEIMDALL_UID HEIMDALL_GID
config="$root/tests/fixture/heimdall.yml"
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

caddy_config() { curl -sf --unix-socket "$HEIMDALL_STATE/caddy/admin.sock" http://localhost/config/; }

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
routed=$(caddy_config)

: >"$failures"
(
  while true; do
    serving >/dev/null || echo "$(date +%T.%N) failed" >>"$failures"
    sleep 0.05
  done
) &
load=$!

"$bin" deploy "$config" --env ci --release v2 --version fixture-v2.0.0
expect v2

if "$bin" deploy "$config" --env ci --release v3; then
  echo "a release that never became healthy was deployed"
  exit 1
fi
expect v2

# Point the v1 tag at v2's image: a rollback must still bring back v1's bytes.
v1_id=$(docker inspect --format '{{index .Config.Labels "heimdall.image"}}' fixture-ci-web-v1)
docker tag heimdall-fixture:v2 heimdall-fixture:v1
"$bin" rollback "$config" --env ci --to "$v1_id"
expect v1
echo "a rollback by digest restored the pinned image although its tag moved"

"$bin" deploy "$config" --env ci --release v1
expect v1

kill "$load"
load=
# Caddy can drop a new connection while it reloads, so a switch must not touch its config.
[ -n "$routed" ] && [ "$(caddy_config)" = "$routed" ] || { echo "a switch changed Caddy's config"; exit 1; }
echo "no switch reloaded Caddy"
report=$("$bin" status "$config" --env ci)
echo "$report"
grep -q "live v1 sha256:" <<<"$report" || { echo "status shows no digest"; exit 1; }
grep -q "kept v2 fixture-v2.0.0" <<<"$report" || { echo "status lost the version"; exit 1; }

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
