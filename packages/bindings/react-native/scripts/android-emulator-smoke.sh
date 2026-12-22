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
#        ANDROID_NDK_HOME=... scripts/android-emulator-smoke.sh --selftest [abi]
#   abi: x86_64 (default) or arm64-v8a; adb must reach exactly one device.
#
# Diagnostics (RB-M4CF-03): with DIAG_DIR set, the script records the build
# and device identity and every run's parameters and exit status there, and
# after a failed run also the logcat buffers, tombstones (through `adb root`,
# which emulator images without Google APIs allow), a backtrace symbolized
# with the NDK's ndk-stack against the unstripped test binaries, the tests
# that started but never finished, and memory, load and disk figures.
# Collecting never changes the exit status and never retries a run. Files
# are scanned for credential-like strings before the caller uploads them.
# SMOKE_INJECT_SEGV_AFTER=<seconds> (validation only) sends SIGSEGV to the core
# test process that long into its run.
# --selftest builds nothing: it sends SIGSEGV to a throwaway `sleep` on the
# device through the same run and collection steps, and passes only if that
# run is reported as failed by signal 11 and a tombstone was collected.
set -euo pipefail

SELFTEST=0
if [ "${1:-}" = "--selftest" ]; then
  SELFTEST=1
  shift
fi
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

DIAG="${DIAG_DIR:-}"
DEV=/data/local/tmp/taladb-smoke
TEST_THREADS=2
if [ -n "$DIAG" ]; then
  mkdir -p "$DIAG"
  DIAG="$(cd "$DIAG" && pwd)"
  {
    echo "date_utc=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    echo "git_sha=$(git rev-parse HEAD 2>/dev/null || echo unknown)"
    echo "abi_requested=$ABI"
    echo "rustc=$(rustc --version 2>/dev/null || echo unknown)"
    echo "ndk=$ANDROID_NDK_HOME ($(sed -n 's/^Pkg.Revision *= *//p' "$ANDROID_NDK_HOME/source.properties" 2>/dev/null))"
    for prop in ro.build.version.sdk ro.build.version.release ro.product.cpu.abi ro.product.cpu.abilist \
                ro.build.fingerprint ro.build.type ro.product.model ro.kernel.qemu ro.boot.qemu.avd_name; do
      echo "$prop=$(adb shell getprop "$prop" </dev/null | tr -d '\r')"
    done
    echo "kernel=$(adb shell uname -a </dev/null | tr -d '\r')"
  } > "$DIAG/identity.txt" 2>&1 || true
  # Logs from this point on only.
  adb logcat -b all -c </dev/null >/dev/null 2>&1 || true
fi

# Resource figures at a moment (`label`), on the device and this host.
diag_resources() {
  local out="$DIAG/resources-$1.txt"
  {
    echo "== device /proc/meminfo"; adb shell cat /proc/meminfo </dev/null
    echo "== device /proc/loadavg"; adb shell cat /proc/loadavg </dev/null
    echo "== device df /data"; adb shell df -h /data </dev/null
    echo "== host uptime"; uptime
    echo "== host memory"; (free -m 2>/dev/null || vm_stat 2>/dev/null)
    echo "== host df"; df -h . 2>/dev/null
  } > "$out" 2>&1 || true
}

# Everything a failed run (`name`, its exit code) can tell. Never fails.
diag_failure() {
  local name="$1" code="$2" log="$3" dir="$DIAG/failure-$1"
  mkdir -p "$dir"
  cp "$log" "$dir/test-output.log" 2>/dev/null || true
  {
    echo "exit_status=$code"
    if [ "$code" -gt 128 ] 2>/dev/null; then
      echo "signal=$((code - 128)) ($(kill -l "$((code - 128))" 2>/dev/null || echo '?'))"
    fi
  } > "$dir/exit.txt"
  # Started but never reported: the tests running when the process died.
  if [ "$name" != selftest ]; then
    adb shell "cd $DEV && ./$name --list $(cat "$WORK/$name.filter") 2>/dev/null" </dev/null \
      | tr -d '\r' | sed -n 's/: test$//p' | LC_ALL=C sort > "$dir/listed.txt" || true
    sed -n 's/^test \(.*\) \.\.\. .*/\1/p' "$log" | tr -d '\r' | LC_ALL=C sort > "$dir/finished.txt" || true
    LC_ALL=C comm -23 "$dir/listed.txt" "$dir/finished.txt" > "$dir/not-finished.txt" || true
    # libtest starts tests in name order and reports only their end: the
    # first --test-threads names not finished are the ones that were running.
    {
      echo "# Inferred (libtest prints no start events): the first $TEST_THREADS"
      echo "# tests in name order that never reported, out of $(wc -l < "$dir/not-finished.txt" | tr -d ' ') not finished."
      head -n "$TEST_THREADS" "$dir/not-finished.txt"
    } > "$dir/running.txt" || true
  fi
  diag_resources "after-$name"
  # Tombstones are root-only. `adb root` restarts adbd: wait for it.
  adb root </dev/null > "$dir/adb-root.txt" 2>&1 || true
  sleep 2
  timeout 60 adb wait-for-device </dev/null || true
  adb logcat -d -b all -v threadtime </dev/null > "$dir/logcat-all.txt" 2>&1 || true
  adb logcat -d -b crash -v threadtime </dev/null > "$dir/logcat-crash.txt" 2>&1 || true
  adb shell dmesg </dev/null > "$dir/dmesg.txt" 2>&1 || true
  adb shell ls -l /data/tombstones </dev/null > "$dir/tombstones-list.txt" 2>&1 || true
  mkdir -p "$dir/tombstones"
  for t in $(adb shell ls /data/tombstones </dev/null 2>/dev/null | tr -d '\r' | grep '^tombstone_[0-9]*$' || true); do
    adb pull "/data/tombstones/$t" "$dir/tombstones/$t" </dev/null >/dev/null 2>&1 || true
  done
  # ndk-stack matches frames by file name: the binaries as they are named on
  # the device, unstripped (the host copies).
  if [ -x "$ANDROID_NDK_HOME/ndk-stack" ] && [ -d "$WORK/sym" ]; then
    for t in "$dir"/tombstones/tombstone_*; do
      [ -f "$t" ] || continue
      "$ANDROID_NDK_HOME/ndk-stack" -sym "$WORK/sym" -i "$t" > "$t.symbolized.txt" 2>&1 || true
    done
    "$ANDROID_NDK_HOME/ndk-stack" -sym "$WORK/sym" -i "$dir/logcat-crash.txt" > "$dir/logcat-crash.symbolized.txt" 2>&1 || true
  fi
  # ndk-stack covers the crashing thread only: every frame in a test binary,
  # on every thread, through llvm-symbolizer.
  local symbolizer
  symbolizer="$(find "$ANDROID_NDK_HOME/toolchains/llvm/prebuilt" -path '*/bin/llvm-symbolizer' 2>/dev/null | head -1)"
  if [ -n "$symbolizer" ]; then
    for t in "$dir"/tombstones/tombstone_*; do
      case "$t" in *.txt) continue ;; esac
      [ -f "$t" ] || continue
      while read -r line; do
        case "$line" in
          pid:*) echo "$line" ;;
          \#*" pc "*"$DEV/"*)
            local pc bin
            pc="$(echo "$line" | awk '{print $3}')"
            bin="$(echo "$line" | sed -n "s|.*$DEV/\([A-Za-z0-9_-]*\).*|\1|p")"
            if [ -f "$WORK/sym/$bin" ]; then
              echo "$line"
              "$symbolizer" --obj="$WORK/sym/$bin" "0x$pc" 2>/dev/null | sed '/^$/d; s/^/        /'
            fi
            ;;
        esac
      done < "$t" > "$t.all-threads.txt" 2>&1 || true
    done
  fi
  # Back to the shell user the tests run as. Checked: a later run as root
  # would skip its permission tests (they detect root).
  adb unroot </dev/null >/dev/null 2>&1 || true
  sleep 2
  timeout 60 adb wait-for-device </dev/null || true
  local uid
  uid="$(adb shell id -u </dev/null 2>/dev/null | tr -d '\r')"
  if [ "$uid" != 2000 ]; then
    echo "adb is still uid '$uid' after unroot: later runs are not as the shell user" > "$dir/unroot-failed.txt"
    echo "::warning::adb unroot failed (uid '$uid'); runs after $name are not as the shell user"
  fi
}

# Drop lines that look like credentials before anything is uploaded. Test
# data holds no real secrets; this guards against environment leaks.
diag_sanitize() {
  [ -n "$DIAG" ] || return 0
  grep -rlE 'gh[pousr]_[A-Za-z0-9]{20,}|github_pat_|AKIA[0-9A-Z]{16}|-----BEGIN [A-Z ]*PRIVATE KEY|ACTIONS_RUNTIME_TOKEN|ACTIONS_ID_TOKEN' "$DIAG" 2>/dev/null \
    | while read -r f; do
        sed -i.bak -E '/gh[pousr]_[A-Za-z0-9]{20,}|github_pat_|AKIA[0-9A-Z]{16}|-----BEGIN [A-Z ]*PRIVATE KEY|ACTIONS_RUNTIME_TOKEN|ACTIONS_ID_TOKEN/d' "$f" && rm -f "$f.bak"
        echo "sanitized: $f" >> "$DIAG/sanitized.txt"
      done || true
}

# One run of `name` on the device: its parameters, output and exit status;
# on failure, the diagnostics. Returns the run's own result.
run_on_device() {
  local name="$1" filter="$2" command="$3"
  echo "=== $name $filter"
  printf '%s\n' "$filter" > "$WORK/$name.filter"
  if [ -n "$DIAG" ]; then
    {
      echo "name=$name"
      echo "filter=$filter"
      echo "command=$command"
      echo "started_utc=$(date -u +%Y-%m-%dT%H:%M:%S.%NZ)"
    } > "$DIAG/run-$name.txt"
  fi
  adb shell "cd $DEV && $command; echo EXIT=\$?" </dev/null | tee "$WORK/$name.log"
  local code
  code="$(sed -n 's/^EXIT=\([0-9]*\).*/\1/p' "$WORK/$name.log" | tail -1)"
  code="${code:-255}"
  if [ -n "$DIAG" ]; then
    {
      echo "ended_utc=$(date -u +%Y-%m-%dT%H:%M:%S.%NZ)"
      echo "exit_status=$code"
    } >> "$DIAG/run-$name.txt"
    cp "$WORK/$name.log" "$DIAG/output-$name.log" 2>/dev/null || true
    if [ "$code" != 0 ]; then
      diag_failure "$name" "$code" "$WORK/$name.log" || true
    fi
  fi
  [ "$code" = 0 ]
}

if [ "$SELFTEST" = 1 ]; then
  [ -n "$DIAG" ] || { echo "--selftest needs DIAG_DIR" >&2; exit 2; }
  adb shell "rm -rf $DEV && mkdir -p $DEV" </dev/null
  # A dynamically linked system binary, killed by a signal from outside:
  # debuggerd writes a tombstone for it like for any native crash.
  # shellcheck disable=SC2016 # expands on the device
  if run_on_device selftest "" 'sleep 30 & p=$!; sleep 1; kill -SEGV $p; wait $p'; then
    echo "selftest: the crash was not reported as a failure" >&2
    exit 1
  fi
  diag_sanitize
  adb shell "rm -rf $DEV" </dev/null || true
  ok=1
  grep -q '^signal=11 ' "$DIAG/failure-selftest/exit.txt" || { echo "selftest: no SIGSEGV exit status" >&2; ok=0; }
  ls "$DIAG"/failure-selftest/tombstones/tombstone_* >/dev/null 2>&1 || { echo "selftest: no tombstone collected" >&2; ok=0; }
  grep -q 'SIGSEGV' "$DIAG/failure-selftest/logcat-crash.txt" || { echo "selftest: no crash in logcat" >&2; ok=0; }
  [ "$ok" = 1 ] && echo "selftest: diagnostics collected for a SIGSEGV run"
  [ "$ok" = 1 ]
  exit $?
fi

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

adb shell "rm -rf $DEV && mkdir -p $DEV/tmp"
mkdir -p "$WORK/sym"
# adb reads stdin: keep it off the loop's input, or it eats the next lines.
while read -r name path; do
  adb push "$path" "$DEV/$name" >/dev/null </dev/null
  adb shell chmod 755 "$DEV/$name" </dev/null
  # For symbolization, under the name the device runs it by.
  cp "$path" "$WORK/sym/$name" || true
  if [ -n "$DIAG" ]; then
    {
      echo "$name host_path=$path"
      echo "$name host_sha256=$( (sha256sum "$path" 2>/dev/null || shasum -a 256 "$path") | cut -d' ' -f1)"
      echo "$name device_sha256=$(adb shell sha256sum "$DEV/$name" </dev/null | tr -d '\r' | cut -d' ' -f1)"
    } >> "$DIAG/identity.txt" 2>&1 || true
  fi
done < "$WORK/bins"
[ -z "$DIAG" ] || diag_resources before

run() {
  local name="$1" filter="$2"
  # TMPDIR: tempfile directories on the data partition, next to the binary.
  local command="TMPDIR=$DEV/tmp RUST_BACKTRACE=1 ./$name --test-threads=$TEST_THREADS $filter"
  # Validation of the diagnostics only (never set in CI): the first run is
  # sent SIGSEGV from outside after this many seconds, like a crash
  # mid-test, through the real binary, collection and symbolization.
  if [ -n "${SMOKE_INJECT_SEGV_AFTER:-}" ] && [ "$name" = core ]; then
    # By name: the device shell keeps its own process between `$!` and the
    # test binary, even with `exec`.
    command="$command & p=\$!; sleep $SMOKE_INJECT_SEGV_AFTER; kill -SEGV \$(pidof $name); wait \$p"
  fi
  run_on_device "$name" "$filter" "$command"
}

status=0
run core backup:: || status=1
run ffi backup_tools || status=1
diag_sanitize || true
adb shell "rm -rf $DEV" || true
exit "$status"
