#!/usr/bin/env bash
# Download TLC, the TLA+ model checker, at the one version Colony uses.
#
# Usage: scripts/get-tlc.sh <where to put tla2tools.jar>
set -euo pipefail

URL="https://github.com/tlaplus/tlaplus/releases/download/v1.7.4/tla2tools.jar"
SHA="936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88"

curl -fsSL --retry 3 -o "$1" "$URL"
echo "$SHA  $1" | { sha256sum -c - 2>/dev/null || shasum -a 256 -c -; }
