#!/usr/bin/env bash
# The whole AmericasM 1024-player test suite, one command. Every step logs; a failing step is
# recorded and the suite moves on, so one breakage never costs the rest of the data.
#
#   ./suite.sh                     # full suite, about 8 hours on a 48-core box
#   ./suite.sh --quick             # about 1 hour: shorter stages, no soak, no unit tests
#   ./suite.sh --wait-for-player   # the first run waits until a real game client has joined
#   ./suite.sh --only "main crowd" # run only these steps (names below)
#   ./suite.sh --soak-hours 4      # longer soak (default 2 h full, none in --quick)
#
# Steps: tests bench stress main infinity crowd spread badnet lan tick30 joinstorm joinstorm60
#        drive fight cheaters overcap beyond tier2 tier4 tier8 tier16 tier32 bw100 bw1000 soak
# Output: ~/americasm-loadtest/suite-<time>/ with one folder per step, SUITE.md, and a .tar.gz.
set -uo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../../.." && pwd)"
BIN="${AMERICASM_BIN:-${CARGO_TARGET_DIR:-$REPO/target}/release}"
export AMERICASM_BIN="$BIN"

QUICK=0; WAIT=""; ONLY=""; SOAK_H=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --quick) QUICK=1; shift ;;
    --wait-for-player) WAIT="--wait-for-player"; shift ;;
    --only) ONLY="$2"; shift 2 ;;
    --soak-hours) SOAK_H="$2"; shift 2 ;;
    -h|--help) sed -n '2,16p' "$0"; exit 0 ;;
    *) echo "unknown option $1"; exit 1 ;;
  esac
done

ROOT="${LOADTEST_ROOT:-$HOME/americasm-loadtest}/suite-$(date -u +%Y%m%d-%H%M%S)"
mkdir -p "$ROOT"
SUM="$ROOT/SUITE.md"
log() { echo "$(date -u +%H:%M:%S) $*" | tee -a "$ROOT/suite.log"; }
want() { [[ -z "$ONLY" ]] || [[ " $ONLY " == *" $1 "* ]]; }
step() {
  # step <name> <command...>: runs, times and records the result whatever happens.
  local name=$1; shift
  want "$name" || return 0
  log ">>> $name: $*"
  local t0; t0=$(date +%s)
  "$@" > "$ROOT/$name.console.log" 2>&1
  local rc=$?
  log "<<< $name exit=$rc after $(( $(date +%s) - t0 ))s"
  echo "| $name | $rc | $(( ($(date +%s) - t0) / 60 )) min | \`$*\` |" >> "$SUM.steps"
}

if (( QUICK )); then
  D=60; MAIN_STAGES="64 256 512 1024"; SCEN_D=60; SOAK=0
  TIER_STAGES="64 256 1024"; TIER_D=45; BEYOND_STAGES="1536 2048"
else
  D=180; MAIN_STAGES="64 128 256 512 768 1024"; SCEN_D=120; SOAK=7200
  TIER_STAGES="32 64 128 256 384 512 768 1024"; TIER_D=90; BEYOND_STAGES="1280 1536 2048 3072 4096"
fi
[[ -n "$SOAK_H" ]] && SOAK=$(awk -v h="$SOAK_H" 'BEGIN{printf "%d", h*3600}')

log "suite in $ROOT (quick=$QUICK) bin=$BIN"
[[ -x "$BIN/americasm-server" && -x "$BIN/americasm-cli" ]] || { log "binaries missing: run setup.sh"; exit 1; }

if ! (( QUICK )); then
  step tests bash -c "set -o pipefail; cd '$REPO' && RUSTC_WRAPPER= cargo test --locked --release -p americasm-proto -p americasm-server -p americasm-cli 2>&1 | tail -400"
fi
step bench bash -c "for n in 64 128 256 512 1024; do '$BIN/americasm-bench' --clients \$n --json; done"
# The original rubber-band check: 60 clients on one circle from one IP (default 520 ms ramp keeps
# them inside the per-IP handshake limit), must report PASS.
step stress bash -c "
  d=\$(mktemp -d); cd \$d; cp '$HERE/server.loadtest.toml' server.toml
  sed -i -e 's|@PORT@|30140|' -e 's|@ASSET_PORT@|30142|' -e 's|@ONESYNC@|vehicles|' -e 's|@RESOURCES@|$REPO/resources|' server.toml
  '$BIN/americasm-server' --config server.toml --non-interactive --web-panel-bind off --admin-api-bind 127.0.0.1:30143 > server.log 2>&1 &
  sp=\$!; sleep 5
  '$BIN/americasm-cli' stress --addr 127.0.0.1:30140 --clients 60 --duration 30; rc=\$?
  kill -INT \$sp; sleep 2; kill -9 \$sp 2>/dev/null; grep -E 'WARN|ERROR' server.log | tail -50; exit \$rc"

step main      "$HERE/run.sh" --out "$ROOT/main"      --stages "$MAIN_STAGES" --duration $D $WAIT
step infinity  "$HERE/run.sh" --out "$ROOT/infinity"  --stages "256 1024" --duration $SCEN_D --onesync infinity --no-chaos
step crowd     "$HERE/run.sh" --out "$ROOT/crowd"     --stages "1024" --duration $SCEN_D --no-chaos --swarm-args "--hotspot-share 1"
step spread    "$HERE/run.sh" --out "$ROOT/spread"    --stages "1024" --duration $SCEN_D --no-chaos --swarm-args "--hotspot-share 0"
step badnet    "$HERE/run.sh" --out "$ROOT/badnet"    --stages "1024" --duration $SCEN_D --no-chaos --net bad
step lan       "$HERE/run.sh" --out "$ROOT/lan"       --stages "1024" --duration $SCEN_D --no-chaos --net lan
step tick30    "$HERE/run.sh" --out "$ROOT/tick30"    --stages "1024" --duration $SCEN_D --no-chaos --tick-rate 30
step joinstorm "$HERE/run.sh" --out "$ROOT/joinstorm" --stages "1024" --duration $SCEN_D --no-chaos --join-rate 200
# Login storm spread over 60 s (the other joinstorm is everyone in about 5 s).
step joinstorm60 "$HERE/run.sh" --out "$ROOT/joinstorm60" --stages "1024" --duration $SCEN_D --no-chaos --join-rate 18
# Role-heavy worlds: 80 % drivers (300+ cars at 1024), 60 % fighters (shots, damage, deaths), 20 cheaters.
step drive     "$HERE/run.sh" --out "$ROOT/drive"     --stages "1024" --duration $SCEN_D --no-chaos --swarm-args "--roles 5,5,80,5,5"
step fight     "$HERE/run.sh" --out "$ROOT/fight"     --stages "1024" --duration $SCEN_D --no-chaos --swarm-args "--roles 10,15,10,5,60 --hotspot-share 0.8"
step cheaters  "$HERE/run.sh" --out "$ROOT/cheaters"  --stages "1024" --duration $SCEN_D --no-chaos --swarm-args "--cheaters 20"
step overcap   "$HERE/run.sh" --out "$ROOT/overcap"   --stages "1100" --duration $SCEN_D --no-chaos
# Past 1024: a test-only server build with the cap raised to 4096 (beyond-build.sh), cap set per run.
if want beyond; then
  BEYOND_BIN="${LOADTEST_ROOT:-$HOME/americasm-loadtest}/beyond-bin"
  ONLY_SAVED="$ONLY"; ONLY=""; step beyond-build "$HERE/beyond-build.sh" 4096; ONLY="$ONLY_SAVED"
  if [[ -x "$BEYOND_BIN/americasm-server" ]]; then
    step beyond  "$HERE/run.sh" --out "$ROOT/beyond"  --stages "$BEYOND_STAGES" --duration $SCEN_D --no-chaos \
      --max-players 4096 --server-bin "$BEYOND_BIN"
  else
    log "beyond skipped: test build failed (see beyond-build.console.log)"
  fi
fi
# Small-server sizing: the same ramp with the server held to N cores, a matching RAM cap and a
# 1 Gbit/s link (plain cloud VPS sizes). The stage where it breaks is that tier's limit.
for t in "2 4096" "4 8192" "8 16384" "16 32768" "32 65536"; do
  set -- $t
  step "tier$1" "$HERE/run.sh" --out "$ROOT/tier$1" --stages "$TIER_STAGES" --duration $TIER_D --gap 10 \
    --no-chaos --no-perf --server-cores "$1" --mem-max "$2" --bw-mbit 1000
done
# Bandwidth tiers at 16 cores: a 100 Mbit/s and a 1 Gbit/s uplink.
step bw100     "$HERE/run.sh" --out "$ROOT/bw100"     --stages "$TIER_STAGES" --duration $TIER_D --gap 10 --no-chaos --no-perf --server-cores 16 --bw-mbit 100
step bw1000    "$HERE/run.sh" --out "$ROOT/bw1000"    --stages "$TIER_STAGES" --duration $TIER_D --gap 10 --no-chaos --no-perf --server-cores 16 --bw-mbit 1000
if (( SOAK )); then
  step soak    "$HERE/run.sh" --out "$ROOT/soak"      --stages "1024" --duration $SOAK --no-chaos --no-perf --swarm-args "--churn 5"
fi

log "reports"
{
  echo "# AmericasM 1024-player suite $(basename "$ROOT")"
  echo
  echo "| step | exit | time | command |"; echo "|---|---|---|---|"
  cat "$SUM.steps" 2>/dev/null
  echo
  for d in "$ROOT"/*/; do
    [[ -f "$d/run.log" ]] || continue
    python3 "$HERE/report.py" "$d" > /dev/null 2>&1
    echo "## $(basename "$d")"; echo
    sed -n '/^## Stages/,/^## Crashes/p' "$d/report.md" | sed '1d;$d'
    echo "Crashes: $(cat "$d/crashes.txt" 2>/dev/null | tr '\n' ' ' || true)"
    echo
  done
} > "$SUM"
rm -f "$SUM.steps"
"$HERE/collect.sh" "$ROOT" | tee -a "$ROOT/suite.log"
log "SUITE DONE: $ROOT  archive: $ROOT.tar.gz"
