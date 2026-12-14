#!/usr/bin/env bash
# Packs a run folder (or the whole results root) for sending back / committing to the PR.
# Leaves out secrets (admin token, server identity key) and databases; keeps every log, CSV,
# JSON, profile and the report. Large raw files (perf.data) are compressed, never dropped.
#
#   ./collect.sh ~/americasm-loadtest/run-XXXX [more folders...]   ->  <folder>.tar.gz
set -uo pipefail
for dir in "$@"; do
  dir="${dir%/}"
  [[ -d "$dir" ]] || { echo "not a folder: $dir"; continue; }
  python3 "$(dirname "$0")/report.py" "$dir" >/dev/null 2>&1 || echo "report failed for $dir (raw data still packed)"
  out="$dir.tar.gz"
  tar -C "$(dirname "$dir")" -czf "$out" \
    --exclude='admin_token.txt' --exclude='server_identity.key' --exclude='*.key' \
    --exclude='*.db' --exclude='*.db-*' --exclude='*.sqlite' --exclude='*.sqlite-*' \
    --exclude='server.pid' "$(basename "$dir")"
  echo "packed $out ($(du -h "$out" | cut -f1))"
  # Double-check nothing secret slipped in.
  if tar -tzf "$out" | grep -E 'admin_token|identity\.key|\.db$' ; then echo "WARNING: secret-looking file in $out"; fi
done
