#!/usr/bin/env bash
# AmericasM 1024-player load test: one server, simulated players in growing stages, then chaos.
#
# Everything lands in one results folder; collect.sh packs it for sending back.
# Run setup.sh once first. Needs: the built server + cli, python3, taskset. Root only for the
# optional network chaos (tc netem on loopback) and the UDP buffer tuning done by setup.sh.
#
#   ./run.sh                                  # default: 64 128 256 512 768 1024, 180 s each, chaos at the end
#   ./run.sh --stages "64 1024" --duration 120
#   ./run.sh --onesync infinity               # second pass with the other sync mode
#   ./run.sh --wait-for-player                # wait until a real game client has joined first
#   ./run.sh --swarm-args "--hotspot-share 1"  # extra americasm-cli swarm options for every stage
#   ./run.sh --server-cores 4 --mem-max 8192 --bw-mbit 1000   # pretend to be a small VPS (tier test)
#   ./run.sh --max-players 2048 --server-bin DIR   # beyond 1024, with the build from beyond-build.sh
#   (a 30 s CPU profile of the server is taken in the biggest stage when perf is installed; --no-perf skips it)
set -uo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../../.." && pwd)"
BIN="${AMERICASM_BIN:-${CARGO_TARGET_DIR:-$REPO/target}/release}"

STAGES="64 128 256 512 768 1024"
DURATION=180
GAP=20
NET=realistic
ONESYNC=vehicles
PORT=30120
CHAOS=1
CHAOS_PLAYERS=""
WAIT_PLAYER=0
SERVER_CORES=""
PLACES=""
OUT=""
TICK=25
EXTRA=""
JOIN_RATE=""
PERF=1
MAX_PLAYERS=""
MEM_MAX=""
BW_MBIT=""
SERVER_BIN_DIR=""

usage() { sed -n '2,18p' "$0"; exit "${1:-0}"; }
while [[ $# -gt 0 ]]; do
  case "$1" in
    --stages) STAGES="$2"; shift 2 ;;
    --duration) DURATION="$2"; shift 2 ;;
    --gap) GAP="$2"; shift 2 ;;
    --net) NET="$2"; shift 2 ;;
    --onesync) ONESYNC="$2"; shift 2 ;;
    --port) PORT="$2"; shift 2 ;;
    --no-chaos) CHAOS=0; shift ;;
    --chaos-players) CHAOS_PLAYERS="$2"; shift 2 ;;
    --wait-for-player) WAIT_PLAYER=1; shift ;;
    --server-cores) SERVER_CORES="$2"; shift 2 ;;
    --places) PLACES="$2"; shift 2 ;;
    --tick-rate) TICK="$2"; shift 2 ;;
    --swarm-args) EXTRA="$2"; shift 2 ;;
    --no-perf) PERF=0; shift ;;
    --join-rate) JOIN_RATE="$2"; shift 2 ;;
    --out) OUT="$2"; shift 2 ;;
    --max-players) MAX_PLAYERS="$2"; shift 2 ;;
    --mem-max) MEM_MAX="$2"; shift 2 ;;
    --bw-mbit) BW_MBIT="$2"; shift 2 ;;
    --server-bin) SERVER_BIN_DIR="$2"; shift 2 ;;
    -h|--help) usage 0 ;;
    *) echo "unknown option $1"; usage 1 ;;
  esac
done

SERVER_BIN="${SERVER_BIN_DIR:-$BIN}/americasm-server"
CLI_BIN="$BIN/americasm-cli"
for b in "$SERVER_BIN" "$CLI_BIN"; do
  [[ -x "$b" ]] || { echo "missing $b - run setup.sh first (or set AMERICASM_BIN)"; exit 1; }
done

STAMP="$(date -u +%Y%m%d-%H%M%S)"
OUT="${OUT:-$HOME/americasm-loadtest/run-$STAMP-$ONESYNC}"
mkdir -p "$OUT"/{server,stages,monitor,chaos}
LOG="$OUT/run.log"
log() { echo "$(date -u +%H:%M:%S) $*" | tee -a "$LOG"; }

# --- CPU split: the server gets its own cores so the load generator cannot steal its time. ------
NCPU="$(nproc)"
if [[ -z "$SERVER_CORES" ]]; then
  # A real host runs the server on a big box with nothing else; give it a quarter, at least 2.
  SERVER_CORES=$(( NCPU / 4 )); (( SERVER_CORES < 2 )) && SERVER_CORES=2
fi
(( SERVER_CORES >= NCPU )) && SERVER_CORES=$(( NCPU > 1 ? NCPU - 1 : 1 ))
SERVER_CPUS="0-$(( SERVER_CORES - 1 ))"
if (( NCPU > SERVER_CORES )); then SWARM_CPUS="$SERVER_CORES-$(( NCPU - 1 ))"; else SWARM_CPUS="0"; fi
SWARM_THREADS=$(( NCPU - SERVER_CORES )); (( SWARM_THREADS < 1 )) && SWARM_THREADS=1

# --- Environment record (no secrets, no IPs). ----------------------------------------------------
{
  echo "run: $STAMP  onesync=$ONESYNC  net=$NET  stages=[$STAGES]  duration=${DURATION}s  chaos=$CHAOS  tick=$TICK  swarm-args=[$EXTRA]"
  echo "git: $(git -C "$REPO" rev-parse --abbrev-ref HEAD 2>/dev/null) $(git -C "$REPO" rev-parse HEAD 2>/dev/null)"
  echo "dirty files: $(git -C "$REPO" status --porcelain 2>/dev/null | wc -l)"
  echo "cpus: $NCPU ($(grep -m1 'model name' /proc/cpuinfo | cut -d: -f2 | xargs))"
  echo "server cpus: $SERVER_CPUS   swarm cpus: $SWARM_CPUS ($SWARM_THREADS threads)"
  echo "memory: $(free -m | awk '/Mem:/{print $2" MB"}')"
  echo "kernel: $(uname -r)"
  echo "os: $(. /etc/os-release 2>/dev/null; echo "$PRETTY_NAME")"
  echo "udp rmem_max/wmem_max: $(cat /proc/sys/net/core/rmem_max)/$(cat /proc/sys/net/core/wmem_max)"
  echo "nofile limit: $(ulimit -n)"
  echo "server binary: $SERVER_BIN $("$SERVER_BIN" --version 2>/dev/null || echo unknown)"
  echo "caps: server-cores=$SERVER_CORES mem-max-mb=${MEM_MAX:-none} bw-mbit=${BW_MBIT:-none} max-players=${MAX_PLAYERS:-1024}"
} > "$OUT/environment.txt"
cat "$OUT/environment.txt" | tee -a "$LOG"

# --- Server config + token (token stays in the run folder, collect.sh leaves it out). -----------
SRV="$OUT/server"
sed -e "s|@PORT@|$PORT|" -e "s|@ASSET_PORT@|$(( PORT + 2 ))|" -e "s|@ONESYNC@|$ONESYNC|" \
    -e "s|@RESOURCES@|$REPO/resources|" -e "s|tick_rate_hz = 25|tick_rate_hz = $TICK|" \
    "$HERE/server.loadtest.toml" > "$SRV/server.toml"
[[ -n "$MAX_PLAYERS" ]] && sed -i "s|^max_players = .*|max_players = $MAX_PLAYERS|" "$SRV/server.toml"

# --- Small-VPS caps: memory (cgroup via systemd-run) and bandwidth (tbf on loopback). -----------
MEM_WRAP=()
if [[ -n "$MEM_MAX" ]]; then
  if command -v systemd-run >/dev/null && [[ $EUID -eq 0 ]] && systemd-run --scope --quiet -p MemoryMax=64M true 2>/dev/null; then
    MEM_WRAP=(systemd-run --scope --quiet -p "MemoryMax=${MEM_MAX}M" -p MemorySwapMax=0)
    log "memory cap ${MEM_MAX} MB on the server (cgroup; going over it gets the server OOM-killed = recorded as a crash)"
  else
    log "WARNING: memory cap ${MEM_MAX} MB skipped (needs root + systemd-run); peak server RSS is still in monitor/proc.csv"
  fi
fi
if [[ -n "$BW_MBIT" ]]; then
  if [[ $EUID -eq 0 ]] && command -v tc >/dev/null; then
    BURST=$(( BW_MBIT * 1250 )); (( BURST < 70000 )) && BURST=70000
    tc qdisc del dev lo root 2>/dev/null
    if tc qdisc add dev lo root tbf rate "${BW_MBIT}mbit" burst "$BURST" latency 50ms; then
      log "bandwidth cap ${BW_MBIT} Mbit/s on loopback (server in+out together; extra traffic is delayed then dropped)"
    else
      log "WARNING: bandwidth cap failed"; BW_MBIT=""
    fi
  else
    log "WARNING: bandwidth cap skipped (needs root + tc)"; BW_MBIT=""
  fi
fi
head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' > "$SRV/admin_token.txt"; chmod 600 "$SRV/admin_token.txt"
PIDFILE="$OUT/server.pid"
SERVER_STARTS=0

start_server() {
  SERVER_STARTS=$(( SERVER_STARTS + 1 ))
  local n=$SERVER_STARTS
  ( cd "$SRV" || exit 1
    ulimit -c unlimited 2>/dev/null
    ulimit -n 65536 2>/dev/null
    RUST_BACKTRACE=full RUST_LOG="${RUST_LOG:-info}" NO_COLOR=1 \
      exec "${MEM_WRAP[@]}" taskset -c "$SERVER_CPUS" "$SERVER_BIN" --config server.toml --non-interactive \
        --web-panel-bind off --admin-api-token-file admin_token.txt --admin-api-bind 127.0.0.1:$(( PORT + 3 )) \
        > "$SRV/server-$n.log" 2>&1 < /dev/null ) &
  echo $! > "$PIDFILE"
  local pid; pid="$(cat "$PIDFILE")"
  for _ in $(seq 1 120); do
    grep -q "listening over LMP2" "$SRV/server-$n.log" 2>/dev/null && { log "server start #$n pid $pid ready"; return 0; }
    kill -0 "$pid" 2>/dev/null || break
    sleep 0.5
  done
  log "SERVER FAILED TO START (#$n), see server/server-$n.log"; tail -30 "$SRV/server-$n.log" | tee -a "$LOG"
  return 1
}

server_alive() { kill -0 "$(cat "$PIDFILE" 2>/dev/null || echo 0)" 2>/dev/null; }

check_crash() {
  # Called when the server is gone without us stopping it: keep the evidence.
  local n=$SERVER_STARTS pid; pid="$(cat "$PIDFILE")"
  wait "$pid" 2>/dev/null; local code=$?
  log "!!! SERVER CRASHED (start #$n, pid $pid, exit code $code) - see server/server-$n.log"
  tail -80 "$SRV/server-$n.log" > "$OUT/server/crash-$n-tail.log"
  ls "$SRV"/core* >/dev/null 2>&1 && log "core dump: $(ls "$SRV"/core* | tr '\n' ' ')"
  echo "start #$n exit=$code at $(date -u +%FT%TZ) stage=${CUR_STAGE:-none}" >> "$OUT/crashes.txt"
}

stop_server() {
  local pid; pid="$(cat "$PIDFILE" 2>/dev/null || echo 0)"
  [[ "$pid" == 0 ]] && return
  kill -INT "$pid" 2>/dev/null
  for _ in $(seq 1 40); do kill -0 "$pid" 2>/dev/null || return 0; sleep 0.25; done
  log "server did not stop on SIGINT, killing"; kill -9 "$pid" 2>/dev/null
}

cleanup() {
  [[ -n "${MON_PID:-}" ]] && kill "$MON_PID" 2>/dev/null
  [[ -n "${SWARM_PID:-}" ]] && kill "$SWARM_PID" 2>/dev/null
  tc qdisc del dev lo root 2>/dev/null
  stop_server
}
trap cleanup EXIT

start_server || exit 1
python3 "$HERE/monitor.py" --pidfile "$PIDFILE" --out "$OUT/monitor" \
  --api "http://127.0.0.1:$(( PORT + 3 ))" --token-file "$SRV/admin_token.txt" &
MON_PID=$!

if (( WAIT_PLAYER )); then
  log "waiting for a real game client to join (any player not coming from 127.x) ..."
  WAIT_UNTIL=$(( $(date +%s) + ${WAIT_PLAYER_MAX_SECS:-1200} ))
  until grep -h "player joined\|player connected" "$SRV"/server-*.log 2>/dev/null | grep -v "src=127\." | grep -q nickname; do
    if (( $(date +%s) > WAIT_UNTIL )); then log "no real player after ${WAIT_PLAYER_MAX_SECS:-1200} s: continuing with bots only"; break; fi
    sleep 2
  done
  log "real player: $(grep -h "player joined\|player connected" "$SRV"/server-*.log | grep -v "src=127\." | tail -1 | grep -o 'nickname=[^ ]*' || echo none)"
  sleep 20
fi

PLACES_ARG=(); [[ -n "$PLACES" ]] && PLACES_ARG=(--places "$PLACES")

run_stage() {
  local players=$1 label=$2; shift 2
  local dir="$OUT/stages/$label"; mkdir -p "$dir"
  CUR_STAGE="$label"
  local join_rate=$(( players / 30 )); (( join_rate < 10 )) && join_rate=10
  [[ -n "$JOIN_RATE" ]] && join_rate="$JOIN_RATE"
  log "=== stage $label: $players simulated players, $DURATION s measured (join ${join_rate}/s) $*"
  echo "$(date -u +%FT%TZ) start $label players=$players" >> "$OUT/stages/marks.txt"
  taskset -c "$SWARM_CPUS" "$CLI_BIN" swarm --addr "127.0.0.1:$PORT" --players "$players" \
    --duration "$DURATION" --join-rate "$join_rate" --net "$NET" --threads "$SWARM_THREADS" \
    --tick-hz "$TICK" "${PLACES_ARG[@]}" \
    --timeline "$dir/timeline.csv" --summary "$dir/summary.json" $EXTRA "$@" \
    > "$dir/swarm.txt" 2> "$dir/swarm.err.log" &
  SWARM_PID=$!
  local biggest; biggest="$(echo "$STAGES" | tr ' ' '\n' | sort -n | tail -1)"
  if (( PERF )) && [[ "$players" == "$biggest" && "$label" != chaos* ]] && command -v perf >/dev/null; then
    # 30 s CPU profile of the server in the middle of the biggest stage: shows where tick time goes.
    ( sleep $(( players / join_rate + 5 + DURATION / 3 ))
      perf record -F 199 -g -p "$(cat "$PIDFILE")" -o "$dir/perf.data" -- sleep 30 > "$dir/perf.log" 2>&1
      perf report -i "$dir/perf.data" --stdio --no-children --percent-limit 0.5 > "$dir/perf-report.txt" 2>>"$dir/perf.log"
      perf report -i "$dir/perf.data" --stdio --no-children --sort symbol --percent-limit 0.3 -g none > "$dir/perf-top-symbols.txt" 2>>"$dir/perf.log"
    ) &
  fi
  while kill -0 "$SWARM_PID" 2>/dev/null; do
    if ! server_alive; then
      check_crash
      start_server || { log "could not restart the server"; break; }
    fi
    sleep 1
  done
  wait "$SWARM_PID"; local rc=$?; SWARM_PID=""
  echo "$(date -u +%FT%TZ) end $label rc=$rc" >> "$OUT/stages/marks.txt"
  sed -n '/^===/,/^JSON/p' "$dir/swarm.txt" | grep -v '^JSON' | tee -a "$LOG"
  (( rc != 0 )) && log "swarm exited with $rc (see stages/$label/swarm.err.log)"
  server_alive || { check_crash; start_server; }
}

for n in $STAGES; do
  run_stage "$n" "p$(printf %04d "$n")"
  log "pause ${GAP}s (all simulated players just left at once: watch the server catch up)"
  sleep "$GAP"
done

if (( CHAOS )); then
  n="${CHAOS_PLAYERS:-$(echo "$STAGES" | tr ' ' '\n' | sort -n | tail -1)}"
  CH="$OUT/chaos"
  # Script-side chaos on a timer while the swarm runs its own storms (--chaos).
  (
    T0=$(date +%s); at() { while (( $(date +%s) - T0 < $1 )); do sleep 1; done; }
    JR=${JOIN_RATE:-$(( n / 30 > 10 ? n / 30 : 10 ))}; JOIN_SECS=$(( n / JR + 5 ))
    at $(( JOIN_SECS + DURATION * 10 / 100 ))
    if [[ $EUID -eq 0 ]] && command -v tc >/dev/null && [[ -z "$BW_MBIT" ]]; then
      echo "$(date -u +%FT%TZ) netem lo: 120ms +-40ms, 4% loss, 1% duplicate, 30 s" >> "$CH/events.txt"
      tc qdisc add dev lo root netem delay 120ms 40ms loss 4% duplicate 1% 2>>"$CH/events.txt"
      sleep 30; tc qdisc del dev lo root 2>/dev/null
      echo "$(date -u +%FT%TZ) netem off" >> "$CH/events.txt"
    else
      echo "$(date -u +%FT%TZ) netem skipped (needs root + tc, and no --bw-mbit)" >> "$CH/events.txt"
    fi
    at $(( JOIN_SECS + DURATION * 30 / 100 ))
    pid="$(cat "$PIDFILE")"
    echo "$(date -u +%FT%TZ) SIGSTOP server 3 s (host freeze)" >> "$CH/events.txt"
    kill -STOP "$pid"; sleep 3; kill -CONT "$pid"
    at $(( JOIN_SECS + DURATION * 45 / 100 ))
    echo "$(date -u +%FT%TZ) cpu hog: noisy neighbour on every server core, 20 s" >> "$CH/events.txt"
    for _ in $(seq 1 "$SERVER_CORES"); do timeout 20 taskset -c "$SERVER_CPUS" sh -c 'while :; do :; done' & done; wait
    at $(( JOIN_SECS + DURATION * 55 / 100 ))
    for res in americasm-garage americasm-chat; do
      echo "$(date -u +%FT%TZ) hot restart resource $res under load (admin API): $(curl -s -m 10 -X POST \
        -H "Authorization: Bearer $(cat "$SRV/admin_token.txt")" -H 'Content-Type: application/json' \
        -d "{\"resource\":\"$res\"}" "http://127.0.0.1:$(( PORT + 3 ))/v1/resource/restart" 2>&1 | head -c 300)" >> "$CH/events.txt"
      sleep 3
    done
    at $(( JOIN_SECS + DURATION * 65 / 100 ))
    echo "$(date -u +%FT%TZ) kill -9 server (crash) - run.sh restarts it, players must reconnect" >> "$CH/events.txt"
    kill -9 "$(cat "$PIDFILE")"
  ) &
  CHAOS_PID=$!
  run_stage "$n" "chaos-p$(printf %04d "$n")" --chaos
  kill "$CHAOS_PID" 2>/dev/null; tc qdisc del dev lo root 2>/dev/null
  # The deliberate kill -9 is not a real crash; mark it.
  [[ -f "$OUT/crashes.txt" ]] && sed -i '$ s/$/ (chaos: deliberate kill -9 is expected here)/' "$OUT/crashes.txt"
fi

log "stopping"
kill "$MON_PID" 2>/dev/null; wait "$MON_PID" 2>/dev/null; MON_PID=""
stop_server
log "summarising"
python3 "$HERE/report.py" "$OUT" | tee -a "$LOG"
log "done: $OUT  (pack it with: $HERE/collect.sh $OUT)"
