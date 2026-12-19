import hashlib
import http.server
import json
import os
from pathlib import Path
import platform
import stat
import subprocess
import tempfile
import threading
import unittest


REPO_ROOT = Path(__file__).resolve().parents[1]
ENVIRA_SH = REPO_ROOT / "envira.sh"


def current_asset() -> str:
    sys_name = platform.system()
    if sys_name == "Linux":
        os_tag = "linux"
    elif sys_name == "Darwin":
        os_tag = "macos"
    else:
        raise unittest.SkipTest(f"unsupported OS: {sys_name}")

    machine = platform.machine()
    if machine in ("x86_64", "amd64"):
        arch = "x86_64"
    elif machine in ("aarch64", "arm64"):
        arch = "aarch64"
    else:
        raise unittest.SkipTest(f"unsupported arch: {machine}")

    return f"envira-{arch}-{os_tag}"


class StaticSite:
    def __init__(self, files: dict[str, bytes]):
        self.files = files
        site_files = self.files

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                name = self.path.lstrip("/")
                data = site_files.get(name)
                if data is None:
                    self.send_response(404)
                    self.end_headers()
                    return
                self.send_response(200)
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def log_message(self, format, *args):
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    def __enter__(self) -> str:
        self.thread.start()
        return f"http://127.0.0.1:{self.port}"

    def __exit__(self, *exc):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)


class TestEnviraSh(unittest.TestCase):
    def _run_installer(
        self,
        base_url: str,
        install_dir: Path,
        tmpdir: Path,
        extra_env: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        env = os.environ.copy()
        env.update(
            {
                "ENVIRA_BASE_URL": base_url,
                "ENVIRA_INSTALL_DIR": str(install_dir),
                "ENVIRA_NO_LAUNCH": "1",
                "TMPDIR": str(tmpdir),
            }
        )
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            ["bash", str(ENVIRA_SH)],
            input="",
            text=True,
            capture_output=True,
            env=env,
            timeout=30,
        )

    def test_version_check_runs_staged_binary_in_install_dir_not_tmpdir(self):
        asset = current_asset()
        with tempfile.TemporaryDirectory() as root_str:
            root = Path(root_str)
            tmpdir = root / "tmp-noexec"
            tmpdir.mkdir()
            install_dir = root / "bin"

            # Reject execution from TMPDIR (simulating a noexec /tmp) and verify
            # the --version check runs from a staged file inside the install dir.
            payload = (
                "#!/bin/sh\n"
                'case "$0" in\n'
                f'  "{tmpdir}"/*) exit 126 ;;\n'
                f'  "{install_dir}"/.envira.*) echo "envira 9.9.9" ;;\n'
                '  *) echo "unexpected exec path: $0" >&2; exit 1 ;;\n'
                "esac\n"
            ).encode()
            sha = f"{hashlib.sha256(payload).hexdigest()}  {asset}\n".encode()

            with StaticSite({asset: payload, f"{asset}.sha256": sha}) as base_url:
                res = self._run_installer(base_url, install_dir, tmpdir)

            self.assertEqual(res.returncode, 0, f"stdout:\n{res.stdout}\nstderr:\n{res.stderr}")
            installed = install_dir / "envira"
            self.assertTrue(installed.is_file())
            self.assertEqual(stat.S_IMODE(installed.stat().st_mode), 0o755)
            self.assertEqual(
                [p.name for p in install_dir.iterdir()],
                ["envira"],
                "no staged temp files may remain in install dir",
            )

    def test_failing_binary_does_not_clobber_existing_install_or_leave_temp(self):
        asset = current_asset()
        with tempfile.TemporaryDirectory() as root_str:
            root = Path(root_str)
            tmpdir = root / "tmp"
            tmpdir.mkdir()
            install_dir = root / "bin"
            install_dir.mkdir()

            existing = install_dir / "envira"
            old_payload = b"#!/bin/sh\necho envira 0.1.0\n"
            existing.write_bytes(old_payload)
            existing.chmod(0o755)

            bad_payload = b"#!/bin/sh\nexit 42\n"
            sha = f"{hashlib.sha256(bad_payload).hexdigest()}  {asset}\n".encode()

            with StaticSite({asset: bad_payload, f"{asset}.sha256": sha}) as base_url:
                res = self._run_installer(base_url, install_dir, tmpdir)

            self.assertNotEqual(res.returncode, 0)
            self.assertIn("does not run on this machine", res.stderr)
            self.assertEqual(existing.read_bytes(), old_payload)
            self.assertEqual(
                [p.name for p in install_dir.iterdir()],
                ["envira"],
                "staged temp file must be cleaned up on failure",
            )

    def test_checksum_mismatch_never_executes_or_installs(self):
        asset = current_asset()
        with tempfile.TemporaryDirectory() as root_str:
            root = Path(root_str)
            tmpdir = root / "tmp"
            tmpdir.mkdir()
            install_dir = root / "bin"
            marker = root / "executed"

            payload = f'#!/bin/sh\ntouch "{marker}"\necho envira 9.9.9\n'.encode()
            wrong_sha = f"{'0' * 64}  {asset}\n".encode()

            with StaticSite({asset: payload, f"{asset}.sha256": wrong_sha}) as base_url:
                res = self._run_installer(base_url, install_dir, tmpdir)

            self.assertNotEqual(res.returncode, 0)
            self.assertIn("checksum mismatch", res.stderr)
            self.assertFalse(marker.exists(), "tampered binary must never be executed")
            self.assertFalse((install_dir / "envira").exists())

    def test_selects_macos_assets_for_intel_and_apple_silicon(self):
        cases = [
            ("x86_64", "envira-x86_64-macos"),
            ("arm64", "envira-aarch64-macos"),
        ]
        for machine, asset in cases:
            with self.subTest(machine=machine, asset=asset):
                with tempfile.TemporaryDirectory() as root_str:
                    root = Path(root_str)
                    tmpdir = root / "tmp"
                    tmpdir.mkdir()
                    install_dir = root / "bin"
                    fakebin = root / "fakebin"
                    fakebin.mkdir()
                    uname = fakebin / "uname"
                    uname.write_text(
                        "#!/bin/sh\n"
                        'case "${1:-}" in\n'
                        "  -s) echo Darwin ;;\n"
                        f"  -m) echo {machine} ;;\n"
                        "  *) echo Darwin ;;\n"
                        "esac\n"
                    )
                    uname.chmod(0o755)

                    payload = b"#!/bin/sh\necho envira 9.9.9\n"
                    sha = f"{hashlib.sha256(payload).hexdigest()}  {asset}\n".encode()
                    path_env = f"{fakebin}:{os.environ['PATH']}"

                    with StaticSite({asset: payload, f"{asset}.sha256": sha}) as base_url:
                        res = self._run_installer(
                            base_url, install_dir, tmpdir, extra_env={"PATH": path_env}
                        )

                    self.assertEqual(
                        res.returncode, 0, f"stdout:\n{res.stdout}\nstderr:\n{res.stderr}"
                    )
                    self.assertEqual(res.stdout, "")
                    self.assertIn(f"Downloading {asset}", res.stderr)
                    self.assertEqual((install_dir / "envira").read_bytes(), payload)

    def test_bootstrap_messages_go_to_stderr_leaving_stdout_for_forwarded_command(self):
        asset = current_asset()
        with tempfile.TemporaryDirectory() as root_str:
            root = Path(root_str)
            tmpdir = root / "tmp"
            tmpdir.mkdir()
            install_dir = root / "bin"

            payload = (
                "#!/bin/sh\n"
                'if [ "${1:-}" = "--version" ]; then\n'
                '  echo "envira 9.9.9"\n'
                "  exit 0\n"
                "fi\n"
                'printf \'{"args":["%s","%s"]}\\n\' "${1:-}" "${2:-}"\n'
            ).encode()
            sha = f"{hashlib.sha256(payload).hexdigest()}  {asset}\n".encode()

            env = os.environ.copy()
            env.pop("ENVIRA_NO_LAUNCH", None)
            with StaticSite({asset: payload, f"{asset}.sha256": sha}) as base_url:
                env.update(
                    {
                        "ENVIRA_BASE_URL": base_url,
                        "ENVIRA_INSTALL_DIR": str(install_dir),
                        "TMPDIR": str(tmpdir),
                    }
                )
                res = subprocess.run(
                    ["bash", str(ENVIRA_SH), "status", "--json"],
                    input="",
                    text=True,
                    capture_output=True,
                    env=env,
                    timeout=30,
                )

            self.assertEqual(res.returncode, 0, f"stdout:\n{res.stdout}\nstderr:\n{res.stderr}")
            self.assertEqual(json.loads(res.stdout), {"args": ["status", "--json"]})
            self.assertIn(f"Downloading {asset}", res.stderr)
            self.assertIn("installed to", res.stderr)
            self.assertIn("Running: envira status --json", res.stderr)
