#!/usr/bin/env bash
# Check that packages/bindings/node holds exactly the native binaries
# @taladb/node advertises, each built for the right OS and CPU. Run before
# publishing: the package ships them all in one tarball, and `index.js` loads
# `taladb-node.<platform>.node` from it, so a missing file means
# `require('@taladb/node')` fails on that platform (v0.13.4 M4, X-01: 0.9.3 to
# 0.13.3 shipped no darwin-x64 or linux-arm64 binary).
#
# Usage: scripts/check-node-binaries.sh [package-dir]   (needs `file`)
set -euo pipefail

dir="${1:-packages/bindings/node}"
# napi-rs suffix -> what `file` must report for it.
expected=(
  "darwin-arm64|Mach-O 64-bit.*arm64"
  "darwin-x64|Mach-O 64-bit.*x86_64"
  "linux-x64-gnu|ELF 64-bit LSB.*x86-64"
  "linux-arm64-gnu|ELF 64-bit LSB.*(ARM aarch64|aarch64)"
  "win32-x64-msvc|PE32\+ executable.*x86-64"
)

status=0
for entry in "${expected[@]}"; do
  suffix="${entry%%|*}"
  pattern="${entry#*|}"
  f="$dir/taladb-node.$suffix.node"
  if [[ ! -f "$f" ]]; then
    echo "::error::missing $f"
    status=1
    continue
  fi
  desc="$(file -b "$f")"
  if grep -qE "$pattern" <<<"$desc"; then
    echo "ok   $(basename "$f"): $desc"
  else
    echo "::error::$f is not a $suffix binary: $desc"
    status=1
  fi
done

# Nothing else: a stray binary would be published too.
count="$(find "$dir" -maxdepth 1 -name '*.node' | wc -l | tr -d ' ')"
if [[ "$count" != "${#expected[@]}" ]]; then
  echo "::error::expected ${#expected[@]} .node files in $dir, found $count"
  find "$dir" -maxdepth 1 -name '*.node'
  status=1
fi

# The triples package.json advertises must be the same five.
node -e '
  const t = require(require("path").resolve(process.argv[1], "package.json")).napi.triples.additional.slice().sort();
  const want = ["aarch64-apple-darwin","aarch64-unknown-linux-gnu","x86_64-apple-darwin","x86_64-pc-windows-msvc","x86_64-unknown-linux-gnu"];
  if (JSON.stringify(t) !== JSON.stringify(want)) { console.error("::error::napi.triples changed: " + t.join(", ")); process.exit(1); }
' "$dir" || status=1

exit "$status"
