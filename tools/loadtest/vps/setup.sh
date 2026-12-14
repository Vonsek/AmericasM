#!/usr/bin/env bash
# One-time VPS setup for the AmericasM load test (Ubuntu/Debian, run as root or with sudo).
# Installs build tools, Rust, perf, tc; tunes UDP buffers and file limits; builds the server and
# the load generator from this checkout in release mode; runs a 30 s smoke test.
#
#   sudo ./setup.sh            # from tools/loadtest/vps inside the cloned repo
set -euo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO="$(cd "$HERE/../../.." && pwd)"
SUDO=""; [[ $EUID -ne 0 ]] && SUDO="sudo"

echo "== packages"
export DEBIAN_FRONTEND=noninteractive
$SUDO apt-get update -y
$SUDO apt-get install -y build-essential pkg-config git curl python3 iproute2 procps util-linux rsync \
  sysstat gdb linux-tools-common "linux-tools-$(uname -r)" 2>/dev/null \
  || $SUDO apt-get install -y build-essential pkg-config git curl python3 iproute2 procps util-linux rsync sysstat gdb
command -v perf >/dev/null || echo "note: perf not available for this kernel; CPU profiles will be skipped"

echo "== rust"
if ! command -v cargo >/dev/null; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
  # shellcheck disable=SC1091
  . "$HOME/.cargo/env"
fi
rustup show active-toolchain >/dev/null 2>&1 || rustup default stable

echo "== kernel tuning (UDP buffers, backlog, files, core dumps)"
$SUDO tee /etc/sysctl.d/90-americasm-loadtest.conf >/dev/null <<'SYS'
net.core.rmem_max = 67108864
net.core.wmem_max = 67108864
net.core.rmem_default = 8388608
net.core.wmem_default = 8388608
net.core.netdev_max_backlog = 250000
net.ipv4.udp_mem = 262144 524288 1048576
fs.file-max = 2097152
kernel.perf_event_paranoid = 1
SYS
$SUDO sysctl -q -p /etc/sysctl.d/90-americasm-loadtest.conf || true
$SUDO tee /etc/security/limits.d/90-americasm-loadtest.conf >/dev/null <<'LIM'
* soft nofile 65536
* hard nofile 65536
* soft core unlimited
* hard core unlimited
LIM

echo "== build (release)"
cd "$REPO"
export RUSTC_WRAPPER=""
cargo build --locked --release -p americasm-server -p americasm-cli -p americasm-bench
BIN="${CARGO_TARGET_DIR:-$REPO/target}/release"
ls -la "$BIN/americasm-server" "$BIN/americasm-cli"

echo "== firewall: game port for the real client (UDP 30120) and assets (TCP 30122)"
if command -v ufw >/dev/null && $SUDO ufw status 2>/dev/null | grep -q "Status: active"; then
  $SUDO ufw allow 30120/udp; $SUDO ufw allow 30122/tcp
else
  echo "ufw not active; make sure the provider firewall allows UDP 30120 and TCP 30122 in"
fi

echo "== smoke test (30 s, 32 players)"
"$HERE/run.sh" --stages "32" --duration 20 --gap 2 --no-chaos --no-perf --out "/tmp/americasm-smoke-$$"
grep -q "p0032" "/tmp/americasm-smoke-$$/report.md" && echo "SETUP OK" || { echo "SMOKE TEST FAILED"; exit 1; }
