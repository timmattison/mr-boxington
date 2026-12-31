#!/usr/bin/env python3
"""Check the runner of each CI job, in jdx/mr-boxington and in a fork.

Only the jdx organization has the Namespace runners. A job that asks for one in
a fork does not fail. It stays in the queue, and the workflow never ends.

arbitre parses the workflow, so run this with the tools of the repository:
    mise exec -- python3 scripts/test-ci-runners.py
"""

import json
import subprocess
import unittest
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = ".github/workflows/ci.yml"
CACHE_ACTION = "namespacelabs/nscloud-cache-action"

UPSTREAM = "jdx"
FORK = "someone-else"

LINUX = "namespace-profile-endev-linux-amd64;overrides.cache-tag=cache"
MACOS = "namespace-profile-endev-macos-arm64;overrides.cache-tag=cache"

# The GitHub-hosted runner that replaces each Namespace runner in a fork.
HOSTED = {LINUX: "ubuntu-latest", MACOS: "macos-latest"}

# The checks that use a Namespace runner upstream, by the name that GitHub shows.
NAMESPACE_JOBS = {
    "lint": LINUX,
    "linux": LINUX,
    "linux-old-glibc": LINUX,
    f"test (macos-latest, {MACOS})": MACOS,
    f"test (ubuntu-latest, {LINUX}, x86_64-unknown-linux-musl)": LINUX,
    "compatibility": LINUX,
    "nightly": LINUX,
    "final": LINUX,
}

# The Namespace jobs that mount no Rust cache. `final` only reads the results of
# the other jobs, and `linux-old-glibc` builds in the container of cross.
UNCACHED_JOBS = {"final", "linux-old-glibc"}


def arbitre(*args: str) -> object:
    """The JSON that arbitre prints for `args`."""
    try:
        result = subprocess.run(
            ["arbitre", *args], cwd=ROOT, capture_output=True, text=True
        )
    except FileNotFoundError:
        raise SystemExit(
            "arbitre is not on PATH. Run `mise install`, and then "
            "`mise exec -- python3 scripts/test-ci-runners.py`."
        ) from None
    if result.returncode != 0:
        raise SystemExit(f"arbitre {' '.join(args)} failed:\n{result.stderr}")
    return json.loads(result.stdout)


def evaluate(expression: str, owner: str, matrix: dict[str, str]) -> object:
    """The value of a GitHub expression for one repository owner and matrix cell.

    `==`, `!=`, parentheses, and strings are the same in Python, and `&&` and
    `||` give the value of an operand, as `and` and `or` do. Any other syntax or
    context raises an error here, thus this check cannot pass by mistake.
    """
    source = expression.strip().removeprefix("${{").removesuffix("}}").strip()
    source = source.replace("&&", " and ").replace("||", " or ")
    contexts = {
        "github": SimpleNamespace(repository_owner=owner),
        "matrix": SimpleNamespace(**matrix),
    }
    return eval(source, {"__builtins__": {}}, contexts)


class CiRunnersTest(unittest.TestCase):
    maxDiff = None

    @classmethod
    def setUpClass(cls) -> None:
        (listed,) = arbitre("run", "--list", "--json", "--no-lint", WORKFLOW)
        (facts,) = arbitre("--export-facts", WORKFLOW)["workflows"]
        steps = {job["id"]: job["steps"] for job in facts["jobs"]}
        cls.cells = [
            (cell["name"], job["runs_on"], cell.get("matrix", {}), steps[job["id"]])
            for job in listed["jobs"]
            for cell in job["cells"]
        ]

    def runners(self, owner: str) -> dict[str, object]:
        """The runner of each job when `owner` owns the repository."""
        return {
            name: evaluate(runs_on, owner, matrix) if "${{" in runs_on else runs_on
            for name, runs_on, matrix, _ in self.cells
        }

    def cached(self, owner: str) -> set[str]:
        """The jobs that run the Namespace cache action for `owner`."""
        return {
            name
            for name, _, matrix, steps in self.cells
            for step in steps
            if step.get("uses", {}).get("repository") == CACHE_ACTION
            and evaluate(step.get("if", "True"), owner, matrix)
        }

    def test_upstream_keeps_its_namespace_runners(self) -> None:
        namespace = {
            name: runner
            for name, runner in self.runners(UPSTREAM).items()
            if "namespace" in runner
        }
        self.assertEqual(namespace, NAMESPACE_JOBS)

    def test_a_fork_runs_each_job_on_a_github_hosted_runner(self) -> None:
        expected = {
            name: HOSTED[runner] if name in NAMESPACE_JOBS else runner
            for name, runner in self.runners(UPSTREAM).items()
        }
        self.assertEqual(self.runners(FORK), expected)

    def test_upstream_mounts_the_namespace_cache_in_each_job_that_builds(self) -> None:
        self.assertEqual(self.cached(UPSTREAM), NAMESPACE_JOBS.keys() - UNCACHED_JOBS)

    def test_a_fork_skips_the_namespace_cache(self) -> None:
        self.assertEqual(self.cached(FORK), set())


if __name__ == "__main__":
    unittest.main()
