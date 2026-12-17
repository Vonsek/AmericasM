#!/usr/bin/env bash
# Version-skew grid (plan F7): every server version against every client version.
#
# Builds americasm-server and the headless bot client (americasm-cli swarm) from each git ref,
# then for each server/client pair starts the server on loopback, lets a few bots join, walk and
# chat, and records the result. A cell passes when every bot joined and stayed, or when the
# server refused them with a plain reason (an expected refusal, e.g. a [compat] rule).
#
# Usage: tools/ci/skew-grid.sh [ref ...]      (default: v3.3.0 v3.5.0 HEAD)
# Env:   SKEW_PLAYERS (4), SKEW_SECS (15), SKEW_PROFILE (release), SKEW_OUT (skew-grid.md),
#        SKEW_BIN_DIR (reuse bin-<ref> folders built earlier)
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
REFS=("$@")
[ ${#REFS[@]} -eq 0 ] && REFS=(v3.3.0 v3.5.0 HEAD)
PLAYERS="${SKEW_PLAYERS:-4}"
SECS="${SKEW_SECS:-15}"
PROFILE="${SKEW_PROFILE:-release}"
OUT="${SKEW_OUT:-$ROOT/skew-grid.md}"
WORK="$(mktemp -d)"
trap 'git -C "$ROOT" worktree prune >/dev/null 2>&1 || true; rm -rf "$WORK"' EXIT

profile_dir() { [ "$PROFILE" = "dev" ] && echo debug || echo "$PROFILE"; }

build() {
  local ref="$1" dir="$WORK/src-${1//\//_}"
  if [ -n "${SKEW_BIN_DIR:-}" ] && [ -x "$SKEW_BIN_DIR/bin-${ref//\//_}/americasm-server" ]; then
    cp -r "$SKEW_BIN_DIR/bin-${ref//\//_}" "$WORK/"
    return
  fi
  git -C "$ROOT" worktree add --detach "$dir" "$ref" >/dev/null 2>&1
  (cd "$dir" && CARGO_TARGET_DIR="$WORK/target-${ref//\//_}" \
    cargo build --locked --profile "$PROFILE" -p americasm-server -p americasm-cli >&2)
  mkdir -p "$WORK/bin-${ref//\//_}"
  cp "$WORK/target-${ref//\//_}/$(profile_dir)/americasm-server" \
     "$WORK/target-${ref//\//_}/$(profile_dir)/americasm-cli" "$WORK/bin-${ref//\//_}/"
  cp -r "$dir/resources" "$WORK/bin-${ref//\//_}/resources"
}

run_cell() {
  local sref="$1" cref="$2" port="$3" cell="$WORK/cell-$port"
  mkdir -p "$cell"
  cp -r "$WORK/bin-${sref//\//_}/resources" "$cell/resources"
  cat > "$cell/server.toml" <<TOML
[server]
name = "AmericasM skew grid"
bind = "127.0.0.1:$port"
asset_http_bind = "127.0.0.1:$((port + 2))"

[visibility]
visibility = "private"

[admin]
web_panel_bind = "127.0.0.1:$((port + 20))"
admin_api_bind = "127.0.0.1:$((port + 21))"
rcon_bind = "127.0.0.1:$((port + 22))"
TOML
  (cd "$cell" && exec "$WORK/bin-${sref//\//_}/americasm-server" > server.log 2>&1) &
  local pid=$!
  for _ in $(seq 1 30); do
    sleep 1
    grep -q "listening over LMP2" "$cell/server.log" 2>/dev/null && break
  done
  local json
  json="$("$WORK/bin-${cref//\//_}/americasm-cli" swarm --addr "127.0.0.1:$port" --players "$PLAYERS" \
    --duration "$SECS" --net lan --churn 0 --join-rate 4 2>"$cell/bots.err" \
    | sed -n 's/^JSON: //p' | tail -n 1 || true)"
  kill "$pid" 2>/dev/null || true
  wait "$pid" 2>/dev/null || true
  local peak fails disc
  peak="$(sed -n 's/.*"peak_online":\([0-9]*\).*/\1/p' <<<"$json")"
  fails="$(sed -n 's/.*"join_failures":\([0-9]*\).*/\1/p' <<<"$json")"
  disc="$(sed -n 's/.*"unexpected_disconnects":\([0-9]*\).*/\1/p' <<<"$json")"
  if [ "${peak:-0}" = "$PLAYERS" ] && [ "${fails:-1}" = 0 ] && [ "${disc:-1}" = 0 ]; then
    echo "PASS"
  elif grep -qiE "needs AmericasM|refus|kick.*(version|compat)" "$cell/server.log"; then
    echo "REFUSED: $(grep -iE 'needs AmericasM|refus' "$cell/server.log" | head -n 1 | sed 's/\x1b\[[0-9;]*m//g' | cut -c1-120)"
  else
    echo "FAIL (online ${peak:-?}/$PLAYERS, join failures ${fails:-?}, drops ${disc:-?})"
    sed 's/\x1b\[[0-9;]*m//g' "$cell/server.log" | tail -n 15 >&2
    tail -n 5 "$cell/bots.err" >&2 || true
  fi
}

for r in "${REFS[@]}"; do
  echo "building $r" >&2
  build "$r"
done

{
  printf '| server \\ client |'; printf ' %s |' "${REFS[@]}"; echo
  printf '| --- |'; for _ in "${REFS[@]}"; do printf ' --- |'; done; echo
} > "$OUT"
failed=0
port=39300
for s in "${REFS[@]}"; do
  row="| $s |"
  for c in "${REFS[@]}"; do
    res="$(run_cell "$s" "$c" "$port")"
    port=$((port + 40))
    case "$res" in FAIL*) failed=1 ;; esac
    row="$row $res |"
    echo "server $s / client $c: $res" >&2
  done
  echo "$row" >> "$OUT"
done
cat "$OUT"
exit "$failed"
