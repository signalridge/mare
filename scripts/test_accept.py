"""Exercise acceptance temp routing and residue accounting without running Cargo."""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path


class AcceptanceTempTests(unittest.TestCase):
    def test_target_tmp_and_only_new_residue_fail(self):
        with tempfile.TemporaryDirectory(
            prefix="mare-accept-preexisting-", dir="/tmp"
        ) as old:
            for leak in (False, True):
                with self.subTest(leak=leak), tempfile.TemporaryDirectory() as root:
                    root = Path(root)
                    scripts = root / "scripts"
                    scripts.mkdir()
                    shutil.copyfile(
                        Path(__file__).with_name("accept.sh"), scripts / "accept.sh"
                    )
                    (scripts / "check_test_flags.sh").write_text("exit 0\n")
                    commands = root / "bin"
                    commands.mkdir()
                    for name in ("cargo", "cargo-nextest", "cargo-deny", "stylua"):
                        command = commands / name
                        command.write_text(
                            "#!/bin/sh\n"
                            'printf "%s|%s|%s|%s|%s\\n" "$CARGO_TARGET_DIR" "$TMPDIR" "$TEMP" "$TMP" "$MBX_DISABLE" >> "$LOG"\n'
                            'if [ "$MAKE_LEAK" = 1 ]; then mkdir -p "$RESIDUE"; fi\n'
                        )
                        command.chmod(0o755)
                    # Model the installed shim: acceptance must explicitly disable its
                    # target remapping even if the caller enabled it.
                    shim = root / "home" / ".local" / "share" / "mbx" / "bin" / "cargo"
                    shim.parent.mkdir(parents=True)
                    shim.write_text(
                        "#!/bin/sh\n"
                        '[ "$MBX_DISABLE" = 1 ] || exit 90\n'
                        'exec "$REAL_CARGO" "$@"\n'
                    )
                    shim.chmod(0o755)
                    residue = f"{old}-new"
                    env = dict(
                        os.environ,
                        HOME=str(root / "home"),
                        PATH=f"{commands}:{os.environ['PATH']}",
                        CARGO_TARGET_DIR="build",
                        MBX_DISABLE="0",
                        REAL_CARGO=str(commands / "cargo"),
                        MARE_ACCEPT_MIN_FREE_GB="0",
                        LOG=str(root / "log"),
                        MAKE_LEAK=str(int(leak)),
                        RESIDUE=residue,
                    )
                    try:
                        result = subprocess.run(
                            ["sh", "scripts/accept.sh"],
                            cwd=root,
                            check=False,
                            env=env,
                            capture_output=True,
                            text=True,
                            timeout=10,
                        )
                        self.assertEqual(
                            result.returncode, int(leak), result.stdout + result.stderr
                        )
                        self.assertTrue(Path(old).exists())
                        self.assertEqual(
                            "new /tmp residue:" in result.stdout + result.stderr, leak
                        )
                        for line in (root / "log").read_text().splitlines():
                            target, tmp, windows_temp, windows_tmp, mbx_disable = (
                                line.split("|")
                            )
                            self.assertEqual(target, str(root / "build"))
                            self.assertEqual(tmp, str(root / "build" / "tmp"))
                            self.assertEqual(windows_temp, tmp)
                            self.assertEqual(windows_tmp, tmp)
                            self.assertEqual(mbx_disable, "1")
                        self.assertFalse((root / "target").exists())
                        self.assertFalse(
                            list((root / "build" / "tmp").glob("mare-accept.*"))
                        )
                    finally:
                        shutil.rmtree(residue, ignore_errors=True)


if __name__ == "__main__":
    unittest.main()
