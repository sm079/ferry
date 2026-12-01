#!/usr/bin/env bash
# Builds the app into an unsigned build/PCTransfer.ipa, on Linux (or WSL) or macOS.
# Needs xtool with its Darwin Swift SDK.
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
out="$here/build/PCTransfer.ipa"
mkdir -p "$here/build"
rm -f "$out"
cd "$here"
stamp="$here/build/.started"
touch "$stamp"
xtool dev build --configuration release --ipa
ipa=$(find xtool -maxdepth 2 -name '*.ipa' -newer "$stamp" | head -1)
[ -n "$ipa" ] || { echo "no .ipa from xtool" >&2; exit 1; }
cp "$ipa" "$out"
echo "built $out"
