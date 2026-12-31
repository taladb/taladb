"""Tests for ci_gate.py. Run: python3 .github/scripts/test_ci_gate.py"""

import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile
import textwrap
import unittest

import ci_gate

DEV, MAIN, BRANCH = "refs/heads/dev", "refs/heads/main", "refs/heads/some-branch"
PR = "refs/pull/1/merge"
WORKFLOW = pathlib.Path(__file__).parents[1] / "workflows" / "ci.yml"
REPO = pathlib.Path(__file__).parents[2]


def run(event, ref, code="true", tier0="true", **results):
    """The `needs` of a run that went as it should, with `results` replaced."""
    full = event != "pull_request" and ref != DEV
    matrix = ci_gate.FULL_MATRIX if full else ci_gate.LINUX_MATRIX
    outputs = {"code": code, "tier0": tier0}
    for name, platforms in matrix.items():
        outputs[name] = json.dumps([{ci_gate.MATRIX_KEY[name]: p} for p in sorted(platforms)])
    expected = ci_gate.expected_results(event, ref, code == "true", tier0 == "true")
    needs = {job: {"result": result, "outputs": {}} for job, result in expected.items()}
    needs["setup"]["outputs"] = outputs
    for job, result in results.items():
        needs[job.replace("_", "-")]["result"] = result
    return needs


class Gate(unittest.TestCase):
    def passes(self, needs, event, ref):
        self.assertEqual(ci_gate.problems(needs, event, ref), [])

    def fails(self, needs, event, ref, *mentions):
        found = "\n".join(ci_gate.problems(needs, event, ref))
        self.assertTrue(found, "the gate passed")
        for text in mentions:
            self.assertIn(text, found)

    def test_every_mandatory_job_succeeds(self):
        for event, ref in (
            ("pull_request", PR),
            ("push", DEV),
            ("push", MAIN),
            ("workflow_dispatch", BRANCH),
            ("workflow_dispatch", DEV),
        ):
            with self.subTest(event=event, ref=ref):
                self.passes(run(event, ref), event, ref)

    def test_no_other_result_of_a_mandatory_job_is_accepted(self):
        # `abandoned` is what run 51251228869 reported for a macOS build that
        # never got a runner. The old check passed it.
        bad = ("failure", "cancelled", "timed_out", "abandoned", "skipped", "", "something_new")
        for job in ci_gate.JOBS:
            for result in bad:
                with self.subTest(job=job, result=result):
                    needs = run("workflow_dispatch", BRANCH, **{job: result})
                    self.fails(needs, "workflow_dispatch", BRANCH, f"{job}: expected success")

    def test_missing_job(self):
        for job in ci_gate.JOBS:
            with self.subTest(job=job):
                needs = run("workflow_dispatch", BRANCH)
                del needs[job]
                self.fails(needs, "workflow_dispatch", BRANCH, f"{job}: expected success, got missing")

    def test_job_the_gate_does_not_know(self):
        needs = run("push", MAIN)
        needs["new-job"] = {"result": "success", "outputs": {}}
        self.fails(needs, "push", MAIN, "new-job")

    def test_docs_only_pull_request_skips_builds_and_tests(self):
        needs = run("pull_request", PR, code="false", tier0="false")
        self.assertEqual(sum(j["result"] == "skipped" for j in needs.values()), len(ci_gate.JOBS) - 1)
        self.passes(needs, "pull_request", PR)

    def test_docs_only_pull_request_still_needs_tier0_when_it_was_asked_for(self):
        self.passes(run("pull_request", PR, code="false"), "pull_request", PR)
        self.fails(run("pull_request", PR, code="false", bench_tier0="skipped"), "pull_request", PR, "bench-tier0")

    def test_only_a_pull_request_can_be_docs_only(self):
        needs = run("workflow_dispatch", BRANCH, code="false", tier0="false")
        self.fails(needs, "workflow_dispatch", BRANCH, "`code` is false")

    def test_setup_without_usable_outputs(self):
        for code in ("", None, "False"):
            with self.subTest(code=code):
                needs = run("pull_request", PR, code="false", tier0="false")
                needs["setup"]["outputs"]["code"] = code
                self.fails(needs, "pull_request", PR, "output `code`", "rust-check: expected success")
        needs = run("pull_request", PR, code="false", tier0="false", setup="failure")
        needs["setup"]["outputs"] = {}
        self.fails(needs, "pull_request", PR, "setup: expected success")

    def test_full_dispatch_requires_windows_and_all_binaries(self):
        for job in ("rust-test-windows", "node-package-check"):
            self.fails(run("workflow_dispatch", BRANCH, **{job: "skipped"}), "workflow_dispatch", BRANCH, job)
            self.passes(run("pull_request", PR), "pull_request", PR)

    def test_full_dispatch_requires_every_platform(self):
        for name in ("node", "cli"):
            with self.subTest(matrix=name):
                needs = run("workflow_dispatch", BRANCH)
                entries = json.loads(needs["setup"]["outputs"][name])
                needs["setup"]["outputs"][name] = json.dumps(entries[1:])
                self.fails(needs, "workflow_dispatch", BRANCH, f"{name} matrix")

    def test_which_runs_include_the_windows_and_five_binary_jobs(self):
        for event, ref, windows, binaries in (
            ("pull_request", PR, "skipped", "skipped"),
            ("push", DEV, "skipped", "skipped"),
            ("push", MAIN, "success", "success"),
            ("workflow_dispatch", BRANCH, "success", "success"),
            ("workflow_dispatch", DEV, "success", "skipped"),
        ):
            with self.subTest(event=event, ref=ref):
                want = ci_gate.expected_results(event, ref, True, True)
                self.assertEqual((want["rust-test-windows"], want["node-package-check"]), (windows, binaries))

    def test_exit_code_and_message(self):
        def gate(needs, event, ref):
            env = {**os.environ, "NEEDS": json.dumps(needs), "EVENT": event, "REF": ref}
            done = subprocess.run([sys.executable, ci_gate.__file__], env=env, capture_output=True, text=True)
            return done.returncode, done.stdout

        self.assertEqual(gate(run("push", MAIN), "push", MAIN)[0], 0)
        code, out = gate(run("push", MAIN, build_cli="abandoned"), "push", MAIN)
        self.assertEqual(code, 1)
        self.assertIn("::error::build-cli: expected success, got abandoned", out)
        code, out = gate(run("push", DEV), "push", DEV)
        self.assertEqual(code, 0)
        self.assertIn("build-node on win32-x64-msvc", out)


class Workflow(unittest.TestCase):
    """ci_gate.py repeats what ci.yml says. These fail when the two drift apart."""

    text = WORKFLOW.read_text(encoding="utf-8")
    jobs = dict(re.findall(
        r"^  ([A-Za-z_][\w-]*):[^\n]*\n(.*?)(?=^  [A-Za-z_][\w-]*:|\Z)", text.split("\njobs:\n")[1], re.M | re.S
    ))

    def condition(self, job):
        found = re.search(r"^    if: (.*)$", self.jobs[job], re.M)
        return found and found.group(1)

    def test_gate_covers_every_job(self):
        self.assertEqual(set(self.jobs) - {"ci-pass"}, set(ci_gate.JOBS))
        needs = re.search(r"^    needs:\n((?:      - .*\n)+)", self.jobs["ci-pass"], re.M).group(1)
        self.assertEqual(set(re.findall(r"- (\S+)", needs)), set(ci_gate.JOBS))

    def test_summary_always_runs_the_gate(self):
        # Without always(), a failed job would skip the summary, and GitHub can
        # treat a skipped required check as passed.
        self.assertEqual(self.condition("ci-pass"), "always()")
        for script in ("test_ci_gate.py", "ci_gate.py"):
            self.assertRegex(self.jobs["ci-pass"], rf"(?m)^        run: python3 \.github/scripts/{re.escape(script)}$")
        self.assertNotRegex(self.jobs["ci-pass"], r"continue-on-error|\n        if:")

    def test_no_job_hides_its_own_failure(self):
        for job, body in self.jobs.items():
            self.assertNotRegex(body, r"(?m)^    continue-on-error:", job)

    def test_moved_code_counts_as_a_code_change(self):
        self.assertIn("git diff --no-renames --name-only HEAD^1 HEAD", self.jobs["setup"])

    def test_conditions_are_the_ones_the_gate_expects(self):
        code = "needs.setup.outputs.code == 'true'"
        # No condition of their own: they are skipped with the jobs they need.
        dependents = {"build-wasm", "build-node", "build-cli", "build-taladb", "build-taladb-react"}
        want = {job: None if job in dependents else code for job in ci_gate.CODE_JOBS}
        main_push = "(github.event_name == 'push' && github.ref == 'refs/heads/main')"
        want.update({
            "setup": None,
            "bench-tier0": "needs.setup.outputs.tier0 == 'true'",
            "rust-test-windows": f"github.event_name == 'workflow_dispatch' || {main_push}",
            "node-package-check":
                f"(github.event_name == 'workflow_dispatch' && github.ref != 'refs/heads/dev') || {main_push}",
        })
        self.assertEqual({job: self.condition(job) for job in ci_gate.JOBS}, want)

    def test_matrix_platforms_are_the_ones_the_gate_expects(self):
        for name, key in ci_gate.MATRIX_KEY.items():
            found = [
                {entry[key] for entry in json.loads(value)}
                for value in re.findall(rf"^ +{name}='(\[.*\])'$", self.jobs["setup"], re.M)
            ]
            self.assertEqual(found, [ci_gate.LINUX_MATRIX[name], ci_gate.FULL_MATRIX[name]])

    def test_each_platform_builds_on_its_own_runner(self):
        runners = {
            "linux-x64-gnu": "ubuntu-latest",
            "linux-arm64-gnu": "ubuntu-24.04-arm",
            "darwin-arm64": "macos-latest",
            "darwin-x64": "macos-15-intel",
            "win32-x64-msvc": "windows-latest",
            "taladb-linux-x86_64": "ubuntu-latest",
            "taladb-macos-aarch64": "macos-latest",
            "taladb-windows-x86_64": "windows-latest",
        }
        for name, key in ci_gate.MATRIX_KEY.items():
            for value in re.findall(rf"^ +{name}='(\[.*\])'$", self.jobs["setup"], re.M):
                for entry in json.loads(value):
                    self.assertEqual(entry["os"], runners[entry[key]], entry[key])
            job = self.jobs[f"build-{name}"]
            self.assertIn(f"        include: ${{{{ fromJSON(needs.setup.outputs.{name}) }}}}\n", job)
            self.assertIn("    runs-on: ${{ matrix.os }}\n", job)
        tier0 = (WORKFLOW.parent / "benchmark-tier0.yml").read_text(encoding="utf-8")
        self.assertIn("        os: [ubuntu-latest, ubuntu-24.04-arm]\n", tier0)


class ChangedFiles(unittest.TestCase):
    """Which changes count as code: the `setup` step for pull requests, run in
    a real repository, and the path filter for pushes."""

    ci = WORKFLOW.read_text(encoding="utf-8")
    step = textwrap.dedent(
        re.search(r"- name: Detect code changes\n.*?run: \|\n(.*?)\n\n", ci, re.S).group(1)
    ).replace("${{ github.event_name }}", "pull_request")
    push_filter = re.findall(r'^      - "([^"]+)"', ci[ci.index("  push:"):ci.index("  pull_request:")], re.M)

    def pull_request(self, *changed, base=(), removed=()):
        """The outputs of `setup` for a pull request that writes `changed`."""
        with tempfile.TemporaryDirectory() as tmp:
            repo = pathlib.Path(tmp, "repo")
            env = {
                **{k: v for k, v in os.environ.items() if not k.startswith("GIT_")},
                "GITHUB_OUTPUT": str(pathlib.Path(tmp, "output")),
                "GIT_CONFIG_GLOBAL": os.devnull,
                "GIT_CONFIG_SYSTEM": os.devnull,
            }

            def git(*args):
                identity = ("-c", "user.name=t", "-c", "user.email=t@example.invalid")
                subprocess.run(["git", *identity, *args], cwd=repo, env=env, check=True, capture_output=True)

            def write(paths, text):
                for path in paths:
                    file = repo / path
                    file.parent.mkdir(parents=True, exist_ok=True)
                    file.write_text(text, encoding="utf-8")

            repo.mkdir()
            git("init", "-q")
            write(base, "same content\n")
            git("add", "-A")
            git("commit", "-q", "--allow-empty", "-m", "base")
            for path in removed:
                (repo / path).unlink()
            write(changed, "same content\n")
            git("add", "-A")
            git("commit", "-q", "--allow-empty", "-m", "change")
            subprocess.run(["bash", "-e", "-c", self.step], cwd=repo, env=env, check=True, capture_output=True)
            lines = pathlib.Path(tmp, "output").read_text(encoding="utf-8").split()
            return dict(line.split("=") for line in lines)

    def push_runs(self, *changed):
        """GitHub's rule: a file counts if the last pattern it matches has no `!`."""
        def counts(path):
            result = False
            for pattern in self.push_filter:
                parts = re.split(r"(\*\*|\*)", pattern.lstrip("!"))
                regex = "".join({"**": ".*", "*": "[^/]*"}.get(p, re.escape(p)) for p in parts)
                if re.fullmatch(regex, path):
                    result = not pattern.startswith("!")
            return result
        return any(counts(path) for path in changed)

    def test_files_ci_reads_count_as_code(self):
        for path in (
            "packages/core/README.md",
            "scripts/node-package-smoke.mjs",
            "scripts/check-node-binaries.sh",
        ):
            for changed in ((path,), (path, "docs/guide/web.md")):
                with self.subTest(changed=changed):
                    self.assertEqual(self.pull_request(*changed), {"code": "true", "tier0": "true"})
                    self.assertTrue(self.push_runs(*changed))

    def test_tier0_script_runs_tier0(self):
        path = "scripts/bench-tier0.py"
        self.assertEqual(self.pull_request(path), {"code": "false", "tier0": "true"})
        self.assertTrue(self.push_runs(path))

    def test_documentation_and_tooling_do_not_count_as_code(self):
        for path in (
            "README.md",
            "docs/guide/web.md",
            "docs/public/logo.svg",
            "packages/core/README.md.md",
            "packages/core/docs/README.md",
            "packages/bindings/node/README.md",
            "LICENSE-MIT",
            "scripts/release-preflight.sh",
            "scripts/old/node-package-smoke.mjs",
            ".github/workflows/release.yml",
        ):
            with self.subTest(path=path):
                self.assertEqual(self.pull_request(path), {"code": "false", "tier0": "false"})
                self.assertFalse(self.push_runs(path))

    def test_code_counts_alone_and_next_to_documentation(self):
        for path in ("packages/core/src/lib.rs", "Cargo.lock", ".github/workflows/ci.yml", ".github/scripts/ci_gate.py"):
            for changed in ((path,), ("docs/guide/web.md", path)):
                with self.subTest(changed=changed):
                    self.assertEqual(self.pull_request(*changed), {"code": "true", "tier0": "true"})
                    self.assertTrue(self.push_runs(*changed))

    def test_moving_or_deleting_code_counts_as_code(self):
        code = "packages/core/src/a.rs"
        for changed in (("docs/a.rs",), ()):
            with self.subTest(changed=changed):
                got = self.pull_request(*changed, base=(code,), removed=(code,))
                self.assertEqual(got["code"], "true")

    def test_scripts_and_readmes_ci_reads_are_in_the_lists(self):
        read = set()
        for name in ("ci.yml", "benchmark-tier0.yml"):
            jobs = (WORKFLOW.parent / name).read_text(encoding="utf-8").split("\njobs:\n")[1]
            code = "\n".join(line for line in jobs.splitlines() if not line.lstrip().startswith("#"))
            for parent, script in re.findall(r"([\w${}./-]*)\bscripts/([\w./-]*\.\w+)", code):
                # Those under packages/ and .github/ always count.
                if "packages/" not in parent and ".github/" not in parent:
                    read.add(f"scripts/{script}")
        for source in (REPO / "packages").rglob("src/**/*.rs"):
            if "node_modules" in source.parts:
                continue
            for name in re.findall(r'include_(?:str|bytes)!\(\s*"([^"]+\.md)"', source.read_text(encoding="utf-8")):
                read.add((source.parent / name).resolve().relative_to(REPO.resolve()).as_posix())
        self.assertEqual(read, {
            "packages/core/README.md",
            "scripts/bench-tier0.py",
            "scripts/check-node-binaries.sh",
            "scripts/node-package-smoke.mjs",
        })
        for path in sorted(read):
            with self.subTest(path=path):
                code = "false" if path == "scripts/bench-tier0.py" else "true"
                self.assertEqual(self.pull_request(path), {"code": code, "tier0": "true"})
                self.assertTrue(self.push_runs(path))


if __name__ == "__main__":
    unittest.main()
