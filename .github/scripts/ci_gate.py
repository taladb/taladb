#!/usr/bin/env python3
"""Decides whether a CI run counts as passed. Used by `ci-pass` in ci.yml.

Every job must end with exactly the result this run calls for: `success`, or
`skipped` for a job that ci.yml excludes from this kind of run. Anything else
fails, including results that are not listed in GitHub's documentation. GitHub
reports a job that never got a runner as `abandoned`; a check that only looked
for known failures let that pass as success.

Reads NEEDS (`toJSON(needs)`), EVENT (`github.event_name`) and REF
(`github.ref`) from the environment.
"""

import json
import os
import sys

# Jobs that run whenever code changed.
CODE_JOBS = (
    "rust-check",
    "rust-test-arm64",
    "rust-audit",
    "rust-msrv",
    "rust-miri",
    "rust-fuzz",
    "ts-check",
    "rn-native",
    "rn-android-emulator",
    "build-wasm",
    "build-node",
    "build-cli",
    "build-taladb",
    "build-taladb-react",
)
JOBS = ("setup", *CODE_JOBS, "bench-tier0", "rust-test-windows", "node-package-check")

# Platforms `setup` must have asked for. A matrix job reports one result for
# all its platforms, so a platform missing from the matrix would not show.
LINUX_MATRIX = {
    "node": {"linux-x64-gnu", "linux-arm64-gnu"},
    "cli": {"taladb-linux-x86_64"},
}
FULL_MATRIX = {
    "node": LINUX_MATRIX["node"] | {"darwin-arm64", "darwin-x64", "win32-x64-msvc"},
    "cli": LINUX_MATRIX["cli"] | {"taladb-macos-aarch64", "taladb-windows-x86_64"},
}
MATRIX_KEY = {"node": "suffix", "cli": "artifact"}


def expected_results(event, ref, code, tier0):
    """The result each job must have. Mirrors the `if:` conditions in ci.yml."""
    windows = event == "workflow_dispatch" or (event == "push" and ref == "refs/heads/main")
    runs = {job: code for job in CODE_JOBS}
    runs["setup"] = True
    runs["bench-tier0"] = tier0
    runs["rust-test-windows"] = windows
    # A dispatch on dev builds Linux only, so there are no five binaries to check.
    runs["node-package-check"] = windows and ref != "refs/heads/dev"
    return {job: "success" if runs[job] else "skipped" for job in JOBS}


def problems(needs, event, ref):
    """Every reason this run does not count as passed. Empty means it passed."""
    found = []
    outputs = needs.get("setup", {}).get("outputs") or {}
    flags = {name: outputs.get(name) for name in ("code", "tier0")}
    for name, value in flags.items():
        if value not in ("true", "false"):
            found.append(f"setup: output `{name}` is {value!r}, not 'true' or 'false'")
        elif value == "false" and event != "pull_request":
            found.append(f"setup: `{name}` is false on {event}, where everything must run")

    # An unusable flag counts as true, so that nothing is excused by it.
    expected = expected_results(event, ref, flags["code"] != "false", flags["tier0"] != "false")
    for job, want in expected.items():
        got = needs.get(job, {}).get("result", "missing")
        if got != want:
            found.append(f"{job}: expected {want}, got {got}")
    for job in sorted(set(needs) - set(JOBS)):
        found.append(f"{job}: not known to ci_gate.py")

    full = event != "pull_request" and ref != "refs/heads/dev"
    for name, platforms in (FULL_MATRIX if full else LINUX_MATRIX).items():
        try:
            asked = {entry[MATRIX_KEY[name]] for entry in json.loads(outputs[name])}
        except (KeyError, TypeError, ValueError):
            asked = set()
        if asked != platforms:
            found.append(
                f"setup: {name} matrix is {sorted(asked)}, expected {sorted(platforms)}"
            )
    return found


def main():
    event, ref = os.environ["EVENT"], os.environ["REF"]
    needs = json.loads(os.environ["NEEDS"])
    for job in JOBS:
        print(f"{needs.get(job, {}).get('result', 'missing'):<10} {job}")
    found = problems(needs, event, ref)
    for problem in found:
        print(f"::error::{problem}")
    if found:
        return 1
    left_out = [job for job in JOBS if needs[job]["result"] == "skipped"]
    if event == "pull_request" or ref == "refs/heads/dev":
        for name, platforms in FULL_MATRIX.items():
            left_out += [f"build-{name} on {p}" for p in sorted(platforms - LINUX_MATRIX[name])]
    if left_out:
        print(f"Passed. Not part of this run, so not validated: {', '.join(left_out)}")
    else:
        print("Passed. Every job ran and succeeded.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
