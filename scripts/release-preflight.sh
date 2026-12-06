#!/usr/bin/env bash
# Check everything a release publishes, before anything is published.
#
# release.yml runs this in `release-artifacts`, which every publishing job
# depends on. A missing or mislabeled build artifact, a version that differs from the tag, an
# unrewritten `workspace:*` reference or an incomplete package then stops the
# release while nothing is on crates.io, npm or GitHub yet. It cannot make the
# release atomic: a registry or network failure part-way through publishing
# still leaves it part-published, and a re-run completes it (each publish step
# skips what is already there).
#
# Usage: scripts/release-preflight.sh <version> [--no-install] [--pack-dir <dir>]
#
# Run from the repository root after `pnpm install`, with the release's build
# artifacts staged where release-artifacts stages them:
#   packages/bindings/web/pkg/                                 release-wasm (extracted)
#   packages/bindings/node/taladb-node.*.node                  taladb-node-*
#   packages/bindings/react-native/ios/TalaDBFfi.xcframework   release-rn-ios
#   packages/bindings/react-native/android/src/main/jniLibs    release-rn-android
#   packages/clients/taladb/dist, packages/clients/react/dist  release-taladb(-react)
# and, when RELEASE_ASSETS names a directory, the GitHub release assets in it.
#
# Each package is packed with `pnpm pack`, which rewrites `workspace:*` to this
# version, and the tarball itself is checked. Unless --no-install, the packed
# taladb, @taladb/node, @taladb/web and @taladb/react are installed into an
# empty project outside the repository and loaded.
#
# With --pack-dir, and only when every check passed, the five checked tarballs
# are copied into <dir> with a SHA256SUMS file. publish-npm publishes exactly
# those files (scripts/npm-publish.sh), so what npm receives is what was
# checked here, byte for byte: nothing is packed or built again.
# Needs: node, pnpm, npm, tar, file, python3, sha256sum or shasum.
set -euo pipefail

usage="usage: scripts/release-preflight.sh <version> [--no-install] [--pack-dir <dir>]"
version="${1:?$usage}"
shift
install=1
pack_dir=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --no-install) install=0 ;;
    --pack-dir) pack_dir="${2:?$usage}"; shift ;;
    *) echo "$usage" >&2; exit 2 ;;
  esac
  shift
done

root="$(pwd)"
[[ -f "$root/pnpm-workspace.yaml" ]] || { echo "::error::run from the repository root"; exit 2; }

status=0
fail() { echo "::error::$*"; status=1; }
ok() { echo "ok   $*"; }
need_file() { if [[ -s "$1" ]]; then ok "$1"; else fail "missing or empty: $1"; fi; }

work="$(mktemp -d "${RUNNER_TEMP:-${TMPDIR:-/tmp}}/release-preflight.XXXXXX")"
trap 'rm -rf "$work"' EXIT

echo "== versions"
node scripts/sync-version.js --check "$version" || status=1

echo "== @taladb/node binaries"
scripts/check-node-binaries.sh packages/bindings/node || status=1

echo "== @taladb/web (wasm-pack output)"
pkg=packages/bindings/web/pkg
need_file "$pkg/taladb_web_bg.wasm"
need_file "$pkg/taladb_web.js"
need_file "$pkg/taladb_web.d.ts"
# wasm-pack records the crate version here; without it the build cannot be
# tied to this release.
need_file "$pkg/package.json"
need_file packages/bindings/web/worker/taladb.worker.js
if [[ -s "$pkg/taladb_web_bg.wasm" ]]; then
  magic="$(head -c 4 "$pkg/taladb_web_bg.wasm" | od -An -tx1 | tr -d ' \n')"
  if [[ "$magic" == "0061736d" ]]; then ok "taladb_web_bg.wasm is a WebAssembly module"
  else fail "$pkg/taladb_web_bg.wasm is not a WebAssembly module (magic $magic)"; fi
fi
# wasm-pack writes pkg/.gitignore with `*`; the packer honours it and would
# leave pkg/ out of the tarball (release.yml removes it after extracting).
[[ -e "$pkg/.gitignore" ]] && fail "$pkg/.gitignore would exclude pkg/ from the package"
if [[ -f "$pkg/package.json" ]]; then
  built="$(node -p "require('./$pkg/package.json').version")"
  if [[ "$built" == "$version" ]]; then ok "wasm-pack built $built"; else fail "WASM was built as $built, not $version"; fi
fi

echo "== @taladb/react-native native libraries"
python3 - "$version" <<'PY' || status=1
import os, plistlib, struct, sys
ok = True
def err(msg):
    global ok
    ok = False
    print(f"::error::{msg}")

xc = "packages/bindings/react-native/ios/TalaDBFfi.xcframework"
try:
    with open(f"{xc}/Info.plist", "rb") as f:
        libs = plistlib.load(f)["AvailableLibraries"]
except Exception as e:  # noqa: BLE001 - report any unreadable plist
    err(f"{xc}/Info.plist unreadable: {e}")
    libs = []
want = {("ios", None): {"arm64"}, ("ios", "simulator"): {"arm64", "x86_64"}}
got = {(l.get("SupportedPlatform"), l.get("SupportedPlatformVariant")): l for l in libs}
if set(got) != set(want):
    err(f"xcframework slices {sorted(map(str, got))}, expected {sorted(map(str, want))}")
CPU = {0x0100000C: "arm64", 0x01000007: "x86_64"}
for key, archs in want.items():
    lib = got.get(key)
    if lib is None:
        continue
    if set(lib.get("SupportedArchitectures", [])) != archs:
        err(f"slice {key} architectures {lib.get('SupportedArchitectures')}, expected {sorted(archs)}")
    d = f"{xc}/{lib['LibraryIdentifier']}"
    a = f"{d}/{lib['LibraryPath']}"
    if lib["LibraryPath"] != "libtaladb_ffi.a" or not os.path.isfile(a):
        err(f"slice {key}: expected {d}/libtaladb_ffi.a")
        continue
    with open(a, "rb") as f:
        head = f.read(8 + 20 * 4)
    if len(archs) == 1:
        if head[:8] != b"!<arch>\n":
            err(f"{a} is not a static library")
    else:
        # lipo output: big-endian fat header, then one fat_arch per slice.
        magic, n = struct.unpack(">II", head[:8])
        found = {CPU.get(struct.unpack(">I", head[8 + 20 * i: 12 + 20 * i])[0], "?") for i in range(n)} if magic == 0xCAFEBABE else set()
        if found != archs:
            err(f"{a} holds {sorted(found) or 'no fat header'}, expected {sorted(archs)}")
    headers = sorted(os.listdir(f"{d}/Headers")) if os.path.isdir(f"{d}/Headers") else []
    if headers != ["taladb.h"]:
        err(f"{d}/Headers holds {headers}, expected only taladb.h")
    if ok:
        print(f"ok   {a} ({', '.join(sorted(archs))}), Headers: taladb.h")
sys.exit(0 if ok else 1)
PY

jni=packages/bindings/react-native/android/src/main/jniLibs
for entry in "arm64-v8a|ELF 64-bit LSB.*ARM aarch64" "armeabi-v7a|ELF 32-bit LSB.*ARM" "x86_64|ELF 64-bit LSB.*x86-64"; do
  abi="${entry%%|*}"
  so="$jni/$abi/libtaladb_ffi.so"
  if [[ ! -f "$so" ]]; then fail "missing $so"; continue; fi
  desc="$(file -b "$so")"
  if grep -qE "${entry#*|}" <<<"$desc"; then ok "$so: ${desc%%,*}"; else fail "$so is not an $abi library: $desc"; fi
done
extra="$(find "$jni" -type f ! -path '*/arm64-v8a/libtaladb_ffi.so' ! -path '*/armeabi-v7a/libtaladb_ffi.so' ! -path '*/x86_64/libtaladb_ffi.so' 2>/dev/null || true)"
[[ -z "$extra" ]] || fail "unexpected files in $jni: $extra"

echo "== C header and FFI ABI version"
# Every shipped copy of taladb.h must be the generated header (CI checks that
# against the Rust source with gen-header.sh --check), its ABI version must be
# the library's, and every native library must export taladb_ffi_abi_version.
python3 - "$version" <<'PY' || status=1
import glob, os, re, sys, zipfile
version = sys.argv[1]
ok = True
def err(msg):
    global ok
    ok = False
    print(f"::error::{msg}")

canon_path = "packages/bindings/ffi/include/taladb.h"
canon = open(canon_path, "rb").read()
modmap = open("packages/bindings/ffi/include/module.modulemap", "rb").read()
h = re.search(rb"#define TALADB_FFI_ABI_VERSION (\d+)", canon)
r = re.search(r"pub const TALADB_FFI_ABI_VERSION: u32 = (\d+);", open("packages/bindings/ffi/src/lib.rs").read())
if not h or not r or h.group(1).decode() != r.group(1):
    err(f"{canon_path} declares ABI {h and h.group(1).decode()}, the library {r and r.group(1)}")
else:
    print(f"ok   FFI ABI version {r.group(1)} (header and library agree)")

copies = {"packages/bindings/react-native/cpp/taladb.h": open("packages/bindings/react-native/cpp/taladb.h", "rb").read()}
for p in glob.glob("packages/bindings/react-native/ios/TalaDBFfi.xcframework/*/Headers/taladb.h"):
    copies[p] = open(p, "rb").read()
assets = os.environ.get("RELEASE_ASSETS")
if assets:
    for name, want in ((f"taladb-ffi-android-{version}.zip", {"include/taladb.h"}),
                       (f"TalaDBFFI-{version}.xcframework.zip", {"Headers/taladb.h", "Headers/module.modulemap"})):
        path = os.path.join(assets, name)
        if not os.path.isfile(path):
            continue  # reported as missing below
        with zipfile.ZipFile(path) as z:
            found = [n for n in z.namelist() if any(n.endswith("/" + w) for w in want)]
            if not any(n.endswith("taladb.h") for n in found):
                err(f"{name} carries no taladb.h")
            for n in found:
                data = z.read(n)
                if n.endswith("module.modulemap"):
                    if data != modmap:
                        err(f"{name}:{n} differs from packages/bindings/ffi/include/module.modulemap")
                else:
                    copies[f"{name}:{n}"] = data
for p, data in sorted(copies.items()):
    if data != canon:
        err(f"{p} differs from {canon_path}")
if ok:
    print(f"ok   {len(copies)} shipped copies of taladb.h match {canon_path}")

libs = glob.glob("packages/bindings/react-native/android/src/main/jniLibs/*/libtaladb_ffi.so") + \
       glob.glob("packages/bindings/react-native/ios/TalaDBFfi.xcframework/*/libtaladb_ffi.a")
for p in libs:
    if b"taladb_ffi_abi_version" not in open(p, "rb").read():
        err(f"{p} does not export taladb_ffi_abi_version")
if libs and ok:
    print(f"ok   {len(libs)} native libraries export taladb_ffi_abi_version")
sys.exit(0 if ok else 1)
PY

echo "== pack (pnpm pack: the tarballs publish-npm uploads)"
packages=(packages/bindings/web packages/bindings/node packages/bindings/react-native packages/clients/react packages/clients/taladb)
packed=()
for dir in "${packages[@]}"; do
  name="$(node -p "require('./$dir/package.json').name")"
  if ! tgz="$(cd "$dir" && pnpm pack --pack-destination "$work" 2>&1 | tail -n 1)"; then
    fail "pnpm pack failed for $name: $tgz"; continue
  fi
  tgz="$work/$(basename "$tgz")"
  [[ -f "$tgz" ]] || { fail "pnpm pack wrote no tarball for $name"; continue; }
  packed+=("$tgz")
  out="$work/unpacked/$name"
  mkdir -p "$out"
  tar -xzf "$tgz" -C "$out"
  echo "$name -> $(basename "$tgz") ($(tar -tzf "$tgz" | wc -l | tr -d ' ') files)"
  node - "$out/package" "$name" "$version" <<'JS' || status=1
const fs = require('fs'), path = require('path')
const [dir, name, version] = process.argv.slice(2)
let ok = true
const err = (m) => { ok = false; console.log(`::error::${name}: ${m}`) }
const pj = JSON.parse(fs.readFileSync(path.join(dir, 'package.json'), 'utf8'))
if (pj.name !== name) err(`tarball is ${pj.name}`)
if (pj.version !== version) err(`version ${pj.version}, expected ${version}`)
// Every reference between our own packages must name this release; a
// `workspace:` spec left in place is unresolvable for every consumer.
for (const field of ['dependencies', 'peerDependencies', 'optionalDependencies', 'devDependencies']) {
  for (const [dep, spec] of Object.entries(pj[field] ?? {})) {
    if (String(spec).startsWith('workspace:')) err(`${field}.${dep} is still ${spec}`)
    else if (field !== 'devDependencies' && (dep === 'taladb' || dep.startsWith('@taladb/'))
             && spec !== version && spec !== `^${version}`) err(`${field}.${dep} is ${spec}, expected ${version} or ^${version}`)
  }
}
// Every file the manifest points at must be in the tarball.
const refs = []
const walk = (v) => { if (typeof v === 'string') refs.push(v); else if (v && typeof v === 'object') Object.values(v).forEach(walk) }
walk(pj.exports); for (const k of ['main', 'module', 'types', 'typings', 'react-native']) if (pj[k]) refs.push(pj[k])
// An entry without an extension (@taladb/react-native's "main": "src/index")
// resolves as Node and Metro resolve it.
const resolves = (r) => ['', '.js', '.mjs', '.cjs', '.ts', '.tsx', '/index.js', '/index.ts', '/index.tsx']
  .some((ext) => fs.existsSync(path.join(dir, r + ext)) && fs.statSync(path.join(dir, r + ext)).isFile())
for (const r of refs) if (!r.includes('*') && !resolves(r)) err(`manifest references ${r}, not in the tarball`)
// What each package cannot work without.
const required = {
  '@taladb/web': ['pkg/taladb_web_bg.wasm', 'pkg/taladb_web.js', 'pkg/taladb_web.d.ts', 'worker/taladb.worker.js'],
  '@taladb/node': ['index.js', 'index.d.ts', ...['darwin-arm64', 'darwin-x64', 'linux-x64-gnu', 'linux-arm64-gnu', 'win32-x64-msvc'].map((s) => `taladb-node.${s}.node`)],
  '@taladb/react-native': ['taladb-react-native.podspec', 'cpp/taladb.h', 'cpp/TalaDBHostObject.cpp', 'cpp/TalaDBJni.cpp',
    'ios/TalaDBFfi.xcframework/Info.plist', 'ios/TalaDBFfi.xcframework/ios-arm64/libtaladb_ffi.a',
    'ios/TalaDBFfi.xcframework/ios-arm64/Headers/taladb.h',
    'ios/TalaDBFfi.xcframework/ios-arm64_x86_64-simulator/libtaladb_ffi.a',
    'ios/TalaDBFfi.xcframework/ios-arm64_x86_64-simulator/Headers/taladb.h',
    ...['arm64-v8a', 'armeabi-v7a', 'x86_64'].map((a) => `android/src/main/jniLibs/${a}/libtaladb_ffi.so`)],
  '@taladb/react': [],
  'taladb': ['backup/package.json', 'backup/node/package.json'],
}[name] ?? []
for (const f of required) {
  const p = path.join(dir, f)
  if (!fs.existsSync(p) || fs.statSync(p).size === 0) err(`tarball lacks ${f}`)
}
if (name === 'taladb') {
  // taladb/backup must stay import-free: no engine, no Node built-in, no
  // dependency can reach a browser or React Native bundle through it.
  for (const f of ['dist/backup.mjs', 'dist/backup.js']) {
    const p = path.join(dir, f)
    if (fs.existsSync(p) && /\bimport\s*[{*("'\s]|\bfrom\s*["']|\brequire\s*\(/.test(fs.readFileSync(p, 'utf8'))) err(`${f} imports something`)
  }
}
if (name === '@taladb/node') {
  const n = fs.readdirSync(dir).filter((f) => f.endsWith('.node'))
  if (n.length !== 5) err(`tarball holds ${n.length} .node files: ${n.join(', ')}`)
}
if (ok) console.log(`ok   ${name}@${pj.version}: manifest, internal references and required files`)
process.exit(ok ? 0 : 1)
JS
done

if [[ -n "${RELEASE_ASSETS:-}" ]]; then
  echo "== GitHub release assets ($RELEASE_ASSETS)"
  for f in taladb-x86_64-unknown-linux-gnu.tar.gz taladb-aarch64-apple-darwin.tar.gz \
           taladb-x86_64-apple-darwin.tar.gz taladb-x86_64-pc-windows-msvc.zip install.sh; do
    need_file "$RELEASE_ASSETS/$f"
  done
  a="taladb-ffi-android-$version.zip"
  need_file "$RELEASE_ASSETS/$a"
  if [[ -f "$RELEASE_ASSETS/$a.sha256" ]]; then
    if (cd "$RELEASE_ASSETS" && sha256sum -c "$a.sha256"); then ok "$a matches its .sha256"; else fail "$a does not match $a.sha256"; fi
  else
    fail "missing $RELEASE_ASSETS/$a.sha256"
  fi
  s="TalaDBFFI-$version.xcframework.zip"
  need_file "$RELEASE_ASSETS/$s"
  if [[ ! -f "$RELEASE_ASSETS/$s" ]]; then
    :  # already reported
  elif [[ -f "$RELEASE_ASSETS/$s.checksum" ]]; then
    # `swift package compute-checksum` is the SHA-256 of the archive.
    want="$(tr -d '[:space:]' <"$RELEASE_ASSETS/$s.checksum")"
    got="$(sha256sum "$RELEASE_ASSETS/$s" | cut -d' ' -f1)"
    if [[ "$want" == "$got" ]]; then ok "$s matches its checksum"; else fail "$s is $got; its .checksum says $want"; fi
  else
    fail "missing $RELEASE_ASSETS/$s.checksum"
  fi
fi

if [[ "$install" == 1 ]]; then
  echo "== install the packed packages into an empty project"
  consumer="$work/consumer"
  mkdir -p "$consumer"
  cp scripts/node-package-smoke.mjs "$consumer/"
  tgz() { ls "$work"/"$1"-[0-9]*.tgz; }
  tarballs=()
  for t in taladb-node taladb-web taladb taladb-react; do
    if f="$(tgz "$t")"; then tarballs+=("$f"); else fail "no packed $t tarball"; fi
  done
  # Each command is checked on its own: inside `( ... ) || fail`, bash
  # ignores `set -e`, and only the last command would count.
  if (cd "$consumer" && npm init -y >/dev/null); then :; else fail "npm init failed"; fi
  # One install, so the exact-version peers of taladb resolve to these
  # tarballs rather than to the registry, where this version does not exist yet.
  if (cd "$consumer" && npm install --no-audit --no-fund "${tarballs[@]}"); then
    ok "installed the packed taladb, @taladb/node, @taladb/web and @taladb/react"
  else
    fail "the packed packages did not install"
  fi
  if (cd "$consumer" && node node-package-smoke.mjs); then ok "@taladb/node smoke test (five-binary tarball)"; else fail "@taladb/node smoke test failed"; fi
  if (cd "$consumer" && node --input-type=module -e '
      import { openDB } from "taladb"
      import * as react from "@taladb/react"
      const db = await openDB("preflight.db", { config: {} })
      const c = db.collection("preflight")
      await c.insert({ n: 1 })
      if ((await c.find({ n: 1 })).length !== 1) throw new Error("taladb client query failed")
      await db.close()
      if (typeof react.TalaDBProvider !== "function") throw new Error("@taladb/react has no TalaDBProvider")
    '); then
    ok "taladb client opened, wrote and queried through the packed @taladb/node; @taladb/react loads"
  else
    fail "the packed taladb / @taladb/react did not load"
  fi
  if (cd "$consumer" && node --input-type=module -e '
      import { createPresignedHttpTransport, createBackupObjectKey, BackupTransportError } from "taladb/backup"
      import { createNodeHttpFetch } from "taladb/backup/node"
      if (typeof createPresignedHttpTransport !== "function" || typeof createNodeHttpFetch !== "function") throw new Error("missing export")
      if (!/^[0-9a-f]{32}\.tdbk$/.test(createBackupObjectKey())) throw new Error("bad object key")
      if (!(new BackupTransportError("http", "x") instanceof Error)) throw new Error("bad error class")
    ') && (cd "$consumer" && node -e '
      const b = require("taladb/backup"), n = require("taladb/backup/node")
      if (typeof b.createPresignedHttpTransport !== "function" || typeof n.createNodeHttpFetch !== "function") throw new Error("missing export")
    '); then
    ok "taladb/backup and taladb/backup/node load from the packed taladb (ESM and CommonJS)"
  else
    fail "taladb/backup did not load from the packed taladb"
  fi
fi

if [[ -n "$pack_dir" && "$status" == 0 ]]; then
  echo "== keep the checked tarballs in $pack_dir"
  if [[ "${#packed[@]}" != "${#packages[@]}" ]]; then
    fail "packed ${#packed[@]} tarballs, expected ${#packages[@]}"
  elif mkdir -p "$pack_dir" && [[ -z "$(ls -A "$pack_dir")" ]]; then
    cp "${packed[@]}" "$pack_dir/"
    sum() { if command -v sha256sum >/dev/null; then sha256sum "$@"; else shasum -a 256 "$@"; fi; }
    (cd "$pack_dir" && sum *.tgz > SHA256SUMS && cat SHA256SUMS)
  else
    fail "--pack-dir $pack_dir must be a new or empty directory"
  fi
fi

if [[ "$status" == 0 ]]; then
  echo "Release preflight passed for $version: nothing is missing, mislabeled or misversioned."
else
  echo "::error::Release preflight failed for $version; nothing must be published."
fi
exit "$status"
