#!/usr/bin/env bash
# The whole AmericasM 1024-player test suite, one command. Every step logs; a failing step is
# recorded and the suite moves on, so one breakage never costs the rest of the data.
#
#   ./suite.sh                     # full suite, about 2 hours on a 48-core box
#   ./suite.sh --quick             # about 25 minutes: shorter stages, no soak, no unit tests
#   ./suite.sh --wait-for-player   # the first run waits until a real game client has joined
#   ./suite.sh --only "main crowd" # run only these steps (names below)
#
# Steps: tests bench stress main infinity crowd spread badnet lan tick30 joinstorm overcap soak
# Output: ~/americasm-loadtest/suite-<time>/ with one folder per step, SUITE.md, and a .tar.gz.
set -uo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../../.." && pwd)"
BIN="${AMERICASM_BIN:-${CARGO_TARGET_DIR:-$REPO/target}/release}"
export AMERICASM_BIN="$BIN"

QUICK=0; WAIT=""; ONLY=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --quick) QUICK=1; shift ;;
    --wait-for-player) WAIT="--wait-for-player"; shift ;;
    --only) ONLY="$2"; shift 2 ;;
    -h|--help) sed -n '2,13p' "$0"; exit 0 ;;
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
else
  D=180; MAIN_STAGES="64 128 256 512 768 1024"; SCEN_D=120; SOAK=1800
fi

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
step overcap   "$HERE/run.sh" --out "$ROOT/overcap"   --stages "1100" --duration $SCEN_D --no-chaos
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
