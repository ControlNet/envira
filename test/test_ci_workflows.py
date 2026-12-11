from pathlib import Path
import unittest


REPO_ROOT = Path(__file__).resolve().parents[1]


class TestCiWorkflows(unittest.TestCase):
    def test_legacy_ci_includes_supported_ubuntu_integration_matrix(self):
        self.assertFalse((REPO_ROOT / ".github" / "workflows" / "lagacy_test.yaml").exists())
        workflow = REPO_ROOT / ".github" / "workflows" / "legacy_test.yaml"
        workflow_text = workflow.read_text()

        self.assertIn("name: Legacy Test", workflow_text)
        self.assertIn("group: legacy-${{ github.ref }}", workflow_text)
        self.assertIn("'.github/workflows/legacy_test.yaml'", workflow_text)
        self.assertNotIn("lagacy", workflow_text.lower())

        ubuntu_versions = ("22.04", "24.04", "26.04")

        for version in ubuntu_versions:
            self.assertIn(f"ubuntu{version}", workflow_text)

            for mode in ("sudo", "user"):
                dockerfile = REPO_ROOT / ".github" / "integration-test" / f"Dockerfile-ubuntu{version}-{mode}"
                self.assertTrue(dockerfile.exists(), f"missing {dockerfile}")
                self.assertIn(f"FROM ubuntu:{version}", dockerfile.read_text())

    def test_legacy_ci_retries_container_run_once_and_keeps_schedule(self):
        workflow_text = (REPO_ROOT / ".github" / "workflows" / "legacy_test.yaml").read_text()

        self.assertIn("schedule:", workflow_text)
        self.assertIn("cron: '17 3 * * 1'", workflow_text)
        self.assertIn("for attempt in 1 2; do", workflow_text)
        self.assertIn('if [ "$attempt" -eq 2 ]; then', workflow_text)

    def test_rust_workflow_checks_advisories_locks_cargo_and_runs_weekly(self):
        workflow_text = (REPO_ROOT / ".github" / "workflows" / "rust.yaml").read_text()

        self.assertIn("'deny.toml'", workflow_text)
        self.assertIn("schedule:", workflow_text)
        self.assertIn("cron:", workflow_text)
        self.assertIn("cargo deny --locked check advisories", workflow_text)
        self.assertNotIn("run: cargo clippy --all-targets", workflow_text)
        self.assertNotIn("run: cargo test\n", workflow_text)
        self.assertIn("run: cargo clippy --locked --all-targets -- -D warnings", workflow_text)
        self.assertIn("run: cargo test --locked", workflow_text)
        self.assertIn("run: cargo build --release --locked", workflow_text)

