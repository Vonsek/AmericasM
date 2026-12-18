#!/usr/bin/env sh
# Builds the documentation site and the files for AI assistants into target/ai-docs/:
#   llms.txt, llms-full.txt, AGENTS.md, americasm-api.json, <page>.md and the HTML pages.
# Usage: tools/build-ai-docs.sh [site-url]   (default https://americasm.tech/docs)
set -eu
cd "$(dirname "$0")/.."
url="${1:-https://americasm.tech/docs}"
out="${CARGO_TARGET_DIR:-target}/ai-docs"
rm -rf "$out"
cargo run -q -p americasm-api-docgen -- --html-site "$out" --site-url "$url"
echo "Wrote $out (index: $out/llms.txt)"
