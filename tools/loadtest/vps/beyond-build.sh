#!/usr/bin/env bash
# Builds a TEST-ONLY server that accepts more than 1024 players, for the "can we grow past 1024"
# steps. It copies the repo into a scratch folder, raises the player cap constants there and builds
# only the server. Nothing in the real checkout changes; never ship this build.
#
#   ./beyond-build.sh            # -> ~/americasm-loadtest/beyond-bin/americasm-server (cap 4096)
#   ./beyond-build.sh 8192       # another cap
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../../.." && pwd)"
CAP="${1:-4096}"
WORK="${LOADTEST_ROOT:-$HOME/americasm-loadtest}/beyond-src"
OUTBIN="${LOADTEST_ROOT:-$HOME/americasm-loadtest}/beyond-bin"
mkdir -p "$WORK" "$OUTBIN"
# Fresh source copy each time (the build cache in $WORK/target is kept).
find "$WORK" -mindepth 1 -maxdepth 1 ! -name target -exec rm -rf {} +
tar -C "$REPO" --exclude=./target --exclude=./.git -cf - . | tar -C "$WORK" -xf -
cd "$WORK"
sed -i "s|pub const MAX_ALLOWED_PLAYERS: u16 = 1024;|pub const MAX_ALLOWED_PLAYERS: u16 = $CAP;|" crates/americasm-proto/src/types.rs
# Per-player tracking tables are sized "above the cap"; keep them above it.
sed -i "s|pub const MAX_TRACKED_PLAYER_EPOCHS: usize = 2048;|pub const MAX_TRACKED_PLAYER_EPOCHS: usize = $(( CAP * 2 ));|" apps/americasm-server/src/instance_env.rs
sed -i "s|pub const MAX_TRACKED_STATE_PLAYERS: usize = 2048;|pub const MAX_TRACKED_STATE_PLAYERS: usize = $(( CAP * 2 ));|" apps/americasm-server/src/instance_state.rs
grep -q "MAX_ALLOWED_PLAYERS: u16 = $CAP" crates/americasm-proto/src/types.rs || { echo "cap patch did not apply"; exit 1; }
echo "patched (test only):"; grep -rn "MAX_ALLOWED_PLAYERS: u16\|MAX_TRACKED_PLAYER_EPOCHS: usize\|MAX_TRACKED_STATE_PLAYERS: usize" crates apps | sed 's/^/  /'
RUSTC_WRAPPER= CARGO_TARGET_DIR="$WORK/target" cargo build --locked --release -p americasm-server
cp "$WORK/target/release/americasm-server" "$OUTBIN/"
echo "BEYOND BUILD OK: $OUTBIN/americasm-server (cap $CAP)"
