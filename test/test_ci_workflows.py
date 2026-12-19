from pathlib import Path
import re
import unittest


REPO_ROOT = Path(__file__).resolve().parents[1]


def job_if_expression(workflow_text: str, job_name: str) -> str:
    m = re.search(
        rf"^  {re.escape(job_name)}:\n((?:    .*\n|\n)*)",
        workflow_text,
        flags=re.MULTILINE,
    )
    if not m:
        raise AssertionError(f"job {job_name!r} not found")
    for line in m.group(1).splitlines():
        if line.startswith("    if:"):
            return line.split(":", 1)[1].strip()
    raise AssertionError(f"job {job_name!r} has no if condition")


class TestCiWorkflows(unittest.TestCase):
    def test_legacy_ci_includes_supported_ubuntu_integration_matrix(self):
        workflow = REPO_ROOT / ".github" / "workflows" / "legacy_test.yaml"
        workflow_text = workflow.read_text()

        ubuntu_versions = ("22.04", "24.04", "26.04")

        for version in ubuntu_versions:
            self.assertIn(f"ubuntu{version}", workflow_text)

            for mode in ("sudo", "user"):
                dockerfile = REPO_ROOT / ".github" / "integration-test" / f"Dockerfile-ubuntu{version}-{mode}"
                self.assertTrue(dockerfile.exists(), f"missing {dockerfile}")
                self.assertIn(f"FROM ubuntu:{version}", dockerfile.read_text())

    def test_release_and_verify_crate_require_tag_push(self):
        workflow = REPO_ROOT / ".github" / "workflows" / "release.yaml"
        workflow_text = workflow.read_text()

        for job in ("release", "verify-crate"):
            cond = job_if_expression(workflow_text, job)
            self.assertIn("github.event_name == 'push'", cond, f"{job}: {cond}")
            self.assertIn("startsWith(github.ref, 'refs/tags/v')", cond, f"{job}: {cond}")
