from __future__ import annotations

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path


REPO_ROOT = Path(__file__).resolve().parents[1]
RELEASE_DIR = REPO_ROOT / "distribution" / "release"
REQUIRED_COMMANDS = ("cat", "chmod", "cp", "dirname", "mkdir")


@unittest.skipUnless(os.name == "posix", "release install.sh requires a POSIX host")
class ReleaseShellInstallerTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temp_dir = tempfile.TemporaryDirectory(prefix="kelpie-release-installer-")
        self.root = Path(self.temp_dir.name)
        self.bin_dir = self.root / "bin"
        self.bin_dir.mkdir()
        self.package = self.root / "package"
        self.package.mkdir()
        self.home = self.root / "home"
        self.home.mkdir()
        shutil.copy(RELEASE_DIR / "install.sh", self.package / "install.sh")

        for command in REQUIRED_COMMANDS:
            path = shutil.which(command)
            if path is None:
                self.fail(f"test host is missing required command: {command}")
            (self.bin_dir / command).symlink_to(path)
        self._write_executable(
            self.bin_dir / "uname",
            '#!/bin/sh\ncase "$1" in -s) echo Darwin ;; -m) echo arm64 ;; *) exit 1 ;; esac\n',
        )
        self._write_executable(self.bin_dir / "pgrep", "#!/bin/sh\nexit 1\n")
        self._write_executable(self.bin_dir / "xattr", "#!/bin/sh\nexit 0\n")
        # Fake kelpie: logs every call; `integration install` fails for agents
        # listed in FAKE_FAILING_AGENTS.
        self._write_executable(
            self.package / "kelpie",
            """#!/bin/sh
echo "$*" >> "$FAKE_KELPIE_LOG"
if [ "$1" = "integration" ]; then
  case " $FAKE_FAILING_AGENTS " in
    *" $3 "*) echo "install $3 failed" >&2; exit 3 ;;
  esac
fi
exit 0
""",
        )
        self.log = self.root / "calls.log"

    def tearDown(self) -> None:
        self.temp_dir.cleanup()

    def _write_executable(self, path: Path, content: str) -> None:
        path.write_text(content, encoding="utf-8")
        path.chmod(0o755)

    def _run(self, agents: list[str], failing: str) -> subprocess.CompletedProcess[str]:
        env = {
            "HOME": str(self.home),
            "PATH": f"{self.bin_dir}:{self.home / '.local' / 'bin'}",
            "FAKE_KELPIE_LOG": str(self.log),
            "FAKE_FAILING_AGENTS": failing,
        }
        return subprocess.run(
            ["/bin/sh", str(self.package / "install.sh"), *agents],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )

    def _calls(self) -> list[str]:
        return self.log.read_text(encoding="utf-8").splitlines()

    def test_every_agent_is_tried_and_failures_are_reported(self) -> None:
        result = self._run(["claude", "codex", "cursor"], failing="claude cursor")

        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertEqual(
            self._calls(),
            [
                "integration install claude",
                "integration install codex",
                "integration install cursor",
                "--version",
            ],
        )
        self.assertTrue((self.home / ".local" / "bin" / "kelpie").is_file())
        self.assertIn("these agent hooks failed: claude cursor", result.stderr)
        self.assertIn("kelpie integration install claude", result.stderr)
        self.assertIn("kelpie integration install cursor", result.stderr)
        self.assertNotIn("kelpie integration install codex", result.stderr)

    def test_all_hooks_installed_exits_zero(self) -> None:
        result = self._run(["claude", "codex"], failing="")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("failed", result.stderr)
        self.assertEqual(self._calls()[-1], "--version")


class ReleasePowerShellInstallerTests(unittest.TestCase):
    # install.ps1 writes the user's PATH and %LOCALAPPDATA%, so it is checked
    # statically rather than run.
    def test_every_agent_is_tried_and_failures_exit_nonzero(self) -> None:
        script = (RELEASE_DIR / "install.ps1").read_text(encoding="utf-8")
        loop = script[script.index("foreach ($agent in $Integrations)") :]

        self.assertIn("& $exe integration install $agent", loop)
        self.assertIn("if ($LASTEXITCODE -ne 0) { $failed += $agent }", loop)
        self.assertIn("these agent hooks failed: $($failed -join ', ')", loop)
        self.assertIn("kelpie integration install $agent", loop)
        self.assertIn("if ($failed.Count -gt 0)", loop)
        self.assertIn("exit 1", loop[loop.index("if ($failed.Count -gt 0)") :])
        self.assertLess(loop.index("& $exe --version"), loop.index("exit 1"))


if __name__ == "__main__":
    unittest.main()
