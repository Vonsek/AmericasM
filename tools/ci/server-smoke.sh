#!/usr/bin/env bash
# Starts a built americasm-server in a throwaway folder and checks that it boots, listens and
# keeps running. Private visibility and local ports only, so it never shows up on the public
# server list. Usage: tools/ci/server-smoke.sh <path to americasm-server[.exe]> [seconds]
set -euo pipefail

BIN="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
SECS="${2:-15}"
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

cp -r "$ROOT/resources" "$WORK/resources"
cat > "$WORK/server.toml" <<'TOML'
[server]
name = "AmericasM CI smoke"
bind = "127.0.0.1:39120"
asset_http_bind = "127.0.0.1:39122"

[visibility]
visibility = "private"

[admin]
web_panel_bind = "127.0.0.1:39140"
admin_api_bind = "127.0.0.1:39141"
rcon_bind = "127.0.0.1:39142"
TOML

cd "$WORK"
"$BIN" > server.log 2>&1 &
PID=$!
ok=""
for _ in $(seq 1 "$SECS"); do
  sleep 1
  if ! kill -0 "$PID" 2>/dev/null; then
    break
  fi
  if grep -q "listening over LMP2" server.log; then
    ok="listening"
  fi
done
alive=""
kill -0 "$PID" 2>/dev/null && alive="yes"
kill "$PID" 2>/dev/null || true
wait "$PID" 2>/dev/null || true

if [ "$ok" != "listening" ] || [ "$alive" != "yes" ]; then
  echo "server smoke FAILED (listening=${ok:-no}, alive after ${SECS}s=${alive:-no})" >&2
  sed 's/\x1b\[[0-9;]*m//g' server.log | tail -n 40 >&2
  exit 1
fi
if grep -qi "masterlist heartbeat" server.log; then
  echo "server smoke FAILED: a private server sent a masterlist heartbeat" >&2
  exit 1
fi
echo "server smoke ok: listened and ran ${SECS}s ($(uname -s) $(uname -m))"
