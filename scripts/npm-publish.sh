#!/usr/bin/env bash
# Publish one npm package tarball from the release workflow, then check the
# registry serves it. A version already on npm is skipped, so a re-run of a
# partly published release completes it; every other failure fails the
# release. The old `pnpm publish || echo 'Already published'` hid an expired
# token: npm answers that with a 404, and v0.11.9 never reached npm while the
# job passed.
#
# Usage: scripts/npm-publish.sh <tarball> <SHA256SUMS>     (NODE_AUTH_TOKEN set)
#
# <tarball> is one of the files `scripts/release-preflight.sh --pack-dir`
# checked and kept, and <SHA256SUMS> the checksum file it wrote beside them.
# The tarball is published as it is: npm does not unpack, rebuild or run any
# package script for a tarball (--ignore-scripts says so explicitly), so the
# bytes npm receives are the bytes the preflight checked. `pnpm pack` already
# rewrote every `workspace:*` reference when it made the tarball — the reason
# releases go through pnpm (taladb@0.9.3 went out with
# `"@taladb/web": "workspace:*"` from a plain `npm publish` of the folder).
set -euo pipefail

tgz="${1:?usage: scripts/npm-publish.sh <tarball> <SHA256SUMS>}"
sums="${2:?usage: scripts/npm-publish.sh <tarball> <SHA256SUMS>}"
# Absolute: npm reads a relative `dir/name.tgz` as a GitHub `owner/repo` spec.
tgz="$(cd "$(dirname "$tgz")" && pwd)/$(basename "$tgz")"

sha256() { if command -v sha256sum >/dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -d' ' -f1; }
want="$(awk -v f="$(basename "$tgz")" '$2 == f || $2 == "*" f { print $1 }' "$sums")"
got="$(sha256 "$tgz")"
if [[ -z "$want" || "$want" != "$got" ]]; then
    echo "::error::$tgz is $got; $sums says ${want:-nothing}. Not publishing."
    exit 1
fi

manifest="$(tar -xzOf "$tgz" package/package.json)"
name="$(node -e 'console.log(JSON.parse(process.argv[1]).name)' "$manifest")"
version="$(node -e 'console.log(JSON.parse(process.argv[1]).version)' "$manifest")"
published() { [[ "$(npm view "$name@$version" version 2>/dev/null)" == "$version" ]]; }
# What npm records for an upload: sha512 of the tarball, base64.
integrity="sha512-$(node -e 'process.stdout.write(require("crypto").createHash("sha512").update(require("fs").readFileSync(process.argv[1])).digest("base64"))' "$tgz")"
# A version npm already has counts as published only if it holds these exact
# bytes. A re-run of the whole workflow, or a moved tag, rebuilds every
# artifact; skipping on the version alone would leave npm serving bytes no
# preflight checked alongside packages from the new build.
same_bytes_on_npm() {
    local served
    served="$(npm view "$name@$version" dist.integrity 2>/dev/null || true)"
    if [[ "$served" == "$integrity" ]]; then
        echo "✓ $name@$version on npm is this tarball ($integrity)"
        return 0
    fi
    echo "::error::$name@$version on npm is ${served:-unknown}, not the checked tarball ($integrity). Re-run only the failed jobs of the original release run, which reuses its checked artifacts; do not re-run all jobs or move the tag."
    return 1
}

if published; then
    echo "$name@$version is already on npm."
    same_bytes_on_npm
    exit $?
fi

# A pre-release must not become what `npm install $name` resolves to.
tag=latest
[[ "$version" == *-* ]] && tag=next

# npm's exit status is the authority. A re-run can reach here while npm still
# hides a version it accepted minutes ago; npm then refuses the duplicate. That
# means an earlier publish worked only if npm then serves this version with
# these bytes; npm refuses an unpublished version the same way and never serves
# it again, which fails here after the wait.
echo "publishing $name@$version from $(basename "$tgz") (sha256 $got)"
if ! output="$(npm publish "$tgz" --ignore-scripts --access public --tag "$tag" 2>&1)"; then
    echo "$output"
    if grep -qE 'EPUBLISHCONFLICT|cannot publish over|previously published' <<<"$output"; then
        echo "npm refuses $name@$version as a duplicate; waiting for npm to serve it."
        for _ in $(seq 1 20); do
            if published; then
                same_bytes_on_npm
                exit $?
            fi
            sleep 15
        done
        echo "::error::npm refuses $name@$version but does not serve it (an unpublished version cannot be reused)."
        exit 1
    fi
    exit 1
fi
echo "$output"

# npm can take minutes to serve a large package ("being processed"), so the
# read-back only warns; v0.12.0 stopped here after a 60 s wait for @taladb/node.
for _ in $(seq 1 20); do
    if published; then
        echo "✓ $name@$version is on npm (dist-tag $tag)"
        same_bytes_on_npm
        exit $?
    fi
    sleep 15
done
echo "::warning::$name@$version was published, but npm did not serve it within 5 minutes; check it"
