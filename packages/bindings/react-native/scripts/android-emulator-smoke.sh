#!/usr/bin/env bash
# Android emulator smoke gate for native backup and restore (v0.14.0 M4-B-F).
#
# Builds the core's backup tests and the FFI's backup tool tests for one
# Android ABI, pushes them to the running emulator or device (adb), and runs
# them there. That exercises, on Android's own kernel and bionic:
#   - loading the library code (the test binaries link the same crates the
#     shipped libtaladb_ffi.so does, built the same way);
#   - publication by renameat2(RENAME_NOREPLACE), including refusal of an
#     existing destination, competing restores and every fault point;
#   - backup -> verify -> inspect -> restore -> reopen -> query through the
#     FFI's JSON operations, refusals, cancellation and artifact removal.
# Below API 30 backup and restore refuse by design, so every publishing test
# fails there with that refusal (run it on API 30 or later for a pass).
#
# Not covered: the tests run as the adb shell user, not inside an app, so the
# app SELinux domain (which forbids hard links) and the app seccomp filter are
# not exercised; the React Native device harness covers those.
#
# Usage: ANDROID_NDK_HOME=... scripts/android-emulator-smoke.sh [abi]
#   abi: x86_64 (default) or arm64-v8a; adb must reach exactly one device.
set -euo pipefail

ABI="${1:-x86_64}"
case "$ABI" in
  x86_64) TRIPLE=x86_64-linux-android ;;
  arm64-v8a) TRIPLE=aarch64-linux-android ;;
  *) echo "unsupported ABI: $ABI" >&2; exit 2 ;;
esac
: "${ANDROID_NDK_HOME:?set ANDROID_NDK_HOME}"

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../../.." && pwd)"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT
cd "$ROOT"

echo "Device: $(adb shell getprop ro.product.model | tr -d '\r'), API $(adb shell getprop ro.build.version.sdk | tr -d '\r'), ABI $(adb shell getprop ro.product.cpu.abi | tr -d '\r')"

# The NDK toolchain environment cargo-ndk uses (it does not pass cargo's
# JSON messages through itself). --platform 24: the oldest API level the
# package supports, as for the shipped library. Release: the tests are I/O
# and crypto heavy.
cargo ndk-env -t "$ABI" --platform 24 > "$WORK/env.sh"
# shellcheck disable=SC1091
source "$WORK/env.sh"
# Link with the NDK's clang driver for API 24 directly: cargo-ndk's linker
# wrapper fails to relink when the previous test executable exists.
case "$(uname -s)" in
  Darwin) HOST_TAG=darwin-x86_64 ;;
  *) HOST_TAG=linux-x86_64 ;;
esac
LINKER="$ANDROID_NDK_HOME/toolchains/llvm/prebuilt/$HOST_TAG/bin/${TRIPLE}24-clang"
test -x "$LINKER" || { echo "NDK linker not found: $LINKER" >&2; exit 1; }
TRIPLE_ENV="$(echo "$TRIPLE" | tr 'a-z-' 'A-Z_')"
export "CARGO_TARGET_${TRIPLE_ENV}_LINKER=$LINKER"
cargo test --target "$TRIPLE" --release --no-run --lib \
  -p taladb -p taladb-ffi --features taladb/backup \
  --message-format=json > "$WORK/build.json"

python3 - "$WORK/build.json" "$WORK/bins" <<'PY'
import json, sys
bins = {}
for line in open(sys.argv[1]):
    try:
        m = json.loads(line)
    except ValueError:
        continue
    if m.get("reason") == "compiler-artifact" and m.get("executable") and m.get("profile", {}).get("test"):
        bins[m["target"]["name"]] = m["executable"]
want = {"taladb": "core", "taladb_ffi": "ffi"}
missing = [k for k in want if k not in bins]
if missing:
    sys.exit(f"test binaries not built: {missing}")
with open(sys.argv[2], "w") as f:
    for k, v in want.items():
        f.write(f"{v} {bins[k]}\n")
PY

DEV=/data/local/tmp/taladb-smoke
adb shell "rm -rf $DEV && mkdir -p $DEV/tmp"
# adb reads stdin: keep it off the loop's input, or it eats the next lines.
while read -r name path; do
  adb push "$path" "$DEV/$name" >/dev/null </dev/null
  adb shell chmod 755 "$DEV/$name" </dev/null
done < "$WORK/bins"

run() {
  local name="$1" filter="$2"
  echo "=== $name $filter"
  # TMPDIR: tempfile directories on the data partition, next to the binary.
  adb shell "cd $DEV && TMPDIR=$DEV/tmp RUST_BACKTRACE=1 ./$name --test-threads=2 $filter; echo EXIT=\$?" \
    </dev/null | tee "$WORK/$name.log"
  grep -q '^EXIT=0' "$WORK/$name.log"
}

status=0
run core backup:: || status=1
run ffi backup_tools || status=1
adb shell "rm -rf $DEV" || true
exit "$status"
