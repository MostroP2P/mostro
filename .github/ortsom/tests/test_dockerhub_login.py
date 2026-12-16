"""Every Ortsom job that pulls images from Docker Hub logs in first, with the
read-only pull token (#1186).

Anonymous pulls from GitHub's shared runner IPs were refused (429, then
401) and the verdict reported a pull request that compiles as one that does
not. The publishing token (`DOCKERHUB_TOKEN`) must never reach these jobs:
`ortsom-pr.yml` builds the pull request's code.

    python3 -m unittest discover -s .github/ortsom/tests
"""

import re
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[3]
WORKFLOWS = REPO_ROOT / ".github" / "workflows"
GATE_WORKFLOWS = ("ortsom-pr.yml", "ortsom-pr-run.yml", "ortsom-baseline.yml")

# A pull from Docker Hub: building the daemon image (its frontend and base
# images) or starting Ortsom's regtest stack (its compose images).
PULLS = re.compile(r"^\s*(docker build\b|\$ORTSOM stack up\b)")


def jobs(path):
    """{job id: [step text, ...]} of a workflow, by indentation: jobs at two
    spaces under `jobs:`, steps as `- ` items at six."""
    lines = path.read_text().splitlines()
    start = lines.index("jobs:")
    found = {}
    job = None
    for line in lines[start + 1:]:
        if re.fullmatch(r"  [A-Za-z0-9_-]+:\s*", line):
            job = line.strip().rstrip(":")
            found[job] = []
        elif job is not None and line.startswith("      - "):
            found[job].append(line + "\n")
        elif job is not None and found[job]:
            found[job][-1] += line + "\n"
    return found


def pulls(step):
    return any(PULLS.match(line) for line in step.splitlines()
               if not line.strip().startswith("#"))


def is_login(step):
    return "uses: docker/login-action@" in step


class DockerHubLogin(unittest.TestCase):
    def test_every_job_that_pulls_logs_in_first(self):
        checked = 0
        for name in GATE_WORKFLOWS:
            for job, steps in jobs(WORKFLOWS / name).items():
                first_pull = next((i for i, s in enumerate(steps) if pulls(s)), None)
                if first_pull is None:
                    continue
                checked += 1
                with self.subTest(workflow=name, job=job):
                    logins = [i for i, s in enumerate(steps) if is_login(s)]
                    self.assertTrue(logins, "no docker/login-action step")
                    self.assertLess(logins[0], first_pull,
                                    "the login comes after the first pull")
        # The build in ortsom-pr.yml, the suite in ortsom-pr-run.yml, and the
        # baseline that builds and runs in one job.
        self.assertGreaterEqual(checked, 3)

    def test_the_login_uses_the_read_only_token_and_skips_without_it(self):
        for name in GATE_WORKFLOWS:
            for job, steps in jobs(WORKFLOWS / name).items():
                for step in filter(is_login, steps):
                    with self.subTest(workflow=name, job=job):
                        self.assertIn("secrets.DOCKERHUB_PULL_USERNAME", step)
                        self.assertIn("secrets.DOCKERHUB_PULL_TOKEN", step)
                        # Without the secret (before it is set, and fork
                        # pull requests on `pull_request`) the login is
                        # skipped and the pulls stay anonymous.
                        self.assertRegex(step, r"\n\s+if: ")
                        # A refused login falls back to anonymous pulls, as
                        # before: failing the job would leave the pull
                        # request with no verdict at all.
                        self.assertRegex(step, r"\n\s+continue-on-error: true\n")

    def test_the_suite_never_logs_in_for_a_fork(self):
        # The suite runs on workflow_run and gets the secrets even for an
        # approved fork, whose image it runs: forks pull anonymously.
        steps = jobs(WORKFLOWS / "ortsom-pr-run.yml")["suite"]
        logins = [s for s in steps if is_login(s)]
        self.assertTrue(logins)
        for step in logins:
            self.assertIn("needs.resolve.outputs.fork != 'true'", step)

    def test_the_publishing_token_never_reaches_the_gate(self):
        for name in GATE_WORKFLOWS:
            with self.subTest(workflow=name):
                text = (WORKFLOWS / name).read_text()
                self.assertNotRegex(text, r"secrets\.DOCKERHUB_(TOKEN|USERNAME)\b")


if __name__ == "__main__":
    unittest.main()
