"""Exercise acceptance temp routing and residue accounting without running Cargo."""

import os
import shutil
import socket
import subprocess
import tempfile
import unittest
from pathlib import Path


class AcceptanceTempTests(unittest.TestCase):
    def test_short_disk_tmp_and_only_new_residue_fail(self):
        with tempfile.TemporaryDirectory(
            prefix="mare-accept-preexisting-", dir="/tmp"
        ) as old:
            for leak in ("none", "legacy", "hidden", "askpass", "symlink"):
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
                    for name in (
                        "cargo",
                        "cargo-nextest",
                        "cargo-deny",
                        "stylua",
                        "python3",
                    ):
                        command = commands / name
                        command.write_text(
                            "#!/bin/sh\n"
                            'printf "%s\\n" "$*" >> "$COMMAND_LOG"\n'
                            'printf "%s|%s|%s|%s|%s\\n" "$CARGO_TARGET_DIR" "$TMPDIR" "$TEMP" "$TMP" "$MBX_DISABLE" >> "$LOG"\n'
                            'case "$MAKE_LEAK" in legacy) mkdir -p "$RESIDUE";; hidden) mkdir -p "$TMPDIR/.tmp-leak";; askpass) mkdir -p "$TMPDIR/mare-askpass-leak";; symlink) ln -sf missing "$TMPDIR/dangling";; esac\n'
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
                    target_relative = "build/" + "/".join(["long-target-component"] * 6)
                    residue = f"{old}-new"
                    env = dict(
                        os.environ,
                        HOME=str(root / "home"),
                        PATH=f"{commands}:{os.environ['PATH']}",
                        CARGO_TARGET_DIR=target_relative,
                        MBX_DISABLE="0",
                        REAL_CARGO=str(commands / "cargo"),
                        MARE_ACCEPT_MIN_FREE_GB="0",
                        LOG=str(root / "log"),
                        COMMAND_LOG=str(root / "commands"),
                        MAKE_LEAK=leak,
                        RESIDUE=residue,
                    )
                    temp_root = root / "home" / "mare-tmp"
                    sibling = temp_root / "parallel-owned"
                    sibling.mkdir(parents=True)
                    (sibling / ".tmp-old").touch()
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
                            result.returncode,
                            int(leak != "none"),
                            result.stdout + result.stderr,
                        )
                        self.assertTrue(Path(old).exists())
                        self.assertTrue((sibling / ".tmp-old").exists())
                        self.assertEqual(
                            "owned temporary residue:" in result.stdout + result.stderr,
                            leak in ("hidden", "askpass", "symlink"),
                        )
                        self.assertIn("acceptance selftests", result.stdout)
                        self.assertIn("PTY cleanup selftests", result.stdout)
                        invocations = (root / "commands").read_text().splitlines()
                        self.assertIn("scripts/test_accept.py", invocations)
                        self.assertIn(
                            "crates/mare-cli/tests/test_pty_cleanup.py", invocations
                        )
                        self.assertEqual(
                            "new /tmp residue:" in result.stdout + result.stderr,
                            leak == "legacy",
                        )
                        for line in (root / "log").read_text().splitlines():
                            target, tmp, windows_temp, windows_tmp, mbx_disable = (
                                line.split("|")
                            )
                            self.assertEqual(target, str(root / target_relative))
                            self.assertGreater(len(os.fsencode(target)), 108)
                            self.assertEqual(Path(tmp).parent, temp_root)
                            self.assertEqual(len(Path(tmp).name), 6)
                            self.assertFalse(Path(tmp).exists())
                            self.assertEqual(windows_temp, tmp)
                            self.assertEqual(windows_tmp, tmp)
                            self.assertEqual(mbx_disable, "1")
                        temp_root = root / "home" / "mare-tmp"
                        # Include a representative fixture suffix within Linux's sockaddr_un
                        # budget, even when Cargo's own target path is already over it.
                        socket_path = Path(tmp) / "mare-peer-01234567" / "peer.sock"
                        self.assertLess(len(os.fsencode(socket_path)), 108)
                        if hasattr(socket, "AF_UNIX"):
                            socket_path.parent.mkdir(parents=True)
                            try:
                                with socket.socket(socket.AF_UNIX) as peer:
                                    peer.bind(str(socket_path))
                            finally:
                                shutil.rmtree(Path(tmp))
                        self.assertFalse((root / "target").exists())
                        self.assertFalse((root / target_relative / "tmp").exists())
                        self.assertFalse(list(temp_root.glob("mare-accept.*")))
                    finally:
                        shutil.rmtree(residue, ignore_errors=True)


if __name__ == "__main__":
    unittest.main()
