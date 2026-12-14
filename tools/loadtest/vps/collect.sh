#!/usr/bin/env bash
# Packs a run or suite folder for the results PR. Leaves out secrets (admin token, server identity
# key), databases and the pid file; replaces every IP address that is not loopback (127.x) or
# private (10.x, 192.168.x) with "ip-redacted" in all text files, so the VPS and the player's home
# address never reach Git. Keeps every log, CSV, JSON, profile and the report.
#
#   ./collect.sh ~/americasm-loadtest/suite-XXXX [more folders...]   ->  <folder>.tar.gz
set -uo pipefail
HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
for dir in "$@"; do
  dir="${dir%/}"
  [[ -d "$dir" ]] || { echo "not a folder: $dir"; continue; }
  # Reports for every run folder inside (a suite holds several).
  while IFS= read -r r; do python3 "$HERE/report.py" "$(dirname "$r")" >/dev/null 2>&1 || echo "report failed for $(dirname "$r") (raw data still packed)"; done \
    < <(find "$dir" -name run.log)
  tmp="$(mktemp -d)"
  name="$(basename "$dir")"
  rsync -a --exclude='admin_token.txt' --exclude='server_identity.key' --exclude='*.key' \
    --exclude='*.db' --exclude='*.db-*' --exclude='*.sqlite' --exclude='*.sqlite-*' --exclude='server.pid' \
    --exclude='*.tar.gz' "$dir/" "$tmp/$name/" 2>/dev/null || cp -a "$dir" "$tmp/$name"
  find "$tmp/$name" \( -name admin_token.txt -o -name '*.key' -o -name '*.db' -o -name '*.db-*' -o -name '*.sqlite*' -o -name server.pid \) -delete
  # Redact public IPv4 addresses in text files.
  find "$tmp/$name" -type f \( -name '*.log' -o -name '*.txt' -o -name '*.csv' -o -name '*.json' -o -name '*.jsonl' -o -name '*.md' -o -name '*.html' -o -name '*.toml' -o -name '*.prom' \) -print0 |
    xargs -0 -r sed -i -E 's/\b(([0-9]{1,3}\.){3}[0-9]{1,3})\b/\n\1\n/g; s/\n(127\.[0-9.]+|10\.[0-9.]+|192\.168\.[0-9.]+|0\.0\.0\.0)\n/\1/g; s/\n[0-9.]+\n/ip-redacted/g'
  out="$dir.tar.gz"
  tar -C "$tmp" -czf "$out" "$name"
  rm -rf "$tmp"
  echo "packed $out ($(du -h "$out" | cut -f1))"
  if tar -tzf "$out" | grep -E 'admin_token|identity\.key|\.db$'; then echo "WARNING: secret-looking file in $out"; fi
done
