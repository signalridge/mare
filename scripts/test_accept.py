"""Exercise acceptance temp routing and residue accounting without running Cargo."""

import concurrent.futures
import contextlib
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

WINDOWS = os.name == "nt"


def shell_path(path):
    if WINDOWS:
        return subprocess.check_output(["cygpath", "-u", str(path)], text=True).strip()
    return str(path)


def native_path(path):
    if WINDOWS:
        path = subprocess.check_output(["cygpath", "-w", str(path)], text=True).strip()
    return Path(path)


class AcceptanceTempTests(unittest.TestCase):
    @staticmethod
    @contextlib.contextmanager
    def _registered_tempdir(prefix=None, dir=None):
        with tempfile.TemporaryDirectory(prefix=prefix, dir=dir) as path:
            reg_file = os.environ.get("MARE_ACCEPT_TEST_TEMP_REGISTRY")
            if reg_file:
                with Path(reg_file).open("a", encoding="utf-8") as fh:
                    fh.write(f"{Path(path).resolve()}\n")
            yield path

    def test_temporary_root_below_git_marker_is_rejected_before_steps(self):
        with self._registered_tempdir(prefix="accept-git-root-") as tmp:
            root = Path(tmp)
            parent = root / "parent"
            temp_root = parent / "tmp"
            temp_root.mkdir(parents=True)
            (parent / ".git").write_text("gitdir: elsewhere\n", encoding="utf-8")
            env = dict(
                os.environ,
                HOME=shell_path(root / "home"),
                CARGO_TARGET_DIR=shell_path(root / "target"),
                MARE_ACCEPT_TMPDIR=shell_path(temp_root),
                MARE_ACCEPT_MIN_FREE_GB="0",
            )
            result = subprocess.run(
                ["sh", shell_path(Path(__file__).with_name("accept.sh")), "--no-git", "--steps", "temporary-file cleanup"],
                cwd=root, env=env, capture_output=True, text=True, check=False, timeout=10,
            )
            self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
            self.assertIn(".git at or above temporary root", result.stderr)
            self.assertFalse((root / "home" / ".cache" / "mare-dev" / "acceptance").exists())

    def test_invalid_explicit_temporary_roots_are_rejected(self):
        with self._registered_tempdir(prefix="accept-invalid-root-") as tmp:
            root = Path(tmp)
            for value, message in (("", "empty"), ("relative", "absolute"),
                                   (shell_path(root / "missing"), "writable directory"),
                                   ("/dev", "temporary root")):
                with self.subTest(value=value):
                    env = dict(
                        os.environ, HOME=shell_path(root / "home"),
                        CARGO_TARGET_DIR=shell_path(root / "target"), MARE_ACCEPT_TMPDIR=value,
                        MARE_ACCEPT_MIN_FREE_GB="0",
                    )
                    result = subprocess.run(
                        ["sh", shell_path(Path(__file__).with_name("accept.sh")), "--no-git", "--steps", "temporary-file cleanup"],
                        cwd=root, env=env, capture_output=True, text=True, check=False, timeout=10,
                    )
                    self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                    self.assertIn(message, result.stderr)
                    self.assertFalse((root / "home" / ".cache" / "mare-dev" / "acceptance").exists())

    def test_git_directory_and_symlinked_ancestors_are_rejected(self):
        with self._registered_tempdir(prefix="accept-git-variants-") as tmp:
            root = Path(tmp)
            variants = ("directory",) if WINDOWS else ("directory", "dangling", "physical")
            for variant in variants:
                with self.subTest(variant=variant):
                    parent = root / variant
                    target = parent / "tmp"
                    target.mkdir(parents=True)
                    marker = parent / ".git"
                    if variant == "dangling":
                        marker.symlink_to(parent / "missing")
                    else:
                        marker.mkdir()
                    selected = target
                    if variant == "physical":
                        selected = root / "indirect"
                        selected.symlink_to(target, target_is_directory=True)
                    env = dict(
                        os.environ, HOME=shell_path(root / "home"),
                        CARGO_TARGET_DIR=shell_path(root / "target"), MARE_ACCEPT_TMPDIR=shell_path(selected),
                        MARE_ACCEPT_MIN_FREE_GB="0",
                    )
                    result = subprocess.run(
                        ["sh", shell_path(Path(__file__).with_name("accept.sh")), "--no-git", "--steps", "temporary-file cleanup"],
                        cwd=root, env=env, capture_output=True, text=True, check=False, timeout=10,
                    )
                    self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                    self.assertIn(".git at or above temporary root", result.stderr)
                    self.assertIn(shell_path(marker), result.stderr)

    def test_explicit_temp_root_takes_precedence_and_inherited_root_is_used(self):
        with self._registered_tempdir(prefix="accept-root-choice-") as tmp:
            root = Path(tmp)
            explicit, inherited, commands = (root / "explicit", root / "inherited", root / "bin")
            for directory in (explicit, inherited, commands):
                directory.mkdir()
            (explicit / "sibling").mkdir()
            (inherited / "sibling").mkdir()
            cargo = commands / "cargo"
            cargo.write_text('#!/bin/sh\nprintf "%s|%s|%s\\n" "$TMPDIR" "$TEMP" "$TMP" >> "$LOG"\n')
            cargo.chmod(0o755)
            cases = [("explicit", explicit), ("inherited", inherited)]
            if sys.platform.startswith("linux"):
                cases.append(("default", Path("/mnt/riku-tmp")))
            for route, expected in cases:
                with self.subTest(route=route):
                    log = root / "log"
                    log.unlink(missing_ok=True)
                    env = dict(
                        os.environ, HOME=shell_path(root / "home"),
                        PATH=os.pathsep.join((str(commands), os.environ["PATH"])),
                        CARGO_TARGET_DIR=shell_path(root / "target"), TMPDIR=shell_path(inherited),
                        LOG=shell_path(log), MARE_ACCEPT_MIN_FREE_GB="0",
                    )
                    if route == "explicit": env["MARE_ACCEPT_TMPDIR"] = shell_path(explicit)
                    else: env.pop("MARE_ACCEPT_TMPDIR", None)
                    default_reject = None
                    if route == "default":
                        for key in ("TMPDIR", "TEMP", "TMP"): env.pop(key, None)
                        if not (expected.is_dir() and os.access(expected, os.W_OK)):
                            default_reject = "not a writable directory"
                        else:
                            resolved = expected.resolve()
                            if any(os.path.lexists(p / ".git") for p in (resolved, *resolved.parents)):
                                default_reject = ".git at or above temporary root"
                            elif subprocess.check_output(["stat", "-f", "-c", "%T", str(resolved)], text=True).strip() != "tmpfs":
                                default_reject = "temporary root is not tmpfs"
                    result = subprocess.run(
                        ["sh", shell_path(Path(__file__).with_name("accept.sh")), "--no-git", "--steps", "cargo fmt --check"],
                        cwd=root, env=env, capture_output=True, text=True, check=False, timeout=10,
                    )
                    if default_reject is not None:
                        self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                        self.assertIn(default_reject, result.stderr)
                        continue
                    self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
                    test_tmp, temp, tmp_env = log.read_text().strip().split("|")
                    self.assertEqual(native_path(test_tmp).parent.resolve(), expected.resolve())
                    self.assertEqual((temp, tmp_env), (test_tmp, test_tmp))
                    self.assertFalse(native_path(test_tmp).exists())
                    if route != "default": self.assertEqual(sorted(path.name for path in expected.iterdir()), ["sibling"])

    def test_short_disk_tmp_and_only_new_residue_fail(self):
        with (
            self._registered_tempdir(prefix="mare-accept-legacy-") as legacy_tmp,
            tempfile.TemporaryDirectory(
                prefix="mare-accept-preexisting-", dir=legacy_tmp
            ) as old,
        ):
            # "nobinary": cargo reports no mare executable, so the required docs check cannot
            # run, and the stale debug/mare in the shared target directory must not stand in;
            # "triple": CARGO_BUILD_TARGET puts the binary under a target-triple directory
            leaks = ("none", "legacy", "hidden", "askpass", "nobinary", "triple")
            # Creating real dangling symlinks requires optional Windows privileges.
            if not WINDOWS:
                leaks += ("symlink",)
            for leak in leaks:
                with self.subTest(leak=leak), self._registered_tempdir() as root:
                    root = Path(root)
                    scripts = root / "scripts"
                    scripts.mkdir()
                    shutil.copyfile(
                        Path(__file__).with_name("accept.sh"), scripts / "accept.sh"
                    )
                    shutil.copyfile(
                        Path(__file__).with_name("check_new_sleeps.py"),
                        scripts / "check_new_sleeps.py",
                    )
                    (scripts / "check_test_flags.sh").write_text("exit 0\n")
                    (scripts / "check_no_js_in_tests.sh").write_text("exit 0\n")
                    (scripts / "check_python.py").write_text("import sys; sys.exit(0)\n")
                    for py_stub in (
                        "check_seams.py", "check_projection_boundaries.py",
                        "check_file_size.py",
                        "check_spec_rules.py",
                        "check_m8_concurrency.py",
                    ):
                        (scripts / py_stub).write_text("import sys; sys.exit(0)\n")
                    commands = root / "bin"
                    commands.mkdir()
                    for name in (
                        "cargo",
                        "cargo-nextest",
                        "cargo-deny",
                        "stylua",
                        "lua-language-server",
                        "ast-grep",
                        "lua",
                        "python3",
                    ):
                        command = commands / name
                        command.write_text(
                            "#!/bin/sh\n"
                            'printf "%s\\n" "$*" >> "$COMMAND_LOG"\n'
                            'case "$*" in *--doc*) echo "test result: ok. 3 passed; 0 failed; 1 ignored; 0 measured";; esac\n'
                            # the build reports where the binary went, as real cargo does (accept.sh made the target absolute)
                            'case "$1 $MAKE_LEAK" in "build nobinary") ;; build*) printf \'{"reason":"compiler-artifact","target":{"kind":["bin"],"crate_types":["bin"],"name":"mare"},"executable":"%s"}\\n\' "$CARGO_TARGET_DIR/${CARGO_BUILD_TARGET:+$CARGO_BUILD_TARGET/}debug/mare";; esac\n'
                            'case "$*" in *"--profile gate"*) printf "%s\\n" "${MARE_TEST_EXPECT_BACKEND-unset}" >> "$BACKEND_LOG";; esac\n'
                            'printf "%s|%s|%s|%s|%s|%s\\n" "$CARGO_TARGET_DIR" "$TMPDIR" "$TEMP" "$TMP" "$MBX_DISABLE" "$MARE_TMPDIR" >> "$LOG"\n'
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
                        HOME=shell_path(root / "home"),
                        PATH=os.pathsep.join((str(commands), os.environ["PATH"])),
                        CARGO_TARGET_DIR=target_relative,
                        MARE_TMPDIR=shell_path(root / "outside-acceptance"),
                        MBX_DISABLE="0",
                        REAL_CARGO=shell_path(commands / "cargo"),
                        MARE_ACCEPT_MIN_FREE_GB="0",
                        LOG=shell_path(root / "log"),
                        COMMAND_LOG=shell_path(root / "commands"),
                        BACKEND_LOG=shell_path(root / "backend-log"),
                        MARE_TEST_EXPECT_BACKEND="inherited-value",
                        MAKE_LEAK=leak,
                        RESIDUE=shell_path(residue),
                    )
                    env.pop("MARE_EVIDENCE_BASE", None)
                    env.pop("MARE_UI_RATCHET_BASE", None)
                    if leak == "triple":
                        env["CARGO_BUILD_TARGET"] = "x86_64-unknown-linux-gnu"
                    # a binary at the guessable debug/mare in every case, stale for "triple"
                    # and "nobinary"; the triple-directory binary only where cargo puts one
                    built = [root / target_relative / "debug" / "mare"]
                    if leak == "triple":
                        built.append(root / target_relative / env["CARGO_BUILD_TARGET"] / "debug" / "mare")
                    for binary in built:
                        binary.parent.mkdir(parents=True, exist_ok=True)
                        binary.write_text("#!/bin/sh\nexit 0\n")
                        binary.chmod(0o755)
                    expected_bin = shell_path(built[-1].resolve())
                    temp_root = root / "accept-tmp"
                    sibling = temp_root / "parallel-owned"
                    sibling.mkdir(parents=True)
                    env["MARE_ACCEPT_TMPDIR"] = shell_path(temp_root)
                    (sibling / ".tmp-old").touch()
                    try:
                        result = subprocess.run(
                            [
                                "sh",
                                "scripts/accept.sh",
                                "--allow-no-git",
                                "--selftest-legacy-tmp-dir",
                                shell_path(legacy_tmp),
                            ],
                            cwd=root,
                            check=False,
                            env=env,
                            capture_output=True,
                            text=True,
                            timeout=10,
                        )
                        self.assertEqual(
                            result.returncode,
                            int(leak not in ("none", "triple")),
                            result.stdout + result.stderr,
                        )
                        if leak == "none":
                            self.assertIn(": PARTIAL", result.stdout)
                            self.assertNotIn(": PASS", result.stdout)
                            backend = "windows-acl" if WINDOWS else ("seatbelt" if sys.platform == "darwin" else "bwrap")
                            with self.subTest(sandbox="expected"):
                                self.assertIn(f"- sandbox: expected {backend}", result.stdout)
                                self.assertEqual((root / "backend-log").read_text().splitlines(), [backend])
                        self.assertTrue(Path(old).exists())
                        self.assertTrue((sibling / ".tmp-old").exists())
                        self.assertEqual(
                            "owned temporary residue:" in result.stdout + result.stderr,
                            leak in ("hidden", "askpass", "symlink"),
                        )
                        self.assertIn("acceptance selftests", result.stdout)
                        self.assertIn("test home selftests", result.stdout)
                        self.assertIn("gen_docs selftests", result.stdout)
                        # doctest totals come from the doctest step, not a later one
                        self.assertIn("- doctests: 3 passed, 0 failed, 1 ignored", result.stdout)
                        self.assertEqual(
                            "| generated docs current | FAIL (cargo reported no mare executable)" in result.stdout,
                            leak == "nobinary",
                            result.stdout,
                        )
                        self.assertIn("commit evidence selftest", result.stdout)
                        self.assertIn("commit evidence", result.stdout)
                        self.assertIn("ui ratchet selftest", result.stdout)
                        self.assertIn("| ui ratchet lint | n/a (no .git (--allow-no-git)) |", result.stdout)
                        self.assertIn("m8 concurrency selftest", result.stdout)
                        self.assertIn("m8 concurrency", result.stdout)
                        self.assertIn("pending snapshots", result.stdout)
                        self.assertIn("(standard):", result.stdout)
                        invocations = (root / "commands").read_text().splitlines()
                        self.assertIn("scripts/test_accept.py", invocations)
                        self.assertIn("scripts/test_nextest_test_home.py", invocations)
                        self.assertIn("scripts/test_gen_docs.py", invocations)
                        # the docs check runs with the binary cargo built, never a stale guess
                        docs = [i for i in invocations if i.startswith("scripts/gen_docs.py")]
                        self.assertEqual(
                            docs,
                            [] if leak == "nobinary" else [f"scripts/gen_docs.py --mare {expected_bin} --check"],
                        )
                        self.assertIn(
                            "scripts/check_commit_evidence.py --self-test", invocations
                        )
                        self.assertIn("scripts/check_commit_evidence.py", invocations)
                        self.assertIn(
                            "scripts/check_ui_ratchet.py --self-test", invocations
                        )
                        self.assertNotIn("scripts/check_ui_ratchet.py", invocations)
                        self.assertIn(
                            "scripts/check_m8_concurrency.py --self-test", invocations
                        )
                        self.assertIn("scripts/check_m8_concurrency.py", invocations)
                        if WINDOWS:
                            self.assertNotIn(
                                "scripts/check_core_literals.py --self-test", invocations
                            )
                            self.assertNotIn(
                                "scripts/check_core_literals.py", invocations
                            )
                        else:
                            self.assertIn("core service literals selftest", result.stdout)
                            self.assertIn("core service literals", result.stdout)
                            self.assertIn(
                                "scripts/check_core_literals.py --self-test", invocations
                            )
                            self.assertIn(
                                "scripts/check_core_literals.py", invocations
                            )
                        self.assertEqual(
                            f"new {shell_path(legacy_tmp)} residue:"
                            in result.stdout + result.stderr,
                            leak == "legacy",
                        )
                        for line in (root / "log").read_text().splitlines():
                            target, tmp, windows_temp, windows_tmp, mbx_disable, mare_tmp = (
                                line.split("|")
                            )
                            self.assertEqual(
                                native_path(target), root / target_relative
                            )
                            self.assertGreater(len(os.fsencode(target)), 108)
                            self.assertEqual(native_path(tmp).parent, temp_root)
                            self.assertEqual(len(native_path(tmp).name), 6)
                            self.assertFalse(native_path(tmp).exists())
                            self.assertEqual(windows_temp, tmp)
                            self.assertEqual(windows_tmp, tmp)
                            self.assertEqual(mare_tmp, tmp)
                            self.assertEqual(mbx_disable, "1")
                        # Include a representative fixture suffix within Linux's sockaddr_un
                        # budget, even when Cargo's own target path is already over it.
                        socket_path = (
                            native_path(tmp) / "mare-peer-01234567" / "peer.sock"
                        )
                        if not WINDOWS and hasattr(socket, "AF_UNIX"):
                            self.assertLess(len(os.fsencode(socket_path)), 108)
                            socket_path.parent.mkdir(parents=True)
                            try:
                                with socket.socket(socket.AF_UNIX) as peer:
                                    peer.bind(str(socket_path))
                            finally:
                                shutil.rmtree(native_path(tmp))
                        self.assertFalse((root / "target").exists())
                        self.assertFalse((root / target_relative / "tmp").exists())
                        self.assertFalse(list(temp_root.glob("mare-accept.*")))
                        if leak == "none":
                            degraded = subprocess.run(
                                ["sh", "scripts/accept.sh", "--allow-no-git", "--sandbox-degraded",
                                 "--selftest-legacy-tmp-dir", shell_path(legacy_tmp)],
                                cwd=root, check=False, env=env, capture_output=True, text=True, timeout=10,
                            )
                            with self.subTest(sandbox="degraded"):
                                self.assertEqual(degraded.returncode, 0, degraded.stdout + degraded.stderr)
                                self.assertIn(": PARTIAL", degraded.stdout)
                                self.assertIn(
                                    "- sandbox: degraded — no expected backend, skips allowed (not a complete acceptance)",
                                    degraded.stdout,
                                )
                                self.assertEqual((root / "backend-log").read_text().splitlines(), [backend, "unset"])
                    finally:
                        shutil.rmtree(residue, ignore_errors=True)

    def test_legacy_tmp_dir_env_var_is_rejected(self):
        accept_sh = Path(__file__).with_name("accept.sh")
        for value in ("/tmp/fake", ""):
            with self.subTest(value=value):
                env = dict(os.environ, MARE_ACCEPT_LEGACY_TMP_DIR=value)
                result = subprocess.run(
                    ["sh", str(accept_sh), "--help"],
                    check=False,
                    env=env,
                    capture_output=True,
                    text=True,
                    timeout=10,
                )
                self.assertEqual(result.returncode, 2, result.stdout + result.stderr)
                self.assertIn(
                    "MARE_ACCEPT_LEGACY_TMP_DIR env var is not permitted",
                    result.stderr,
                )

        bad_flag = subprocess.run(
            ["sh", str(accept_sh), "--selftest-legacy-tmp-dir", ""],
            check=False,
            capture_output=True,
            text=True,
            timeout=10,
        )
        self.assertEqual(bad_flag.returncode, 2, bad_flag.stdout + bad_flag.stderr)

    def test_multi_commit_branch_reports_without_blocking_when_earlier_commit_lacks_evidence(self):
        # Scenario adapted from dsh scripts/change-scope.spec.ts:100-119,129-143
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            subprocess.run(["git", "init", "-q", "-b", "main"], cwd=root, check=True)
            subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=root, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=root, check=True)
            subprocess.run(["git", "config", "commit.gpgsign", "false"], cwd=root, check=True)

            scripts = root / "scripts"
            scripts.mkdir()
            shutil.copyfile(Path(__file__).with_name("accept.sh"), scripts / "accept.sh")
            shutil.copyfile(
                Path(__file__).with_name("check_commit_evidence.py"),
                scripts / "check_commit_evidence.py",
            )
            (scripts / "check_test_flags.sh").write_text("exit 0\n")
            (scripts / "check_no_js_in_tests.sh").write_text("exit 0\n")
            (scripts / "check_python.py").write_text("import sys; sys.exit(0)\n")
            (root / "README.md").write_text("init\n")
            subprocess.run(["git", "add", "."], cwd=root, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "docs: init\n\nTests: docs only\n"],
                cwd=root,
                check=True,
            )

            commands = root / "bin"
            commands.mkdir()
            # every tool accept.sh requires (M11-R1/R2 REQUIRED_TOOLS_COMMON + _UNIX); python3 is wrapped below
            for name in ("cargo-nextest", "cargo-deny", "stylua", "lua-language-server", "ast-grep", "lua"):
                cmd = commands / name
                cmd.write_text("#!/bin/sh\nexit 0\n")
                cmd.chmod(0o755)
            # cargo reports the built mare binary as real cargo does, so the generated-docs step
            # (API3) has a binary to run and only the evidence step is under test here
            cargo = commands / "cargo"
            cargo.write_text(
                "#!/bin/sh\n"
                'case "$1" in build*) b="$CARGO_TARGET_DIR/debug/mare"; mkdir -p "${b%/*}"; '
                'printf "#!/bin/sh\\nexit 0\\n" >"$b"; chmod +x "$b"; '
                'printf \'{"reason":"compiler-artifact","target":{"kind":["bin"],"crate_types":["bin"],"name":"mare"},"executable":"%s"}\\n\' "$b";; esac\n'
                "exit 0\n"
            )
            cargo.chmod(0o755)
            py_wrapper = commands / "python3"
            py_wrapper.write_text(
                "#!/bin/sh\n"
                'printf "%s\\n" "$*" >> "$COMMAND_LOG"\n'
                'if [ "$1" = "scripts/check_commit_evidence.py" ]; then\n'
                f'  exec "{shell_path(sys.executable)}" "$@"\n'
                "fi\n"
                "exit 0\n"
            )
            py_wrapper.chmod(0o755)

            (root / "legacy-tmp").mkdir()
            env = dict(
                os.environ,
                HOME=shell_path(root / "home"),
                PATH=os.pathsep.join((str(commands), os.environ["PATH"])),
                MARE_ACCEPT_MIN_FREE_GB="0",
                COMMAND_LOG=shell_path(root / "commands"),
            )
            env.pop("MARE_EVIDENCE_BASE", None)

            # Branch off main with 2 commits: earlier commit lacks evidence, HEAD has valid evidence.
            subprocess.run(["git", "checkout", "-q", "-b", "feat/topic"], cwd=root, check=True)
            (root / "a.rs").write_text("fn a() {}\n")
            subprocess.run(["git", "add", "a.rs"], cwd=root, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "feat: earlier commit without evidence\n"],
                cwd=root,
                check=True,
            )
            c1_sha = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=root, text=True
            ).strip()
            (root / "b.rs").write_text("fn b() {}\n")
            subprocess.run(["git", "add", "b.rs"], cwd=root, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    (
                        "feat: head commit with valid evidence\n\n"
                        "Reference: b.rs:1\n\n"
                        "Tests run:\n"
                        "- cargo-slot test -p b (1 passed, 0 failed)\n\n"
                        "Net diff: +1/-0\n"
                    ),
                ],
                cwd=root,
                check=True,
            )

            result = subprocess.run(
                [
                    "sh",
                    "scripts/accept.sh",
                    "--selftest-legacy-tmp-dir",
                    shell_path(root / "legacy-tmp"),
                ],
                cwd=root,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(
                result.returncode,
                0,
                "accept.sh must report commit evidence issues without blocking exit code:\n"
                + result.stdout
                + result.stderr,
            )
            self.assertIn(f"commit evidence FAIL ({c1_sha}", result.stdout + result.stderr)
            self.assertIn("| commit evidence | warn |", result.stdout)
            self.assertNotIn("| commit evidence | FAIL |", result.stdout)
            self.assertIn(": PASS", result.stdout)
            invocations = (root / "commands").read_text().splitlines()
            self.assertTrue(
                any(
                    line.startswith("scripts/check_commit_evidence.py --range ")
                    for line in invocations
                ),
                f"expected --range invocation, got {invocations}",
            )

            # Single-commit difference via MARE_EVIDENCE_BASE=c1_sha falls back to HEAD and passes.
            (root / "commands").unlink()
            fallback_env = dict(env, MARE_EVIDENCE_BASE=c1_sha)
            fallback = subprocess.run(
                [
                    "sh",
                    "scripts/accept.sh",
                    "--selftest-legacy-tmp-dir",
                    shell_path(root / "legacy-tmp"),
                ],
                cwd=root,
                check=False,
                env=fallback_env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(
                fallback.returncode,
                0,
                "accept.sh should fall back to HEAD when only 1 commit is ahead of base:\n"
                + fallback.stdout
                + fallback.stderr,
            )
            fallback_invocations = (root / "commands").read_text().splitlines()
            self.assertIn("scripts/check_commit_evidence.py", fallback_invocations)

    def _setup_evidence_repo(self, root: Path) -> dict[str, str]:
        subprocess.run(["git", "init", "-q", "-b", "main"], cwd=root, check=True)
        subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=root, check=True)
        subprocess.run(["git", "config", "user.name", "Test"], cwd=root, check=True)
        subprocess.run(["git", "config", "commit.gpgsign", "false"], cwd=root, check=True)

        scripts = root / "scripts"
        scripts.mkdir()
        shutil.copyfile(Path(__file__).with_name("accept.sh"), scripts / "accept.sh")
        shutil.copyfile(
            Path(__file__).with_name("check_commit_evidence.py"),
            scripts / "check_commit_evidence.py",
        )
        (scripts / "check_test_flags.sh").write_text("exit 0\n")
        (scripts / "check_no_js_in_tests.sh").write_text("exit 0\n")
        (scripts / "check_python.py").write_text("import sys; sys.exit(0)\n")
        (root / "README.md").write_text("init\n")
        subprocess.run(["git", "add", "."], cwd=root, check=True)
        subprocess.run(
            ["git", "commit", "-q", "-m", "docs: init\n\nTests: docs only\n"],
            cwd=root,
            check=True,
        )

        commands = root / "bin"
        commands.mkdir()
        for name in ("cargo-nextest", "cargo-deny", "stylua", "lua-language-server", "ast-grep", "lua"):
            cmd = commands / name
            cmd.write_text("#!/bin/sh\nexit 0\n")
            cmd.chmod(0o755)
        cargo = commands / "cargo"
        cargo.write_text(
            "#!/bin/sh\n"
            'case "$1" in build*) b="$CARGO_TARGET_DIR/debug/mare"; mkdir -p "${b%/*}"; '
            'printf "#!/bin/sh\\nexit 0\\n" >"$b"; chmod +x "$b"; '
            'printf \'{"reason":"compiler-artifact","target":{"kind":["bin"],"crate_types":["bin"],"name":"mare"},"executable":"%s"}\\n\' "$b";; esac\n'
            "exit 0\n"
        )
        cargo.chmod(0o755)
        py_wrapper = commands / "python3"
        py_wrapper.write_text(
            "#!/bin/sh\n"
            'printf "%s\\n" "$*" >> "$COMMAND_LOG"\n'
            'if [ "$1" = "scripts/check_commit_evidence.py" ]; then\n'
            f'  exec "{shell_path(sys.executable)}" "$@"\n'
            "fi\n"
            "exit 0\n"
        )
        py_wrapper.chmod(0o755)

        (root / "legacy-tmp").mkdir()
        env = dict(
            os.environ,
            HOME=shell_path(root / "home"),
            PATH=os.pathsep.join((str(commands), os.environ["PATH"])),
            MARE_ACCEPT_MIN_FREE_GB="0",
            COMMAND_LOG=shell_path(root / "commands"),
        )
        env.pop("MARE_EVIDENCE_BASE", None)
        return env

    def test_current_branch_main_ahead_of_origin_main_checks_all_commits(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            env = self._setup_evidence_repo(root)
            base_sha = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=root, text=True
            ).strip()
            subprocess.run(
                ["git", "update-ref", "refs/remotes/origin/main", base_sha],
                cwd=root,
                check=True,
            )

            # Stay on `main` and add 2 commits ahead of origin/main; earlier commit lacks evidence.
            (root / "a.rs").write_text("fn a() {}\n")
            subprocess.run(["git", "add", "a.rs"], cwd=root, check=True)
            subprocess.run(
                ["git", "commit", "-q", "-m", "feat: earlier on main without evidence\n"],
                cwd=root,
                check=True,
            )
            c1_sha = subprocess.check_output(
                ["git", "rev-parse", "HEAD"], cwd=root, text=True
            ).strip()

            (root / "b.rs").write_text("fn b() {}\n")
            subprocess.run(["git", "add", "b.rs"], cwd=root, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    (
                        "feat: head on main with valid evidence\n\n"
                        "Reference: b.rs:1\n\n"
                        "Tests run:\n"
                        "- cargo-slot test -p b (1 passed, 0 failed)\n\n"
                        "Net diff: +1/-0\n"
                    ),
                ],
                cwd=root,
                check=True,
            )

            # Even if outer environment has MARE_EVIDENCE_BASE set, _setup_evidence_repo cleared it.
            result = subprocess.run(
                [
                    "sh",
                    "scripts/accept.sh",
                    "--selftest-legacy-tmp-dir",
                    shell_path(root / "legacy-tmp"),
                ],
                cwd=root,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn(f"commit evidence FAIL ({c1_sha}", result.stdout + result.stderr)
            self.assertIn("| commit evidence | warn |", result.stdout)
            invocations = (root / "commands").read_text().splitlines()
            self.assertTrue(
                any(
                    line.startswith("scripts/check_commit_evidence.py --range ")
                    for line in invocations
                ),
                f"expected --range invocation when main is ahead of origin/main, got {invocations}",
            )

    def test_invalid_mare_evidence_base_reports_error_without_falling_back_to_head(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            env = self._setup_evidence_repo(root)
            (root / "b.rs").write_text("fn b() {}\n")
            subprocess.run(["git", "add", "b.rs"], cwd=root, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    (
                        "feat: valid head\n\n"
                        "Reference: b.rs:1\n\n"
                        "Tests run:\n"
                        "- cargo-slot test -p b (1 passed, 0 failed)\n\n"
                        "Net diff: +1/-0\n"
                    ),
                ],
                cwd=root,
                check=True,
            )
            bad_env = dict(env, MARE_EVIDENCE_BASE="refs/heads/does-not-exist")
            result = subprocess.run(
                [
                    "sh",
                    "scripts/accept.sh",
                    "--selftest-legacy-tmp-dir",
                    shell_path(root / "legacy-tmp"),
                ],
                cwd=root,
                check=False,
                env=bad_env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn("| commit evidence | warn |", result.stdout)
            self.assertIn("MARE_EVIDENCE_BASE", result.stderr + result.stdout)
            invocations = (root / "commands").read_text().splitlines()
            self.assertNotIn("scripts/check_commit_evidence.py", invocations)

    def test_integration_commit_known_failures_line_is_ignored_in_tests_check(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            env = self._setup_evidence_repo(root)
            (root / "a.rs").write_text("fn a() {}\n")
            subprocess.run(["git", "add", "a.rs"], cwd=root, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    (
                        "chore(r31): integrate branch with known failure entry\n\n"
                        "Tests:\n"
                        "- cargo-slot nextest run --workspace -> 12/12 passed\n"
                        "Known-failures: headless_pressure::resumed_stdout_preserves_required_records_and_exact_lagged_order (known-failures.toml, 2026-11-30)\n"
                    ),
                ],
                cwd=root,
                check=True,
            )
            ok_result = subprocess.run(
                [
                    "sh",
                    "scripts/accept.sh",
                    "--selftest-legacy-tmp-dir",
                    shell_path(root / "legacy-tmp"),
                ],
                cwd=root,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(ok_result.returncode, 0, ok_result.stdout + ok_result.stderr)
            self.assertIn("| commit evidence | pass |", ok_result.stdout, ok_result.stdout + ok_result.stderr)
            evidence_tail = ok_result.stdout.split("==> commit evidence:", 1)[1]
            self.assertNotIn("commit evidence FAIL", evidence_tail + ok_result.stderr)

            (root / "b.rs").write_text("fn b() {}\n")
            subprocess.run(["git", "add", "b.rs"], cwd=root, check=True)
            subprocess.run(
                [
                    "git",
                    "commit",
                    "-q",
                    "-m",
                    (
                        "chore(r31): integrate branch with partial fraction\n\n"
                        "Tests:\n"
                        "- cargo-slot nextest run --workspace -> 12/13 passed\n"
                    ),
                ],
                cwd=root,
                check=True,
            )
            bad_result = subprocess.run(
                [
                    "sh",
                    "scripts/accept.sh",
                    "--selftest-legacy-tmp-dir",
                    shell_path(root / "legacy-tmp"),
                ],
                cwd=root,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(bad_result.returncode, 0, bad_result.stdout + bad_result.stderr)
            self.assertIn("| commit evidence | warn |", bad_result.stdout, bad_result.stdout + bad_result.stderr)
            self.assertIn("12/13", bad_result.stdout + bad_result.stderr)


REPO_ROOT = Path(__file__).resolve().parent.parent


class AcceptanceCounterProofTests(unittest.TestCase):
    def _run_steps(self, steps: str, path_env: str, home: Path) -> subprocess.CompletedProcess[str]:
        env = dict(
            os.environ,
            HOME=shell_path(home),
            PATH=path_env,
            MARE_ACCEPT_MIN_FREE_GB="0",
        )
        env.pop("MARE_EVIDENCE_BASE", None)
        env.pop("MARE_UI_RATCHET_BASE", None)
        return subprocess.run(
            ["sh", "scripts/accept.sh", "--steps", steps],
            cwd=REPO_ROOT,
            check=False,
            env=env,
            capture_output=True,
            text=True,
            timeout=15,
        )

    def test_missing_required_tool_fails(self):
        # Drop any PATH entry that contains stylua (or stylua.exe) so command -v stylua fails,
        # while keeping every other required tool available via shims.
        filtered = []
        for entry in os.environ.get("PATH", "").split(os.pathsep):
            if not entry:
                continue
            p = Path(entry)
            if (p / "stylua").exists() or (p / "stylua.exe").exists():
                continue
            filtered.append(entry)
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            shims = tmp_path / "bin"
            shims.mkdir()
            for name in (
                "cargo-nextest",
                "cargo-deny",
                "lua-language-server",
                "ast-grep",
                "lua",
                "python3",
            ):
                cmd = shims / name
                cmd.write_text("#!/bin/sh\necho '1.0.0'\n")
                cmd.chmod(0o755)
            path_env = os.pathsep.join([str(shims), *filtered])
            result = self._run_steps(
                "required tools,stylua --check",
                path_env,
                tmp_path / "home",
            )
            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn("missing required tool: stylua", result.stdout + result.stderr)
            self.assertIn("| required tools | FAIL |", result.stdout)
            self.assertIn("| stylua --check | FAIL |", result.stdout)
            self.assertIn(": FAIL", result.stdout)

    def test_shim_failure_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            shims = tmp_path / "bin"
            shims.mkdir()
            bad = shims / "stylua"
            bad.write_text("#!/bin/sh\nexit 1\n")
            bad.chmod(0o755)
            path_env = os.pathsep.join((str(shims), os.environ.get("PATH", "")))
            result = self._run_steps("stylua --check", path_env, tmp_path / "home")
            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn(": FAIL", result.stdout)

    def test_steps_subset_reports_partial(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            shims = tmp_path / "bin"
            shims.mkdir()
            for name in (
                "cargo-nextest",
                "cargo-deny",
                "stylua",
                "lua-language-server",
                "ast-grep",
                "lua",
                "python3",
            ):
                cmd = shims / name
                cmd.write_text("#!/bin/sh\necho '1.0.0'\n")
                cmd.chmod(0o755)
            path_env = os.pathsep.join((str(shims), os.environ.get("PATH", "")))
            result = self._run_steps(
                "required tools,stylua --check", path_env, tmp_path / "home"
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn(": PARTIAL", result.stdout)
            self.assertNotIn(": PASS", result.stdout)

    def test_baseline_triage_alone_refuses_a_left_over_report(self):
        """Selected without the gate nextest, baseline triage has no run id of its own: it must
        fail on a report another run left in the target directory, never triage it (M11-R3 b31)."""
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            shims = tmp_path / "bin"
            shims.mkdir()
            for name in ("cargo-nextest", "cargo-deny", "stylua", "lua-language-server", "ast-grep", "lua"):
                cmd = shims / name
                cmd.write_text("#!/bin/sh\necho '1.0.0'\n")
                cmd.chmod(0o755)
            target = tmp_path / "target"
            junit = target / "nextest" / "gate" / "junit.xml"
            junit.parent.mkdir(parents=True)
            junit.write_text(
                '<?xml version="1.0"?><testsuites name="nextest-run" uuid="left-over-run">'
                '<testsuite name="x"><testcase classname="x" name="t"/></testsuite></testsuites>'
            )
            env = dict(
                os.environ,
                HOME=shell_path(tmp_path / "home"),
                PATH=os.pathsep.join((str(shims), os.environ.get("PATH", ""))),
                MARE_ACCEPT_MIN_FREE_GB="0",
                CARGO_TARGET_DIR=shell_path(target),
            )
            result = subprocess.run(
                ["sh", "scripts/accept.sh", "--steps", "baseline triage"],
                cwd=REPO_ROOT,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=60,
            )
            out = result.stdout + result.stderr
            self.assertIn("| baseline triage | FAIL |", out)
            self.assertIn("no nextest run id", out)
            self.assertNotEqual(result.returncode, 0, out)

    def test_stale_generated_options_fails(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            files = ["scripts/accept.sh"]
            if not WINDOWS:
                files.extend(
                    [
                        "scripts/gen_options.py",
                        "crates/mare-config/preset/config_api.lua",
                        "crates/mare-config/src/options_gen.rs",
                        "crates/mare-plugin/preset/types/mare/config.lua",
                    ]
                )
            for rel in files:
                dst = root / rel
                dst.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(REPO_ROOT / rel, dst)

            env = dict(
                os.environ,
                HOME=shell_path(root / "home"),
                CARGO_TARGET_DIR=shell_path(root / "target"),
                MARE_ACCEPT_MIN_FREE_GB="0",
            )
            env.pop("MARE_EVIDENCE_BASE", None)
            env.pop("MARE_UI_RATCHET_BASE", None)

            def run_generated_options():
                return subprocess.run(
                    ["sh", "scripts/accept.sh", "--steps", "generated options"],
                    cwd=root,
                    check=False,
                    env=env,
                    capture_output=True,
                    text=True,
                    timeout=15,
                )

            ok = run_generated_options()
            self.assertEqual(ok.returncode, 0, ok.stdout + ok.stderr)
            self.assertIn(": PARTIAL", ok.stdout)
            if WINDOWS:
                self.assertIn("| generated options | n/a (Linux/macOS only) |", ok.stdout)
                return

            self.assertIn("| generated options | pass |", ok.stdout)

            target = root / "crates/mare-config/src/options_gen.rs"
            data = target.read_text(encoding="utf-8")
            target.write_text(data + " ", encoding="utf-8")

            stale = run_generated_options()
            self.assertNotEqual(stale.returncode, 0, stale.stdout + stale.stderr)
            self.assertIn("| generated options | FAIL |", stale.stdout)
            self.assertIn(": FAIL", stale.stdout)

    @unittest.skipIf(WINDOWS, "coverage floors step is Linux only")
    def test_coverage_floors_failure_blocks_acceptance(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            scripts = root / "scripts"
            scripts.mkdir()
            shutil.copyfile(
                Path(__file__).with_name("accept.sh"), scripts / "accept.sh"
            )
            (scripts / "check_test_flags.sh").write_text("exit 0\n")
            (scripts / "check_no_js_in_tests.sh").write_text("exit 0\n")
            (scripts / "check_python.py").write_text("import sys; sys.exit(0)\n")
            commands = root / "bin"
            commands.mkdir()
            # every tool accept.sh requires (M11-R1/R2) and a cargo that reports a built mare (API3 docs step)
            for name in ("cargo-nextest", "cargo-deny", "stylua", "lua-language-server", "ast-grep", "lua"):
                command = commands / name
                command.write_text("#!/bin/sh\nexit 0\n")
                command.chmod(0o755)
            cargo = commands / "cargo"
            cargo.write_text(
                "#!/bin/sh\n"
                'case "$1" in build*) b="$CARGO_TARGET_DIR/debug/mare"; mkdir -p "${b%/*}"; '
                'printf "#!/bin/sh\\nexit 0\\n" >"$b"; chmod +x "$b"; '
                'printf \'{"reason":"compiler-artifact","target":{"kind":["bin"],"crate_types":["bin"],"name":"mare"},"executable":"%s"}\\n\' "$b";; esac\n'
                "exit 0\n"
            )
            cargo.chmod(0o755)
            py = commands / "python3"
            py.write_text(
                "#!/bin/sh\n"
                'if [ "$1" = "scripts/check_coverage_floors.py" ] && [ "$2" = "--run" ]; then\n'
                '  echo "coverage floors FAILED: simulated" >&2\n'
                "  exit 1\n"
                "fi\n"
                "exit 0\n"
            )
            py.chmod(0o755)
            subprocess.run(["git", "init", "-q", "-b", "main"], cwd=root, check=True)
            subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=root, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=root, check=True)
            subprocess.run(["git", "config", "commit.gpgsign", "false"], cwd=root, check=True)
            subprocess.run(["git", "commit", "--allow-empty", "-q", "-m", "init"], cwd=root, check=True)
            (root / "legacy-tmp").mkdir()
            env = dict(
                os.environ,
                HOME=shell_path(root / "home"),
                PATH=os.pathsep.join((str(commands), os.environ["PATH"])),
                MBX_DISABLE="1",
                MARE_ACCEPT_MIN_FREE_GB="0",
            )
            env.pop("MARE_EVIDENCE_BASE", None)
            env.pop("MARE_UI_RATCHET_BASE", None)
            result = subprocess.run(
                [
                    "sh",
                    "scripts/accept.sh",
                    "--selftest-legacy-tmp-dir",
                    shell_path(root / "legacy-tmp"),
                ],
                cwd=root,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertNotIn("advisory only; not blocking", result.stderr)
            self.assertIn("| coverage floors | FAIL |", result.stdout)
            self.assertIn(": FAIL", result.stdout)

    def test_ui_ratchet_failure_blocks_acceptance(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            scripts = root / "scripts"
            scripts.mkdir()
            shutil.copyfile(
                Path(__file__).with_name("accept.sh"), scripts / "accept.sh"
            )
            (scripts / "check_test_flags.sh").write_text("exit 0\n")
            (scripts / "check_no_js_in_tests.sh").write_text("exit 0\n")
            (scripts / "check_python.py").write_text("import sys; sys.exit(0)\n")
            commands = root / "bin"
            commands.mkdir()
            # every tool accept.sh requires (M11-R1/R2) and a cargo that reports a built mare (API3 docs step)
            for name in ("cargo-nextest", "cargo-deny", "stylua", "lua-language-server", "ast-grep", "lua"):
                command = commands / name
                command.write_text("#!/bin/sh\nexit 0\n")
                command.chmod(0o755)
            cargo = commands / "cargo"
            cargo.write_text(
                "#!/bin/sh\n"
                'case "$1" in build*) b="$CARGO_TARGET_DIR/debug/mare"; mkdir -p "${b%/*}"; '
                'printf "#!/bin/sh\\nexit 0\\n" >"$b"; chmod +x "$b"; '
                'printf \'{"reason":"compiler-artifact","target":{"kind":["bin"],"crate_types":["bin"],"name":"mare"},"executable":"%s"}\\n\' "$b";; esac\n'
                "exit 0\n"
            )
            cargo.chmod(0o755)
            py_cmd = commands / "python3"
            py_cmd.write_text(
                "#!/bin/sh\n"
                'case "$*" in *"scripts/check_ui_ratchet.py"*) '
                'case "$*" in *--self-test*) exit 0;; *) echo "mock ui ratchet failure" >&2; exit 1;; esac;; esac\n'
                "exit 0\n"
            )
            py_cmd.chmod(0o755)
            shim = root / "home" / ".local" / "share" / "mbx" / "bin" / "cargo"
            shim.parent.mkdir(parents=True)
            # acceptance must disable mbx (exit 90 otherwise); a build reports the mare it made (API3 docs step)
            shim.write_text(
                '#!/bin/sh\n[ "$MBX_DISABLE" = 1 ] || exit 90\n'
                'case "$1" in build*) b="$CARGO_TARGET_DIR/debug/mare"; mkdir -p "${b%/*}"; '
                'printf "#!/bin/sh\\nexit 0\\n" >"$b"; chmod +x "$b"; '
                'printf \'{"reason":"compiler-artifact","target":{"kind":["bin"],"crate_types":["bin"],"name":"mare"},"executable":"%s"}\\n\' "$b";; esac\n'
                'exit 0\n'
            )
            shim.chmod(0o755)
            subprocess.run(["git", "init", "-q", "-b", "main"], cwd=root, check=True)
            subprocess.run(["git", "config", "user.email", "test@example.com"], cwd=root, check=True)
            subprocess.run(["git", "config", "user.name", "Test"], cwd=root, check=True)
            subprocess.run(["git", "config", "commit.gpgsign", "false"], cwd=root, check=True)
            subprocess.run(["git", "commit", "--allow-empty", "-q", "-m", "init"], cwd=root, check=True)
            (root / "legacy-tmp").mkdir()
            env = dict(
                os.environ,
                HOME=shell_path(root / "home"),
                PATH=os.pathsep.join((str(commands), os.environ["PATH"])),
                CARGO_TARGET_DIR=shell_path(root / "target"),
                MBX_DISABLE="0",
                MARE_ACCEPT_MIN_FREE_GB="0",
            )
            env.pop("MARE_EVIDENCE_BASE", None)
            env.pop("MARE_UI_RATCHET_BASE", None)
            result = subprocess.run(
                [
                    "sh",
                    "scripts/accept.sh",
                    "--selftest-legacy-tmp-dir",
                    shell_path(root / "legacy-tmp"),
                ],
                cwd=root,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=10,
            )
            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertNotIn("WARNING: advisory step 'ui ratchet lint' failed", result.stderr)
            self.assertIn("| ui ratchet lint | FAIL |", result.stdout)
            self.assertNotIn("| ui ratchet lint | warn |", result.stdout)
            self.assertIn(": FAIL", result.stdout)

    def _setup_sleep_gate_repo(self, root: Path, *, include_justfile: bool = False):
        scripts = root / "scripts"
        scripts.mkdir()
        if include_justfile:
            shutil.copyfile(
                Path(__file__).resolve().parent.parent / "justfile", root / "justfile"
            )
        shutil.copyfile(Path(__file__).with_name("accept.sh"), scripts / "accept.sh")
        shutil.copyfile(
            Path(__file__).with_name("check_new_sleeps.py"),
            scripts / "check_new_sleeps.py",
        )
        (scripts / "check_test_flags.sh").write_text("exit 0\n")
        (scripts / "check_no_js_in_tests.sh").write_text("exit 0\n")
        (scripts / "check_python.py").write_text("import sys; sys.exit(0)\n")
        for py_name in (
            "check_lua_public_api.py",
            "check_seams.py", "check_projection_boundaries.py",
            "check_file_size.py",
            "test_accept.py",
            "test_nextest_test_home.py",
            "test_gen_docs.py",
            "check_commit_evidence.py",
            "check_exec_ctx_ratchet.py",
            "check_core_literals.py",
            "check_persist.py",
            "check_ui_ratchet.py",
            "check_m8_concurrency.py",
            "gen_options.py",
            "gen_docs.py",
            "check_coverage_floors.py",
            "check_spec_rules.py",
            "triage.py",
        ):
            (scripts / py_name).write_text("import sys; sys.exit(0)\n")
        (scripts / "nextest_test_home.py").write_text("print('test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured')\n")

        commands = root / "bin"
        commands.mkdir()
        for name in (
            "cargo-nextest",
            "cargo-deny",
            "stylua",
            "lua-language-server",
            "ast-grep",
            "lua",
        ):
            command = commands / name
            command.write_text("#!/bin/sh\nexit 0\n")
            command.chmod(0o755)
        cargo = commands / "cargo"
        cargo.write_text(
            "#!/bin/sh\n"
            'case "$1" in build*) b="$CARGO_TARGET_DIR/debug/mare"; mkdir -p "${b%/*}"; '
            'printf "#!/bin/sh\\nexit 0\\n" >"$b"; chmod +x "$b"; '
            'printf \'{"reason":"compiler-artifact","target":{"kind":["bin"],"crate_types":["bin"],"name":"mare"},"executable":"%s"}\\n\' "$b";; esac\n'
            "exit 0\n"
        )
        cargo.chmod(0o755)
        return commands

    @unittest.skipIf(WINDOWS, "new sleeps git diff gate is Unix-only in accept.sh")
    def test_new_sleeps_gate_catches_committed_sleep_on_branch_and_main(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            commands = self._setup_sleep_gate_repo(root)

            subprocess.run(
                ["git", "init", "-b", "main", str(root)],
                check=True,
                stdout=subprocess.PIPE,
            )
            subprocess.run(
                ["git", "-C", str(root), "config", "user.email", "test@example.com"],
                check=True,
            )
            subprocess.run(
                ["git", "-C", str(root), "config", "user.name", "Test"],
                check=True,
            )

            test_file = root / "crates" / "mare-cli" / "tests" / "suite" / "sample.rs"
            test_file.parent.mkdir(parents=True)
            test_file.write_text("fn ok() {}\n")
            subprocess.run(["git", "-C", str(root), "add", "."], check=True)
            subprocess.run(
                ["git", "-C", str(root), "commit", "-m", "base"],
                check=True,
                stdout=subprocess.PIPE,
            )

            subprocess.run(
                ["git", "-C", str(root), "checkout", "-b", "feat"],
                check=True,
                capture_output=True,
            )
            test_file.write_text(
                "fn ok() {\n    std::thread::sleep(Duration::from_millis(5));\n}\n"
            )
            subprocess.run(["git", "-C", str(root), "add", "."], check=True)
            subprocess.run(
                ["git", "-C", str(root), "commit", "-m", "add bare sleep"],
                check=True,
                stdout=subprocess.PIPE,
            )

            (root / "legacy-tmp").mkdir()
            legacy_args = [
                "--selftest-legacy-tmp-dir",
                shell_path(root / "legacy-tmp"),
            ]
            env = dict(
                os.environ,
                HOME=shell_path(root / "home"),
                PATH=os.pathsep.join((str(commands), os.environ["PATH"])),
                CARGO_TARGET_DIR=shell_path(root / "target"),
                MARE_ACCEPT_MIN_FREE_GB="0",
            )

            for branch in ("feat", "main"):
                if branch == "main":
                    subprocess.run(
                        ["git", "-C", str(root), "checkout", "main"],
                        check=True,
                        capture_output=True,
                    )
                    subprocess.run(
                        ["git", "-C", str(root), "merge", "--ff-only", "feat"],
                        check=True,
                        stdout=subprocess.PIPE,
                    )
                with self.subTest(branch=branch):
                    result = subprocess.run(
                        ["sh", "scripts/accept.sh"] + legacy_args,
                        cwd=root,
                        check=False,
                        env=env,
                        capture_output=True,
                        text=True,
                        timeout=15,
                    )
                    output = result.stdout + result.stderr
                    if branch == "feat":
                        self.assertNotEqual(result.returncode, 0, output)
                        self.assertIn("| new sleeps | FAIL |", output)
                        self.assertIn("scripts/check_new_sleeps.py --base ", output)
                        self.assertIn("crates/mare-cli/tests/suite/sample.rs:2:", output)
                    else:
                        self.assertEqual(result.returncode, 0, output)
                        self.assertNotIn(": PASS", output)
                        self.assertIn(": PARTIAL", output)
                        self.assertIn("| new sleeps | n/a (", output)

            # Multi-commit FF on main: commit 1 has bare sleep, commit 2 is clean.
            base_sha = subprocess.check_output(
                ["git", "-C", str(root), "rev-parse", "HEAD~1"], text=True
            ).strip()
            other_file = root / "crates" / "mare-cli" / "tests" / "suite" / "other.rs"
            other_file.write_text("fn clean() {}\n")
            subprocess.run(["git", "-C", str(root), "add", "."], check=True)
            subprocess.run(
                ["git", "-C", str(root), "commit", "-m", "second clean commit"],
                check=True,
                stdout=subprocess.PIPE,
            )
            subprocess.run(
                [
                    "git",
                    "-C",
                    str(root),
                    "update-ref",
                    "refs/remotes/origin/main",
                    base_sha,
                ],
                check=True,
            )

            # With origin/main at base_sha, main==HEAD must not break early.
            result = subprocess.run(
                [
                    "sh",
                    "scripts/accept.sh",
                    "--selftest-legacy-tmp-dir",
                    shell_path(root / "legacy-tmp"),
                ],
                cwd=root,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            output = result.stdout + result.stderr
            self.assertNotEqual(result.returncode, 0, output)
            self.assertIn("crates/mare-cli/tests/suite/sample.rs:2:", output)
            self.assertIn("| new sleeps | FAIL |", output)

            # When both main and origin/main are at HEAD, accept.sh without explicit base
            # must report PARTIAL/incomplete rather than silently falling back to HEAD~1 and passing.
            head_sha = subprocess.check_output(
                ["git", "-C", str(root), "rev-parse", "HEAD"], text=True
            ).strip()
            subprocess.run(
                [
                    "git",
                    "-C",
                    str(root),
                    "update-ref",
                    "refs/remotes/origin/main",
                    head_sha,
                ],
                check=True,
            )
            res_ambiguous = subprocess.run(
                ["sh", "scripts/accept.sh"] + legacy_args,
                cwd=root,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            out_ambiguous = res_ambiguous.stdout + res_ambiguous.stderr
            self.assertEqual(res_ambiguous.returncode, 0, out_ambiguous)
            self.assertNotIn(": PASS", out_ambiguous)
            self.assertIn(": PARTIAL", out_ambiguous)
            self.assertIn("| new sleeps | n/a (", out_ambiguous)

            # Even without origin/main, explicit --sleep-base and MARE_SLEEP_BASE catch commit 1.
            subprocess.run(
                [
                    "git",
                    "-C",
                    str(root),
                    "update-ref",
                    "-d",
                    "refs/remotes/origin/main",
                ],
                check=True,
            )
            for label, cmd, extra_env in (
                ("flag", ["sh", "scripts/accept.sh", "--sleep-base", base_sha] + legacy_args, {}),
                ("env", ["sh", "scripts/accept.sh"] + legacy_args, {"MARE_SLEEP_BASE": base_sha}),
            ):
                with self.subTest(override=label):
                    res = subprocess.run(
                        cmd,
                        cwd=root,
                        check=False,
                        env=dict(env, **extra_env),
                        capture_output=True,
                        text=True,
                        timeout=15,
                    )
                    out = res.stdout + res.stderr
                    self.assertNotEqual(res.returncode, 0, out)
                    self.assertIn(
                        f"scripts/check_new_sleeps.py --base {base_sha}", out
                    )
                    self.assertIn("crates/mare-cli/tests/suite/sample.rs:2:", out)
                    self.assertIn("| new sleeps | FAIL |", out)

    @unittest.skipIf(WINDOWS, "new sleeps git diff gate is Unix-only in accept.sh")
    def test_just_accept_and_accept_remote_sleep_base_entrypoints(self):
        just_bin = shutil.which("just")
        if just_bin is None:
            self.skipTest("just is not installed")
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            commands = self._setup_sleep_gate_repo(root, include_justfile=True)
            ssh_log = root / "ssh.log"
            fake_ssh = commands / "ssh"
            fake_ssh.write_text(
                "#!/bin/sh\n"
                "shift\n"
                f'printf "%s\\n" "$*" >> "{ssh_log}"\n'
                'exec env -u MARE_SLEEP_BASE "$@"\n'
            )
            fake_ssh.chmod(0o755)

            subprocess.run(
                ["git", "init", "-b", "main", str(root)],
                check=True,
                stdout=subprocess.PIPE,
            )
            subprocess.run(
                ["git", "-C", str(root), "config", "user.email", "test@example.com"],
                check=True,
            )
            subprocess.run(
                ["git", "-C", str(root), "config", "user.name", "Test"],
                check=True,
            )

            test_file = root / "crates" / "mare-cli" / "tests" / "suite" / "sample.rs"
            test_file.parent.mkdir(parents=True)
            test_file.write_text("fn ok() {}\n")
            subprocess.run(["git", "-C", str(root), "add", "."], check=True)
            subprocess.run(
                ["git", "-C", str(root), "commit", "-m", "base"],
                check=True,
                stdout=subprocess.PIPE,
            )
            base_sha = subprocess.check_output(
                ["git", "-C", str(root), "rev-parse", "HEAD"], text=True
            ).strip()

            test_file.write_text(
                "fn ok() {\n    std::thread::sleep(Duration::from_millis(5));\n}\n"
            )
            subprocess.run(["git", "-C", str(root), "add", "."], check=True)
            subprocess.run(
                ["git", "-C", str(root), "commit", "-m", "add bare sleep"],
                check=True,
                stdout=subprocess.PIPE,
            )

            env = dict(
                os.environ,
                HOME=shell_path(root / "home"),
                PATH=os.pathsep.join((str(commands), os.environ["PATH"])),
                CARGO_TARGET_DIR=shell_path(root / "target"),
                MARE_ACCEPT_MIN_FREE_GB="0",
            )
            env.pop("MARE_SLEEP_BASE", None)

            # `just accept` on main==HEAD without origin/main reports PARTIAL (never exit 2 FAIL or PASS).
            res_default = subprocess.run(
                [just_bin, "accept"],
                cwd=root,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            out_default = res_default.stdout + res_default.stderr
            self.assertEqual(res_default.returncode, 0, out_default)
            self.assertNotIn(": PASS", out_default)
            self.assertIn(": PARTIAL", out_default)
            self.assertIn("| new sleeps | n/a (", out_default)

            # `just accept --sleep-base <base_sha>` passes the base and catches the sleep.
            res_flag = subprocess.run(
                [just_bin, "accept", "--sleep-base", base_sha],
                cwd=root,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            out_flag = res_flag.stdout + res_flag.stderr
            self.assertNotEqual(res_flag.returncode, 0, out_flag)
            self.assertIn(f"scripts/check_new_sleeps.py --base {base_sha}", out_flag)
            self.assertIn("crates/mare-cli/tests/suite/sample.rs:2:", out_flag)
            self.assertIn("| new sleeps | FAIL |", out_flag)

            # `just accept-remote` without base reports PARTIAL; with --sleep-base or MARE_SLEEP_BASE forwards it.
            res_remote_default = subprocess.run(
                [just_bin, "accept-remote", "testhost", str(root)],
                cwd=root,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            out_remote_default = res_remote_default.stdout + res_remote_default.stderr
            self.assertEqual(res_remote_default.returncode, 0, out_remote_default)
            self.assertIn(": PARTIAL", out_remote_default)
            self.assertNotIn(": PASS", out_remote_default)

            for label, cmd, extra_env in (
                (
                    "remote-flag",
                    [just_bin, "accept-remote", "testhost", str(root), "--sleep-base", base_sha],
                    {},
                ),
                (
                    "remote-env",
                    [just_bin, "accept-remote", "testhost", str(root)],
                    {"MARE_SLEEP_BASE": base_sha},
                ),
            ):
                with self.subTest(override=label):
                    ssh_log.unlink(missing_ok=True)
                    res_remote = subprocess.run(
                        cmd,
                        cwd=root,
                        check=False,
                        env=dict(env, **extra_env),
                        capture_output=True,
                        text=True,
                        timeout=15,
                    )
                    out_remote = res_remote.stdout + res_remote.stderr
                    self.assertNotEqual(res_remote.returncode, 0, out_remote)
                    self.assertIn(f"--sleep-base {base_sha}", ssh_log.read_text())
                    self.assertIn(
                        f"scripts/check_new_sleeps.py --base {base_sha}", out_remote
                    )
                    self.assertIn("crates/mare-cli/tests/suite/sample.rs:2:", out_remote)
                    self.assertIn("| new sleeps | FAIL |", out_remote)

    def test_no_git_never_reports_pass(self):
        for with_git_dir in (True, False):
            with self.subTest(with_git_dir=with_git_dir), tempfile.TemporaryDirectory() as root:
                root = Path(root)
                scripts = root / "scripts"
                scripts.mkdir()
                shutil.copyfile(
                    Path(__file__).with_name("accept.sh"), scripts / "accept.sh"
                )
                shutil.copyfile(
                    Path(__file__).with_name("check_new_sleeps.py"),
                    scripts / "check_new_sleeps.py",
                )
                (scripts / "check_test_flags.sh").write_text("exit 0\n")
                (scripts / "check_no_js_in_tests.sh").write_text("exit 0\n")
                (scripts / "check_python.py").write_text("import sys; sys.exit(0)\n")
                (scripts / "check_lua_public_api.py").write_text("import sys; sys.exit(0)\n")
                (scripts / "test_accept.py").write_text("import sys; sys.exit(0)\n")
                (scripts / "test_nextest_test_home.py").write_text("import sys; sys.exit(0)\n")
                (scripts / "nextest_test_home.py").write_text("print('test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured')\n")
                (scripts / "test_gen_docs.py").write_text("import sys; sys.exit(0)\n")
                (scripts / "gen_docs.py").write_text("import sys; sys.exit(0)\n")
                (scripts / "check_commit_evidence.py").write_text("import sys; sys.exit(0)\n")
                (scripts / "check_ui_ratchet.py").write_text(
                    "import sys\n"
                    "if '--self-test' in sys.argv:\n"
                    "    sys.exit(0)\n"
                    "sys.stderr.write('ERROR: git merge-base unavailable\\n')\n"
                    "sys.exit(1)\n"
                )
                (scripts / "gen_options.py").write_text("import sys; sys.exit(0)\n")
                (scripts / "check_coverage_floors.py").write_text("import sys; sys.exit(0)\n")
                # baseline triage is not under test here (test_release_mode… runs the real one)
                (scripts / "triage.py").write_text("import sys; sys.exit(0)\n")
                for name in ("check_seams.py", "check_projection_boundaries.py", "check_file_size.py", "check_spec_rules.py", "check_exec_ctx_ratchet.py", "check_core_literals.py", "check_persist.py", "check_m8_concurrency.py"):
                    (scripts / name).write_text("import sys; sys.exit(0)\n")

                commands = root / "bin"
                commands.mkdir()
                for name in ("cargo-nextest", "cargo-deny", "stylua", "lua-language-server", "ast-grep", "lua"):
                    command = commands / name
                    command.write_text("#!/bin/sh\nexit 0\n")
                    command.chmod(0o755)
                cargo = commands / "cargo"
                cargo.write_text(
                    "#!/bin/sh\n"
                    'case "$1" in build*) b="$CARGO_TARGET_DIR/debug/mare"; mkdir -p "${b%/*}"; '
                    'printf "#!/bin/sh\\nexit 0\\n" >"$b"; chmod +x "$b"; '
                    'printf \'{"reason":"compiler-artifact","target":{"kind":["bin"],"crate_types":["bin"],"name":"mare"},"executable":"%s"}\\n\' "$b";; esac\n'
                    "exit 0\n"
                )
                cargo.chmod(0o755)

                if with_git_dir:
                    subprocess.run(
                        ["git", "init", "-b", "main", str(root)],
                        check=True,
                        stdout=subprocess.PIPE,
                    )
                    subprocess.run(
                        ["git", "-C", str(root), "config", "user.email", "test@example.com"],
                        check=True,
                    )
                    subprocess.run(
                        ["git", "-C", str(root), "config", "user.name", "Test"],
                        check=True,
                    )
                    subprocess.run(["git", "-C", str(root), "add", "."], check=True)
                    subprocess.run(
                        ["git", "-C", str(root), "commit", "-m", "base"],
                        check=True,
                        stdout=subprocess.PIPE,
                    )

                (root / "legacy-tmp").mkdir()
                env = dict(
                    os.environ,
                    HOME=shell_path(root / "home"),
                    PATH=os.pathsep.join((str(commands), os.environ["PATH"])),
                    CARGO_TARGET_DIR=shell_path(root / "target"),
                    MARE_ACCEPT_MIN_FREE_GB="0",
                    )

                base_args = [
                    "sh",
                    "scripts/accept.sh",
                    "--selftest-legacy-tmp-dir",
                    shell_path(root / "legacy-tmp"),
                ] + (["--no-git"] if with_git_dir else [])
                disallowed = subprocess.run(
                    base_args,
                    cwd=root,
                    check=False,
                    env=env,
                    capture_output=True,
                    text=True,
                    timeout=15,
                )
                out_disallowed = disallowed.stdout + disallowed.stderr
                self.assertNotEqual(disallowed.returncode, 0, out_disallowed)
                self.assertIn(": FAIL", out_disallowed)
                self.assertNotIn(": PASS", out_disallowed)
                expected_tag = "no-git" if with_git_dir else "no .git"
                self.assertIn(f"| ui ratchet lint | FAIL ({expected_tag}) |", out_disallowed)

                allowed = subprocess.run(
                    base_args + ["--allow-no-git"],
                    cwd=root,
                    check=False,
                    env=env,
                    capture_output=True,
                    text=True,
                    timeout=15,
                )
                out_allowed = allowed.stdout + allowed.stderr
                self.assertEqual(allowed.returncode, 0, out_allowed)
                self.assertIn(": PARTIAL", out_allowed)
                self.assertNotIn(": PASS", out_allowed)
                self.assertIn("| ui ratchet lint | n/a (", out_allowed)

    def _prepare_release_mode_repo(self, root: Path) -> tuple[Path, dict[str, str]]:
        repo_root = Path(__file__).resolve().parent.parent
        scripts = root / "scripts"
        scripts.mkdir()
        for name in (
            "accept.sh",
            "check_seams.py",
            "check_file_size.py",
            "check_spec_rules.py",
            "triage.py",
        ):
            shutil.copyfile(Path(__file__).with_name(name), scripts / name)
        (scripts / "check_test_flags.sh").write_text("exit 0\n")
        (scripts / "check_no_js_in_tests.sh").write_text("exit 0\n")
        (scripts / "check_python.py").write_text("import sys; sys.exit(0)\n")
        # the new-sleeps diff gate (M11-R9) needs a repository; it is not under test here
        (scripts / "check_new_sleeps.py").write_text("import sys; sys.exit(0)\n")
        (scripts / "check_commit_evidence.py").write_text("import sys; sys.exit(0)\n")
        subprocess.run(["git", "init", "-q", str(root)], check=True)

        (root / ".config").mkdir()
        (root / ".config" / "seams.toml").write_text(
            '[[seam]]\nenv_var = "MARE_TEST_OK"\n'
            'file = "crates/a/src/ok.rs"\nsymbol = "f"\ncondition = "#[cfg(debug_assertions)]"\n\n'
            '[faux]\nfile = "crates/p/src/loader.rs"\nsymbol = "FAUX"\n'
            'condition = "debug_assertions or feature = \\"faux\\""\n',
            encoding="utf-8",
        )
        # the gate run's per-run report name is derived from the real nextest config
        shutil.copyfile(repo_root / ".config" / "nextest.toml", root / ".config" / "nextest.toml")
        (root / ".config" / "file-size.toml").write_text(
            "[limits]\nrs_max = 1000\nlua_max = 800\n",
            encoding="utf-8",
        )
        (root / "crates" / "a" / "src").mkdir(parents=True)
        (root / "crates" / "a" / "src" / "ok.rs").write_text(
            "fn f() {\n    #[cfg(debug_assertions)]\n"
            '    let _ = std::env::var("MARE_TEST_OK");\n}\n',
            encoding="utf-8",
        )
        (root / "crates" / "p" / "src").mkdir(parents=True)
        (root / "crates" / "p" / "src" / "loader.rs").write_text(
            '#[cfg(all(not(debug_assertions), feature = "faux"))]\n'
            "const FAUX: usize = 1;\n",
            encoding="utf-8",
        )
        shutil.copyfile(repo_root / "SPEC.md", root / "SPEC.md")
        shutil.copyfile(repo_root / "justfile", root / "justfile")
        lua_specs_dst = root / "crates" / "mare-cli" / "tests" / "suite" / "lua_specs.rs"
        lua_specs_dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(
            repo_root / "crates" / "mare-cli" / "tests" / "suite" / "lua_specs.rs",
            lua_specs_dst,
        )
        replay_dst = (
            root / "crates" / "mare-cli" / "tests" / "suite" / "replay_corpus" / "mod.rs"
        )
        replay_dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(
            repo_root / "crates" / "mare-cli" / "tests" / "suite" / "replay_corpus" / "mod.rs",
            replay_dst,
        )
        (root / ".github" / "workflows").mkdir(parents=True)
        shutil.copyfile(
            repo_root / ".github" / "workflows" / "release.yml",
            root / ".github" / "workflows" / "release.yml",
        )

        commands = root / "bin"
        commands.mkdir()
        for name in ("cargo-nextest", "cargo-deny", "stylua", "lua-language-server", "ast-grep", "lua"):
            command = commands / name
            command.write_text(
                "#!/bin/sh\n"
                'printf "%s\\n" "$*" >> "$COMMAND_LOG"\n'
            )
            command.chmod(0o755)

        # Real python3 wrapper: skip recursive test_accept / PTY / lua-public-api
        # tests, but execute the real check_seams / check_file_size / check_spec_rules!
        py_cmd = commands / "python3"
        py_cmd.write_text(
            f"#!/bin/sh\n"
            'printf "%s\\n" "$*" >> "$COMMAND_LOG"\n'
            'case "$1" in\n'
            '  scripts/nextest_test_home.py) echo "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured"; exit 0 ;;\n'
            '  scripts/test_accept.py|scripts/test_nextest_test_home.py|scripts/test_gen_docs.py|scripts/check_commit_evidence.py|scripts/check_exec_ctx_ratchet.py|scripts/check_core_literals.py|scripts/check_persist.py|scripts/check_ui_ratchet.py|scripts/check_m8_concurrency.py|scripts/check_projection_boundaries.py|scripts/gen_options.py|scripts/gen_docs.py|scripts/check_coverage_floors.py|scripts/check_lua_public_api.py) exit 0 ;;\n'
            f'  *) exec "{sys.executable}" "$@" ;;\n'
            "esac\n"
        )
        py_cmd.chmod(0o755)

        mock_bin_template = f"""#!{sys.executable}
# __FAUX_ARTIFACT_MARKER__
import base64, json, os, pathlib, sys, urllib.request
faux_enabled = __FAUX_ENABLED__
debug_enabled = __DEBUG_ENABLED__
if "-p" in sys.argv:
    if faux_enabled:
        print("echo: hi")
        sys.exit(0)
    print("error: unknown model: faux/echo", file=sys.stderr)
    sys.exit(1)
if "--rpc" in sys.argv:
    if "--no-session" not in sys.argv and os.environ.get("MARE_PROBE_OUT"):
        bug = os.environ.get("MARE_ACCEPT_FAKE_SEAM_BUG", "")
        if "MARE_TEST_OFFLINE" in os.environ:
            offline_active = (
                (debug_enabled and bug != "debug-ignores-offline")
                or (not debug_enabled and bug == "release-enforces-offline")
            )
            if offline_active and os.environ.get("MARE_TEST_ALLOW_LIVE") != "1":
                msg = "ok=false;error=offline test guard blocked HTTP request\\n"
            else:
                proxy_url = os.environ.get("HTTP_PROXY", "")
                with urllib.request.urlopen(proxy_url, timeout=5) as resp:
                    body = resp.read().decode("utf-8")
                msg = f"ok=true;body={{body}}\\n"
        elif debug_enabled and os.environ.get("MARE_TEST_CLIPBOARD") == "osc52":
            msg = "ok=false;method=;error=OSC 52 clipboard copy failed over SSH: no terminal\\n"
        else:
            msg = "ok=false;method=;error=native clipboard: unavailable; OSC 52 fallback: no terminal\\n"
        pathlib.Path(os.environ["MARE_PROBE_OUT"]).write_text(msg, encoding="utf-8")
    for line in sys.stdin:
        req = json.loads(line)
        m = req.get("method")
        if m == "fs.write":
            raw = base64.b64decode(req["params"]["data_base64"])
            p = pathlib.Path(req["params"]["path"])
            if debug_enabled and os.environ.get("MARE_TEST_FS_FAULT") == f"write-then-eio:{{p.name}}":
                p.write_bytes(raw[: len(raw) // 2])
                print(json.dumps({{"jsonrpc": "2.0", "id": req["id"], "error": {{"message": "injected I/O error (MARE_TEST_FS_FAULT)"}}}}), flush=True)
            else:
                p.write_bytes(raw)
                print(json.dumps({{"jsonrpc": "2.0", "id": req["id"], "result": {{}}}}), flush=True)
        elif m == "session.resume":
            sess = pathlib.Path(req["params"]["session"]).name
            if debug_enabled and os.environ.get("MARE_TEST_UNSTABLE_READ") == sess:
                print(json.dumps({{"jsonrpc": "2.0", "id": req["id"], "error": {{"message": "session file keeps changing while it is opened"}}}}), flush=True)
            else:
                print(json.dumps({{"jsonrpc": "2.0", "id": req["id"], "result": {{"id": "busy"}}}}), flush=True)
        elif m == "models.list":
            models = [{{"provider": "openai", "ref": "openai/gpt-6.1-terra"}}]
            if faux_enabled:
                models.append({{"provider": "faux", "ref": "faux/echo"}})
            print(json.dumps({{"jsonrpc": "2.0", "id": req["id"], "result": {{"models": models}}}}), flush=True)
        else:
            print(json.dumps({{"jsonrpc": "2.0", "id": req["id"], "result": {{}}}}), flush=True)
"""
        cargo_cmd = commands / "cargo"
        cargo_cmd.write_text(
            f"#!{sys.executable}\n"
            "import json, os, pathlib, sys\n"
            'log = pathlib.Path(os.environ["COMMAND_LOG"])\n'
            'with log.open("a", encoding="utf-8") as fh:\n'
            '    fh.write(" ".join(sys.argv[1:]) + "\\n")\n'
            # the gate nextest run: its report (root uuid = run id) and the line accept.sh reads,
            # so the real baseline triage runs on this run's report
            'if sys.argv[1:3] == ["nextest", "run"] and "gate" in sys.argv:\n'
            '    import re\n'
            '    cfg = pathlib.Path(sys.argv[sys.argv.index("--config-file") + 1]).read_text()\n'
            '    name = re.search(r\'^path = "(.*)"$\', cfg, re.M).group(1)\n'
            '    junit = pathlib.Path(os.environ["CARGO_TARGET_DIR"]) / "nextest" / "gate" / name\n'
            "    junit.parent.mkdir(parents=True, exist_ok=True)\n"
            '    junit.write_text(\'<?xml version="1.0"?><testsuites name="nextest-run" uuid="0f0e0d0c-1111-2222-3333-444455556666"/>\')\n'
            '    print(" Nextest run ID 0f0e0d0c-1111-2222-3333-444455556666 with nextest profile: gate")\n'
            '    print("     Summary [   0.001s] 0 tests run: 0 passed, 0 skipped")\n'
            'if len(sys.argv) >= 2 and sys.argv[1] == "build":\n'
            '    is_release = "--release" in sys.argv\n'
            '    profile = "release" if is_release else "debug"\n'
            '    out = pathlib.Path(os.environ["CARGO_TARGET_DIR"]) / profile / ("mare.exe" if os.name == "nt" else "mare")\n'
            "    out.parent.mkdir(parents=True, exist_ok=True)\n"
            '    faux = "--features" in sys.argv and "faux" in sys.argv\n'
            f"    tmpl = {mock_bin_template!r}\n"
            '    marker = "MARE_FAUX_SCRIPT / Faux Echo" if faux else ""\n'
            '    rendered = tmpl.replace("__FAUX_ENABLED__", "True" if faux else "False").replace("__DEBUG_ENABLED__", "False" if is_release else "True").replace("__FAUX_ARTIFACT_MARKER__", marker)\n'
            '    out.write_text(rendered, encoding="utf-8")\n'
            "    out.chmod(0o755)\n"
            '    if "--message-format=json" in sys.argv:\n'
            '        print(json.dumps({"reason": "compiler-artifact", "target": {"kind": ["bin"], "crate_types": ["bin"], "name": "mare"}, "executable": str(out)}, separators=(",", ":")))\n'
        )
        cargo_cmd.chmod(0o755)

        (root / "legacy-tmp").mkdir()
        env = dict(
            os.environ,
            HOME=shell_path(root / "home"),
            PATH=os.pathsep.join((str(commands), os.environ["PATH"])),
            CARGO_TARGET_DIR=shell_path(root / "target"),
            MBX_DISABLE="1",
            MARE_ACCEPT_MIN_FREE_GB="0",
            MARE_SLEEP_BASE="HEAD",
            MARE_UI_RATCHET_BASE="HEAD",
            COMMAND_LOG=shell_path(root / "commands"),
        )
        return scripts, env

    def test_release_mode_runs_three_steps_and_labels_report(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            scripts, env = self._prepare_release_mode_repo(root)
            result = subprocess.run(
                [
                    "sh",
                    "scripts/accept.sh",
                    "--release",
                    "--selftest-legacy-tmp-dir",
                    shell_path(root / "legacy-tmp"),
                ],
                cwd=root,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=30,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn("(release): PASS", result.stdout)
            for step_name in (
                "seam inventory", "projection boundaries",
                "file size",
                "release tests compile",
                "release seams inert",
                "release faux absent",
                "debug seams active",
                "spec rules",
            ):
                self.assertIn(f"| {step_name} | pass |", result.stdout)
            invocations = (root / "commands").read_text().splitlines()
            self.assertIn("check --release --workspace --all-targets", invocations)
            self.assertIn("build --release --locked -p mare-cli --bin mare", invocations)
            self.assertIn(
                "build --release --locked -p mare-cli --bin mare --features faux",
                invocations,
            )
            self.assertIn("build --locked -p mare-cli --bin mare", invocations)
            release_bin = root / "target" / "release" / ("mare.exe" if WINDOWS else "mare")
            self.assertTrue(release_bin.is_file())
            faux_check = subprocess.run(
                [
                    sys.executable,
                    str(scripts / "check_seams.py"),
                    "--verify-faux-absent",
                    str(release_bin),
                ],
                cwd=root,
                check=False,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(
                faux_check.returncode,
                0,
                f"final release binary must not be faux: {faux_check.stdout}{faux_check.stderr}",
            )

    def test_release_mode_fails_when_offline_seam_misbehaves(self):
        for bug, failed_step in (
            ("release-enforces-offline", "release seams inert"),
            ("debug-ignores-offline", "debug seams active"),
        ):
            with self.subTest(bug=bug), tempfile.TemporaryDirectory() as root:
                root = Path(root)
                _, env = self._prepare_release_mode_repo(root)
                env["MARE_ACCEPT_FAKE_SEAM_BUG"] = bug
                result = subprocess.run(
                    ["sh", "scripts/accept.sh", "--release"],
                    cwd=root,
                    check=False,
                    env=env,
                    capture_output=True,
                    text=True,
                    timeout=30,
                )
                self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
                self.assertIn(f"| {failed_step} | FAIL |", result.stdout)
                self.assertIn("| spec rules | FAIL |", result.stdout)

    @unittest.skipIf(WINDOWS, "new sleeps git diff gate is Unix-only in accept.sh")
    def test_shallow_clone_does_not_scan_empty_tree(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            origin = tmp_path / "origin"
            origin.mkdir()
            self._setup_sleep_gate_repo(origin)
            hist = origin / "crates" / "mare-cli" / "tests" / "suite" / "historical.rs"
            hist.parent.mkdir(parents=True)
            hist.write_text("fn old() {\n    std::thread::sleep(Duration::from_millis(5));\n}\n")

            subprocess.run(["git", "init", "-q", "-b", "main", str(origin)], check=True)
            subprocess.run(["git", "-C", str(origin), "config", "user.email", "test@example.com"], check=True)
            subprocess.run(["git", "-C", str(origin), "config", "user.name", "Test"], check=True)
            subprocess.run(["git", "-C", str(origin), "add", "."], check=True)
            subprocess.run(["git", "-C", str(origin), "commit", "-q", "-m", "historical sleep"], check=True)

            clean = origin / "crates" / "mare-cli" / "tests" / "suite" / "clean.rs"
            clean.write_text("fn clean() {}\n")
            subprocess.run(["git", "-C", str(origin), "add", "."], check=True)
            subprocess.run(["git", "-C", str(origin), "commit", "-q", "-m", "clean second commit"], check=True)

            shallow = tmp_path / "shallow"
            subprocess.run(
                ["git", "clone", "--depth", "1", f"file://{origin}", str(shallow)],
                check=True,
                capture_output=True,
            )

            env = dict(
                os.environ,
                HOME=shell_path(tmp_path / "home"),
                PATH=os.pathsep.join((str(shallow / "bin"), os.environ["PATH"])),
                CARGO_TARGET_DIR=shell_path(tmp_path / "target"),
                MARE_ACCEPT_MIN_FREE_GB="0",
            )
            env.pop("MARE_SLEEP_BASE", None)
            result = subprocess.run(
                ["sh", "scripts/accept.sh"],
                cwd=shallow,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            output = result.stdout + result.stderr
            self.assertEqual(result.returncode, 0, output)
            self.assertIn(": PARTIAL", output)
            self.assertIn("| new sleeps | n/a (", output)
            self.assertNotIn("historical.rs", output)

    @unittest.skipIf(WINDOWS, "new sleeps git diff gate is Unix-only in accept.sh")
    def test_release_mode_partial_exits_nonzero(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            commands = self._setup_sleep_gate_repo(root)
            (root / "scripts" / "check_seams.py").write_text(
                "import sys\n"
                'if "--verify-faux-absent" in sys.argv and any("faux-target" in a for a in sys.argv):\n'
                "    sys.exit(1)\n"
                "sys.exit(0)\n"
            )
            (root / "target" / "release").mkdir(parents=True)
            rel_mare = root / "target" / "release" / "mare"
            rel_mare.write_text("#!/bin/sh\nexit 0\n")
            rel_mare.chmod(0o755)

            subprocess.run(["git", "init", "-q", "-b", "main", str(root)], check=True)
            subprocess.run(["git", "-C", str(root), "config", "user.email", "test@example.com"], check=True)
            subprocess.run(["git", "-C", str(root), "config", "user.name", "Test"], check=True)
            (root / "README.md").write_text("c1\n")
            subprocess.run(["git", "-C", str(root), "add", "."], check=True)
            subprocess.run(["git", "-C", str(root), "commit", "-q", "-m", "c1"], check=True)
            (root / "README.md").write_text("c2\n")
            subprocess.run(["git", "-C", str(root), "add", "."], check=True)
            subprocess.run(["git", "-C", str(root), "commit", "-q", "-m", "c2"], check=True)

            env = dict(
                os.environ,
                HOME=shell_path(root / "home"),
                PATH=os.pathsep.join((str(commands), os.environ["PATH"])),
                CARGO_TARGET_DIR=shell_path(root / "target"),
                MARE_ACCEPT_MIN_FREE_GB="0",
            )
            env.pop("MARE_SLEEP_BASE", None)
            result = subprocess.run(
                ["sh", "scripts/accept.sh", "--release"],
                cwd=root,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            output = result.stdout + result.stderr
            self.assertIn("(release): PARTIAL", output)
            self.assertNotEqual(result.returncode, 0, output)

    @staticmethod
    def _extract_accept_job_lines(ci_text: str) -> list[str]:
        lines = ci_text.splitlines()
        accept_idx = None
        for idx, line in enumerate(lines):
            if line.strip() == "accept:" and line.startswith("  accept:"):
                accept_idx = idx
                break
        if accept_idx is None:
            raise AssertionError("accept job not found in .github/workflows/ci.yml")
        job_lines = []
        for line in lines[accept_idx + 1 :]:
            if line and not line.startswith(" ") and not line.startswith("#"):
                break
            if line.startswith("  ") and not line.startswith("    ") and line.strip() and not line.strip().startswith("#"):
                break
            job_lines.append(line)
        return job_lines

    def test_ci_accept_checkout_uses_full_history_and_workflow_dispatch_passes(self):
        ci_path = Path(__file__).resolve().parent.parent / ".github" / "workflows" / "ci.yml"
        job_lines = self._extract_accept_job_lines(ci_path.read_text(encoding="utf-8"))

        # Locate the actions/checkout step in accept job and verify fetch-depth: 0.
        checkout_block: list[str] = []
        in_checkout = False
        for line in job_lines:
            stripped = line.strip()
            if line.startswith("      - "):
                if in_checkout:
                    break
                if stripped.startswith("- uses: actions/checkout@"):
                    in_checkout = True
                    checkout_block.append(line)
            elif in_checkout:
                checkout_block.append(line)

        self.assertTrue(checkout_block, "accept job must have an actions/checkout step")
        has_fetch_depth_zero = any(
            line.split("#", 1)[0].strip() == "fetch-depth: 0" for line in checkout_block
        )
        self.assertTrue(
            has_fetch_depth_zero,
            "accept job actions/checkout must set fetch-depth: 0, got:\n" + "\n".join(checkout_block),
        )

        if WINDOWS:
            return

        # Extract the `Run release acceptance` shell script and exercise workflow_dispatch on main.
        run_lines: list[str] = []
        in_accept_step = False
        in_run_block = False
        run_indent = None
        for line in job_lines:
            if line.startswith("      - "):
                if in_accept_step:
                    break
                if line.strip() == "- name: Run release acceptance":
                    in_accept_step = True
                continue
            if not in_accept_step:
                continue
            if not in_run_block:
                if line.strip() == "run: |":
                    in_run_block = True
                continue
            if not line.strip():
                run_lines.append("")
                continue
            indent = len(line) - len(line.lstrip(" "))
            if run_indent is None:
                run_indent = indent
            if indent < run_indent:
                break
            run_lines.append(line[run_indent:])

        self.assertTrue(run_lines, "accept job must have a `Run release acceptance` run: | block")
        run_script = "\n".join(run_lines) + "\n"

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            origin = tmp_path / "origin"
            origin.mkdir()
            self._setup_sleep_gate_repo(origin)
            hist = origin / "crates" / "mare-cli" / "tests" / "suite" / "historical.rs"
            hist.parent.mkdir(parents=True)
            hist.write_text("fn old() {\n    std::thread::sleep(Duration::from_millis(5));\n}\n")

            subprocess.run(["git", "init", "-q", "-b", "main", str(origin)], check=True)
            subprocess.run(["git", "-C", str(origin), "config", "user.email", "test@example.com"], check=True)
            subprocess.run(["git", "-C", str(origin), "config", "user.name", "Test"], check=True)
            subprocess.run(["git", "-C", str(origin), "add", "."], check=True)
            subprocess.run(["git", "-C", str(origin), "commit", "-q", "-m", "historical sleep"], check=True)

            clean = origin / "crates" / "mare-cli" / "tests" / "suite" / "clean.rs"
            clean.write_text("fn clean() {}\n")
            subprocess.run(["git", "-C", str(origin), "add", "."], check=True)
            subprocess.run(["git", "-C", str(origin), "commit", "-q", "-m", "clean second commit"], check=True)

            cloned = tmp_path / "cloned"
            subprocess.run(
                ["git", "clone", f"file://{origin}", str(cloned)],
                check=True,
                capture_output=True,
            )
            (cloned / "scripts" / "check_seams.py").write_text(
                "import sys\n"
                'if "--verify-faux-absent" in sys.argv and any("faux-target" in a for a in sys.argv):\n'
                "    sys.exit(1)\n"
                "sys.exit(0)\n"
            )
            target_dir = tmp_path / "target"
            (target_dir / "release").mkdir(parents=True)
            rel_mare = target_dir / "release" / "mare"
            rel_mare.write_text("#!/bin/sh\nexit 0\n")
            rel_mare.chmod(0o755)

            env = dict(
                os.environ,
                HOME=shell_path(tmp_path / "home"),
                PATH=os.pathsep.join((str(cloned / "bin"), os.environ["PATH"])),
                CARGO_TARGET_DIR=shell_path(target_dir),
                MARE_ACCEPT_MIN_FREE_GB="0",
                PR_BASE_SHA="",
                PUSH_BEFORE_SHA="",
            )
            env.pop("MARE_SLEEP_BASE", None)
            result = subprocess.run(
                ["bash", "-c", run_script],
                cwd=cloned,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            output = result.stdout + result.stderr
            self.assertEqual(result.returncode, 0, output)
            self.assertIn("| new sleeps | pass", output)
            base_sha = subprocess.check_output(["git", "-C", str(cloned), "rev-parse", "HEAD~1"], text=True).strip()
            self.assertIn(f"scripts/check_lua_public_api.py --base {base_sha}", output)
            self.assertIn(f"scripts/check_core_literals.py --base {base_sha}", output)
            self.assertIn("(release): PASS", output)
            self.assertNotIn("PARTIAL", output)
            self.assertNotIn("historical.rs", output)

    @staticmethod
    def _win_kernel32():
        import ctypes
        from ctypes import wintypes

        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        kernel32.CreateJobObjectW.argtypes = [ctypes.c_void_p, ctypes.c_wchar_p]
        kernel32.CreateJobObjectW.restype = wintypes.HANDLE
        kernel32.SetInformationJobObject.argtypes = [
            wintypes.HANDLE,
            ctypes.c_int,
            ctypes.c_void_p,
            wintypes.DWORD,
        ]
        kernel32.SetInformationJobObject.restype = wintypes.BOOL
        kernel32.AssignProcessToJobObject.argtypes = [
            wintypes.HANDLE,
            wintypes.HANDLE,
        ]
        kernel32.AssignProcessToJobObject.restype = wintypes.BOOL
        kernel32.TerminateJobObject.argtypes = [
            wintypes.HANDLE,
            wintypes.UINT,
        ]
        kernel32.TerminateJobObject.restype = wintypes.BOOL
        kernel32.OpenProcess.argtypes = [
            wintypes.DWORD,
            wintypes.BOOL,
            wintypes.DWORD,
        ]
        kernel32.OpenProcess.restype = wintypes.HANDLE
        kernel32.WaitForSingleObject.argtypes = [
            wintypes.HANDLE,
            wintypes.DWORD,
        ]
        kernel32.WaitForSingleObject.restype = wintypes.DWORD
        kernel32.CloseHandle.argtypes = [wintypes.HANDLE]
        kernel32.CloseHandle.restype = wintypes.BOOL
        kernel32.SwitchToThread.argtypes = []
        kernel32.SwitchToThread.restype = wintypes.BOOL
        return kernel32

    @classmethod
    def _assign_win_job(cls, proc: subprocess.Popen[str]) -> int | None:
        import ctypes
        from ctypes import wintypes

        class _IoCounters(ctypes.Structure):
            _fields_ = [
                ("ReadOperationCount", ctypes.c_uint64),
                ("WriteOperationCount", ctypes.c_uint64),
                ("OtherOperationCount", ctypes.c_uint64),
                ("ReadTransferCount", ctypes.c_uint64),
                ("WriteTransferCount", ctypes.c_uint64),
                ("OtherTransferCount", ctypes.c_uint64),
            ]

        class _JobBasicLimit(ctypes.Structure):
            _fields_ = [
                ("PerProcessUserTimeLimit", ctypes.c_int64),
                ("PerJobUserTimeLimit", ctypes.c_int64),
                ("LimitFlags", wintypes.DWORD),
                ("MinimumWorkingSetSize", ctypes.c_size_t),
                ("MaximumWorkingSetSize", ctypes.c_size_t),
                ("ActiveProcessLimit", wintypes.DWORD),
                ("Affinity", ctypes.c_size_t),
                ("PriorityClass", wintypes.DWORD),
                ("SchedulingClass", wintypes.DWORD),
            ]

        class _JobExtendedLimit(ctypes.Structure):
            _fields_ = [
                ("BasicLimitInformation", _JobBasicLimit),
                ("IoInfo", _IoCounters),
                ("ProcessMemoryLimit", ctypes.c_size_t),
                ("JobMemoryLimit", ctypes.c_size_t),
                ("PeakProcessMemoryUsed", ctypes.c_size_t),
                ("PeakJobMemoryUsed", ctypes.c_size_t),
            ]

        kernel32 = cls._win_kernel32()
        job = kernel32.CreateJobObjectW(None, None)
        if not job:
            return None
        info = _JobExtendedLimit()
        info.BasicLimitInformation.LimitFlags = 0x00002000  # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        if not kernel32.SetInformationJobObject(
            job, 9, ctypes.byref(info), ctypes.sizeof(info)
        ):
            kernel32.CloseHandle(job)
            return None
        if not kernel32.AssignProcessToJobObject(job, int(proc._handle)):
            kernel32.CloseHandle(job)
            return None
        return int(job)

    @classmethod
    def _kill_proc_tree(
        cls, proc: subprocess.Popen[str], job_handle: int | None = None
    ) -> None:
        if not WINDOWS:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            return

        terminated = False
        if job_handle is not None:
            terminated = bool(cls._win_kernel32().TerminateJobObject(job_handle, 1))
        if not terminated:
            try:
                subprocess.run(
                    ["taskkill", "/T", "/F", "/PID", str(proc.pid)],
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    check=False,
                    timeout=5,
                )
            except (OSError, subprocess.TimeoutExpired):
                pass
        if proc.poll() is None:
            proc.kill()

    @classmethod
    def _is_pid_alive(cls, pid: int) -> bool:
        if not WINDOWS:
            try:
                os.kill(pid, 0)
                return True
            except ProcessLookupError:
                return False
            except PermissionError:
                return True

        import ctypes

        kernel32 = cls._win_kernel32()
        handle = kernel32.OpenProcess(0x00101000, False, pid)
        if not handle:
            return ctypes.get_last_error() == 5
        try:
            return kernel32.WaitForSingleObject(handle, 0) == 0x00000102
        finally:
            kernel32.CloseHandle(handle)

    def _run_concurrent_workers(
        self,
        cmds: list[list[str]],
        cwd: Path,
        envs: list[dict[str, str]],
        timeout: float = 60.0,
    ) -> list[tuple[int, str, str]]:
        procs: list[subprocess.Popen[str]] = []
        jobs: list[int | None] = []
        had_error = True
        popen_kwargs: dict[str, object] = {}
        if WINDOWS:
            popen_kwargs["creationflags"] = subprocess.CREATE_NEW_PROCESS_GROUP
        else:
            popen_kwargs["start_new_session"] = True
        try:
            for cmd, env in zip(cmds, envs):
                proc = subprocess.Popen(
                    cmd,
                    cwd=cwd,
                    env=env,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                    **popen_kwargs,
                )
                procs.append(proc)
                jobs.append(self._assign_win_job(proc) if WINDOWS else None)
            with concurrent.futures.ThreadPoolExecutor(max_workers=len(procs)) as pool:
                futures = [
                    pool.submit(proc.communicate, timeout=timeout) for proc in procs
                ]
                outputs = [future.result() for future in futures]
            had_error = False
            return [
                (proc.returncode, stdout, stderr)
                for proc, (stdout, stderr) in zip(procs, outputs)
            ]
        finally:
            for proc, job_handle in zip(procs, jobs):
                try:
                    if had_error or proc.poll() is None:
                        self._kill_proc_tree(proc, job_handle)
                        try:
                            proc.communicate(timeout=5)
                        except subprocess.TimeoutExpired:
                            self._kill_proc_tree(proc, job_handle)
                            for stream in (proc.stdout, proc.stderr):
                                if stream is not None:
                                    stream.close()
                            try:
                                proc.wait(timeout=5)
                            except subprocess.TimeoutExpired:
                                pass
                finally:
                    if job_handle is not None:
                        self._win_kernel32().CloseHandle(job_handle)

    def test_concurrent_runs_do_not_interfere_and_leave_no_tmp_residue(self):
        repo_root = Path(__file__).resolve().parents[1]
        system_tmp = native_path("/tmp")
        cmd = [
            sys.executable,
            "-m",
            "unittest",
            "scripts.test_accept.AcceptanceTempTests.test_short_disk_tmp_and_only_new_residue_fail",
        ]
        modes = ["isolated"]
        if not WINDOWS:
            modes.extend(["slash_tmp", "unset"])
        for mode in modes:
            with (
                self.subTest(mode=mode),
                tempfile.TemporaryDirectory(prefix="accept-conc-") as tmpdir,
                tempfile.TemporaryDirectory(prefix="accept-reg-") as regdir,
            ):
                tmpdir_path = Path(tmpdir)
                regdir_path = Path(regdir)
                worker_envs: list[dict[str, str]] = []
                reg_files: list[Path] = []
                for idx in range(2):
                    worker_env = dict(os.environ)
                    if mode == "isolated":
                        worker_env["TMPDIR"] = shell_path(tmpdir_path)
                        worker_env["TEMP"] = shell_path(tmpdir_path)
                        worker_env["TMP"] = shell_path(tmpdir_path)
                    elif mode == "slash_tmp":
                        worker_env["TMPDIR"] = "/tmp"
                        worker_env["TEMP"] = "/tmp"
                        worker_env["TMP"] = "/tmp"
                    else:
                        for key in ("TMPDIR", "TEMP", "TMP"):
                            worker_env.pop(key, None)
                    reg_file = regdir_path / f"worker-{idx}.txt"
                    worker_env["MARE_ACCEPT_TEST_TEMP_REGISTRY"] = str(reg_file)
                    worker_envs.append(worker_env)
                    reg_files.append(reg_file)

                results = self._run_concurrent_workers(
                    [cmd, cmd], repo_root, worker_envs, timeout=60.0
                )
                non_tmpfs = (
                    sys.platform.startswith("linux") and mode in ("slash_tmp", "unset")
                    and subprocess.check_output(["stat", "-f", "-c", "%T", str(system_tmp)], text=True).strip() != "tmpfs"
                )
                for idx, (rc, stdout, stderr) in enumerate(results):
                    if non_tmpfs:
                        self.assertNotEqual(rc, 0, f"worker {idx} ({mode}) accepted a non-tmpfs root")
                        self.assertIn("temporary root is not tmpfs", stdout + stderr)
                    else:
                        self.assertEqual(rc, 0, f"concurrent worker {idx} ({mode}) failed (rc={rc}):\n{stdout}\n{stderr}")
                registered_by_worker: list[list[Path]] = []
                for idx, reg_file in enumerate(reg_files):
                    self.assertTrue(reg_file.is_file(), f"worker {idx} ({mode}) did not record its temp dirs")
                    paths = [Path(line) for line in reg_file.read_text(encoding="utf-8").splitlines() if line]
                    self.assertTrue(paths, f"worker {idx} ({mode}) recorded empty temp dir list")
                    for recorded in paths:
                        self.assertFalse(recorded.exists(), f"worker {idx} ({mode}) left registered temp dir: {recorded}")
                    registered_by_worker.append(paths)
                self.assertTrue(
                    set(registered_by_worker[0]).isdisjoint(set(registered_by_worker[1])),
                    f"workers ({mode}) collided on temp dirs: {registered_by_worker}",
                )
                if mode == "isolated":
                    self.assertEqual(list(tmpdir_path.iterdir()), [], f"residue left in TMPDIR ({mode}): {list(tmpdir_path.iterdir())}")
                    expected_parent = tmpdir_path.resolve()
                    for recorded in registered_by_worker[0] + registered_by_worker[1]:
                        self.assertEqual(recorded.parent, expected_parent)
                elif system_tmp.is_dir():
                    expected_parent = system_tmp.resolve()
                    for recorded in registered_by_worker[0] + registered_by_worker[1]:
                        self.assertEqual(recorded.parent, expected_parent)

    @unittest.skipIf(WINDOWS, "/tmp prefix isolation check is Unix-specific")
    def test_concurrent_runs_ignore_unrelated_tmp_mare_accept_dirs(self):
        system_tmp = native_path("/tmp")
        if not system_tmp.is_dir():
            self.skipTest("/tmp does not exist")
        unrelated = Path(
            tempfile.mkdtemp(prefix="mare-accept-unrelated-", dir=str(system_tmp))
        )
        try:
            self.test_concurrent_runs_do_not_interfere_and_leave_no_tmp_residue()
        finally:
            shutil.rmtree(unrelated, ignore_errors=True)

    def test_concurrent_helper_enforces_timeout_on_full_pipe_and_reaps_on_spawn_error(
        self,
    ):
        repo_root = Path(__file__).resolve().parents[1]
        noisy_hang = [
            sys.executable,
            "-c",
            "import sys, time; sys.stdout.write('x' * 200000); sys.stdout.flush(); time.sleep(30)",
        ]
        with self.assertRaises(subprocess.TimeoutExpired):
            self._run_concurrent_workers(
                [noisy_hang, noisy_hang],
                repo_root,
                [dict(os.environ), dict(os.environ)],
                timeout=0.5,
            )
        with self.assertRaises(OSError):
            self._run_concurrent_workers(
                [
                    [sys.executable, "-c", "import time; time.sleep(30)"],
                    ["/nonexistent-mare-binary-for-cleanup-test"],
                ],
                repo_root,
                [dict(os.environ), dict(os.environ)],
                timeout=5.0,
            )

    def test_concurrent_helper_kills_descendants_holding_pipes_in_bounded_time(self):
        repo_root = Path(__file__).resolve().parents[1]
        with tempfile.TemporaryDirectory(prefix="accept-desc-") as tmpdir:
            pid_file = Path(tmpdir) / "descendant.pid"
            # Parent spawns a descendant that inherits stdout/stderr pipes and blocks,
            # then parent exits so only the descendant keeps the pipes open.
            parent_script = (
                "import subprocess, sys; "
                "child = subprocess.Popen([sys.executable, '-c', "
                "'import os, pathlib, threading; "
                "pathlib.Path(os.environ[\"MARE_DESC_PID_FILE\"]).write_text(str(os.getpid())); "
                "threading.Event().wait()']); "
                "sys.stdout.write('parent-done\\n'); sys.stdout.flush()"
            )
            desc_env = dict(os.environ, MARE_DESC_PID_FILE=str(pid_file))
            start = time.monotonic()
            with self.assertRaises(subprocess.TimeoutExpired):
                self._run_concurrent_workers(
                    [[sys.executable, "-c", parent_script]],
                    repo_root,
                    [desc_env],
                    timeout=0.8,
                )
            elapsed = time.monotonic() - start
            self.assertLess(
                elapsed,
                5.0,
                f"_run_concurrent_workers waited too long on pipe-holding descendant: {elapsed:.2f}s",
            )
            self.assertTrue(pid_file.is_file(), "descendant did not record its PID")
            descendant_pid = int(pid_file.read_text(encoding="utf-8").strip())
            reap_deadline = time.monotonic() + 2.0
            alive = True
            while time.monotonic() < reap_deadline:
                if not self._is_pid_alive(descendant_pid):
                    alive = False
                    break
                if WINDOWS:
                    self._win_kernel32().SwitchToThread()
                else:
                    os.sched_yield()
            self.assertFalse(
                alive, f"descendant process {descendant_pid} survived timeout cleanup"
            )


    @unittest.skipIf(WINDOWS, "POSIX process-group signals and chmod 0555 are Unix-only")
    def test_release_faux_target_cleaned_on_signal_interruption(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            scripts = root / "scripts"
            scripts.mkdir()
            shutil.copyfile(Path(__file__).with_name("accept.sh"), scripts / "accept.sh")
            (scripts / "check_seams.py").write_text("import sys; sys.exit(0)\n")

            commands = root / "bin"
            commands.mkdir()
            for name in (
                "cargo-nextest",
                "cargo-deny",
                "stylua",
                "lua-language-server",
                "ast-grep",
                "lua",
                "python3",
            ):
                cmd = commands / name
                cmd.write_text("#!/bin/sh\nexit 0\n")
                cmd.chmod(0o755)

            started_flag = root / "faux-started"
            cargo = commands / "cargo"
            cargo.write_text(
                "#!/bin/sh\n"
                'case "$*" in\n'
                '  *"--features faux"*)\n'
                '    mkdir -p "$CARGO_TARGET_DIR/release"\n'
                '    : > "$CARGO_TARGET_DIR/release/mare"\n'
                f'    : > "{shell_path(started_flag)}"\n'
                "    sleep 30\n"
                "    ;;\n"
                "esac\n"
                "exit 0\n"
            )
            cargo.chmod(0o755)

            target_dir = root / "target"
            (target_dir / "release").mkdir(parents=True)
            (target_dir / "release" / "mare").write_text("#!/bin/sh\nexit 0\n")

            env = dict(
                os.environ,
                HOME=shell_path(root / "home"),
                PATH=os.pathsep.join((str(commands), os.environ["PATH"])),
                CARGO_TARGET_DIR=shell_path(target_dir),
                MBX_DISABLE="1",
                MARE_ACCEPT_MIN_FREE_GB="0",
            )
            proc = subprocess.Popen(
                ["sh", "scripts/accept.sh", "--release", "--steps", "release faux absent", "--allow-no-git"],
                cwd=root,
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                start_new_session=True,
            )
            try:
                deadline = time.monotonic() + 5.0
                while not started_flag.exists() and time.monotonic() < deadline:
                    time.sleep(0.05)  # sleep-ok: polling subprocess flag file with 5s deadline
                self.assertTrue(started_flag.exists(), "faux cargo build did not start in time")
                os.killpg(proc.pid, signal.SIGTERM)
                stdout, stderr = proc.communicate(timeout=5)
            except Exception:
                proc.kill()
                proc.communicate()
                raise

            self.assertNotEqual(proc.returncode, 0, stdout + stderr)
            leftover = list(target_dir.glob("faux-target.*"))
            self.assertEqual(
                leftover,
                [],
                f"faux-target directory leaked after SIGTERM: {leftover}",
            )

    @unittest.skipIf(WINDOWS, "POSIX process-group signals are Unix-only")
    def test_release_faux_target_cleaned_when_signaled_at_creation(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            scripts = root / "scripts"
            scripts.mkdir()
            shutil.copyfile(Path(__file__).with_name("accept.sh"), scripts / "accept.sh")
            (scripts / "check_seams.py").write_text("import sys; sys.exit(0)\n")

            commands = root / "bin"
            commands.mkdir()
            for name in (
                "cargo",
                "cargo-nextest",
                "cargo-deny",
                "stylua",
                "lua-language-server",
                "ast-grep",
                "lua",
                "python3",
            ):
                cmd = commands / name
                cmd.write_text("#!/bin/sh\nexit 0\n")
                cmd.chmod(0o755)

            created_flag = root / "faux-created"
            for tool_name in ("mktemp", "mkdir"):
                real_tool = shutil.which(tool_name)
                self.assertIsNotNone(real_tool, f"{tool_name} must exist on PATH")
                wrapper = commands / tool_name
                wrapper.write_text(
                    "#!/bin/sh\n"
                    'faux_hit=0\n'
                    'for arg in "$@"; do\n'
                    '  case "$arg" in\n'
                    '    *faux-target.*) faux_hit=1 ;;\n'
                    '  esac\n'
                    'done\n'
                    'if [ "$faux_hit" -eq 1 ]; then\n'
                    f'  "{shell_path(real_tool)}" "$@" || exit $?\n'
                    f'  : > "{shell_path(created_flag)}"\n'
                    "  sleep 30\n"
                    "  exit 0\n"
                    "fi\n"
                    f'exec "{shell_path(real_tool)}" "$@"\n'
                )
                wrapper.chmod(0o755)

            target_dir = root / "target"
            (target_dir / "release").mkdir(parents=True)
            (target_dir / "release" / "mare").write_text("#!/bin/sh\nexit 0\n")

            env = dict(
                os.environ,
                HOME=shell_path(root / "home"),
                PATH=os.pathsep.join((str(commands), os.environ["PATH"])),
                CARGO_TARGET_DIR=shell_path(target_dir),
                MBX_DISABLE="1",
                MARE_ACCEPT_MIN_FREE_GB="0",
            )
            proc = subprocess.Popen(
                ["sh", "scripts/accept.sh", "--release", "--steps", "release faux absent", "--allow-no-git"],
                cwd=root,
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                start_new_session=True,
            )
            try:
                deadline = time.monotonic() + 5.0
                while not created_flag.exists() and time.monotonic() < deadline:
                    time.sleep(0.05)  # sleep-ok: polling subprocess flag file with 5s deadline
                self.assertTrue(created_flag.exists(), "faux-target directory was not created in time")
                os.killpg(proc.pid, signal.SIGTERM)
                stdout, stderr = proc.communicate(timeout=5)
            except Exception:
                proc.kill()
                proc.communicate()
                raise

            self.assertNotEqual(proc.returncode, 0, stdout + stderr)
            leftover = list(target_dir.glob("faux-target.*"))
            self.assertEqual(
                leftover,
                [],
                f"faux-target directory leaked when signaled at creation: {leftover}",
            )

    @unittest.skipIf(WINDOWS, "POSIX shell rm wrapper is Unix-only")
    def test_release_faux_target_rm_failure_fails_acceptance(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            scripts = root / "scripts"
            scripts.mkdir()
            shutil.copyfile(Path(__file__).with_name("accept.sh"), scripts / "accept.sh")
            (scripts / "check_seams.py").write_text(
                "import sys\n"
                "if '--verify-faux-absent' in sys.argv and 'faux-target.' in sys.argv[-1]:\n"
                "    sys.exit(1)\n"
                "sys.exit(0)\n"
            )

            commands = root / "bin"
            commands.mkdir()
            for name in (
                "cargo-nextest",
                "cargo-deny",
                "stylua",
                "lua-language-server",
                "ast-grep",
                "lua",
            ):
                cmd = commands / name
                cmd.write_text("#!/bin/sh\nexit 0\n")
                cmd.chmod(0o755)
            py_cmd = commands / "python3"
            py_cmd.write_text(f'#!/bin/sh\nexec "{shell_path(sys.executable)}" "$@"\n')
            py_cmd.chmod(0o755)

            real_rm = shutil.which("rm")
            self.assertIsNotNone(real_rm, "rm must exist on PATH")
            rm_cmd = commands / "rm"
            rm_cmd.write_text(
                "#!/bin/sh\n"
                'for arg in "$@"; do\n'
                '  case "$arg" in\n'
                '    *faux-target.*) exit 1 ;;\n'
                '  esac\n'
                'done\n'
                f'exec "{shell_path(real_rm)}" "$@"\n'
            )
            rm_cmd.chmod(0o755)

            cargo = commands / "cargo"
            cargo.write_text(
                "#!/bin/sh\n"
                'case "$*" in\n'
                '  *"--features faux"*)\n'
                '    mkdir -p "$CARGO_TARGET_DIR/release"\n'
                '    : > "$CARGO_TARGET_DIR/release/mare"\n'
                "    ;;\n"
                "esac\n"
                "exit 0\n"
            )
            cargo.chmod(0o755)

            target_dir = root / "target"
            (target_dir / "release").mkdir(parents=True)
            (target_dir / "release" / "mare").write_text("#!/bin/sh\nexit 0\n")

            env = dict(
                os.environ,
                HOME=shell_path(root / "home"),
                PATH=os.pathsep.join((str(commands), os.environ["PATH"])),
                CARGO_TARGET_DIR=shell_path(target_dir),
                MBX_DISABLE="1",
                MARE_ACCEPT_MIN_FREE_GB="0",
            )
            result = subprocess.run(
                ["sh", "scripts/accept.sh", "--release", "--steps", "release faux absent", "--allow-no-git"],
                cwd=root,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )

            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn("failed to remove faux target dir", result.stdout + result.stderr)

    @unittest.skipIf(WINDOWS, "POSIX shell mktemp wrapper is Unix-only")
    def test_release_faux_target_collision_does_not_delete_preexisting_dir(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            scripts = root / "scripts"
            scripts.mkdir()
            shutil.copyfile(Path(__file__).with_name("accept.sh"), scripts / "accept.sh")
            (scripts / "check_seams.py").write_text("import sys; sys.exit(0)\n")

            commands = root / "bin"
            commands.mkdir()
            for name in (
                "cargo",
                "cargo-nextest",
                "cargo-deny",
                "stylua",
                "lua-language-server",
                "ast-grep",
                "lua",
            ):
                cmd = commands / name
                cmd.write_text("#!/bin/sh\nexit 0\n")
                cmd.chmod(0o755)
            py_cmd = commands / "python3"
            py_cmd.write_text(f'#!/bin/sh\nexec "{shell_path(sys.executable)}" "$@"\n')
            py_cmd.chmod(0o755)

            real_mktemp = shutil.which("mktemp")
            self.assertIsNotNone(real_mktemp, "mktemp must exist on PATH")
            mktemp_cmd = commands / "mktemp"
            mktemp_cmd.write_text(
                "#!/bin/sh\n"
                'for arg in "$@"; do\n'
                '  case "$arg" in\n'
                '    *mare-accept.*)\n'
                '      dir="${arg%/*}/mare-accept.COLLIDE"\n'
                '      mkdir -p "$dir" || exit 1\n'
                '      chmod 700 "$dir" || exit 1\n'
                '      printf "%s\\n" "$dir"\n'
                "      exit 0\n"
                "      ;;\n"
                "  esac\n"
                "done\n"
                f'exec "{shell_path(real_mktemp)}" "$@"\n'
            )
            mktemp_cmd.chmod(0o755)

            target_dir = root / "target"
            (target_dir / "release").mkdir(parents=True)
            (target_dir / "release" / "mare").write_text("#!/bin/sh\nexit 0\n")

            colliding_dir = target_dir / "faux-target.COLLIDE"
            colliding_dir.mkdir(parents=True)
            sentinel = colliding_dir / "keep-me"
            sentinel.write_text("do-not-delete\n")

            env = dict(
                os.environ,
                HOME=shell_path(root / "home"),
                PATH=os.pathsep.join((str(commands), os.environ["PATH"])),
                CARGO_TARGET_DIR=shell_path(target_dir),
                MBX_DISABLE="1",
                MARE_ACCEPT_MIN_FREE_GB="0",
            )
            result = subprocess.run(
                ["sh", "scripts/accept.sh", "--release", "--steps", "release faux absent", "--allow-no-git"],
                cwd=root,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )

            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertTrue(colliding_dir.exists(), "pre-existing colliding directory was deleted")
            self.assertTrue(sentinel.exists(), "sentinel file inside pre-existing colliding directory was deleted")
            self.assertEqual(sentinel.read_text(), "do-not-delete\n")


class M8AndSnapshotGateTests(unittest.TestCase):
    def _setup_minimal_repo(self, root: Path, *, py_script: str = "#!/bin/sh\nexit 0\n"):
        scripts = root / "scripts"
        scripts.mkdir()
        shutil.copyfile(Path(__file__).with_name("accept.sh"), scripts / "accept.sh")
        commands = root / "bin"
        commands.mkdir()
        for name in ("cargo-nextest", "cargo-deny", "stylua", "lua-language-server", "ast-grep", "lua"):
            cmd = commands / name
            cmd.write_text("#!/bin/sh\nexit 0\n")
            cmd.chmod(0o755)
        cargo = commands / "cargo"
        cargo.write_text(
            "#!/bin/sh\n"
            'if [ "$1" = "nextest" ]; then\n'
            '  printf "INSTA=%s MARE=%s\\n" "${INSTA_UPDATE:-}" "${MARE_UPDATE_SNAPSHOTS:-}" >> "$COMMAND_LOG"\n'
            "fi\n"
            "exit 0\n"
        )
        cargo.chmod(0o755)
        py_cmd = commands / "python3"
        py_cmd.write_text(py_script)
        py_cmd.chmod(0o755)
        env = dict(
            os.environ,
            HOME=shell_path(root / "home"),
            PATH=os.pathsep.join((str(commands), os.environ["PATH"])),
            CARGO_TARGET_DIR=shell_path(root / "target"),
            MBX_DISABLE="1",
            MARE_ACCEPT_MIN_FREE_GB="0",
            COMMAND_LOG=shell_path(root / "commands"),
        )
        return env

    def test_nextest_exports_insta_update_no_even_when_outer_always(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            env = self._setup_minimal_repo(root)
            env["INSTA_UPDATE"] = "always"
            env["MARE_UPDATE_SNAPSHOTS"] = "always"
            result = subprocess.run(
                ["sh", "scripts/accept.sh", "--allow-no-git", "--steps", "nextest"],
                cwd=root,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
            invocations = (root / "commands").read_text().splitlines()
            self.assertIn("INSTA=no MARE=no", invocations)

    def test_pending_snapshots_blocks_stray_snap_new(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            env = self._setup_minimal_repo(root)
            clean = subprocess.run(
                ["sh", "scripts/accept.sh", "--allow-no-git", "--steps", "pending snapshots"],
                cwd=root,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertEqual(clean.returncode, 0, clean.stdout + clean.stderr)
            self.assertIn("| pending snapshots | pass |", clean.stdout)

            pending_file = root / "crates" / "mare-cli" / "tests" / "suite" / "snapshots" / "demo.snap.new"
            pending_file.parent.mkdir(parents=True)
            pending_file.write_text("pending\n")
            dirty = subprocess.run(
                ["sh", "scripts/accept.sh", "--allow-no-git", "--steps", "pending snapshots"],
                cwd=root,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertNotEqual(dirty.returncode, 0, dirty.stdout + dirty.stderr)
            self.assertIn("pending snapshot files (*.snap.new)", dirty.stdout + dirty.stderr)
            self.assertIn("| pending snapshots | FAIL |", dirty.stdout)

    def test_m8_concurrency_failure_blocks_acceptance(self):
        with tempfile.TemporaryDirectory() as root:
            root = Path(root)
            env = self._setup_minimal_repo(
                root,
                py_script=(
                    "#!/bin/sh\n"
                    'case "$*" in *"scripts/check_m8_concurrency.py"*) '
                    'echo "mock m8 concurrency violation" >&2; exit 1;; esac\n'
                    "exit 0\n"
                ),
            )
            result = subprocess.run(
                ["sh", "scripts/accept.sh", "--allow-no-git", "--steps", "m8 concurrency"],
                cwd=root,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertNotEqual(result.returncode, 0, result.stdout + result.stderr)
            self.assertIn("| m8 concurrency | FAIL |", result.stdout)

    def test_ui_ratchet_no_git_and_missing_main_preserve_partial(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            env = self._setup_minimal_repo(root)
            py_cmd = root / "bin" / "python3"
            py_cmd.write_text(
                "#!/bin/sh\n"
                'case "$1" in\n'
                '  scripts/check_ui_ratchet.py)\n'
                '    case " $* " in *" --self-test "*) exit 0;; esac\n'
                f'    exec "{sys.executable}" "$@"\n'
                "    ;;\n"
                "esac\n"
                "exit 0\n"
            )
            py_cmd.chmod(0o755)
            shutil.copyfile(
                Path(__file__).with_name("check_ui_ratchet.py"),
                root / "scripts" / "check_ui_ratchet.py",
            )
            (root / ".config").mkdir()
            (root / ".config" / "ui_ratchet.json").write_text('{"hardcoded_keys":{"max_keycode_by_file":{}}}\n')
            cargo = root / "bin" / "cargo"
            cargo.write_text(
                "#!/bin/sh\n"
                'case "$1" in build*) b="$CARGO_TARGET_DIR/debug/mare"; mkdir -p "${b%/*}"; '
                'printf "#!/bin/sh\\nexit 0\\n" >"$b"; chmod +x "$b"; '
                'printf \'{"reason":"compiler-artifact","target":{"kind":["bin"],"crate_types":["bin"],"name":"mare"},"executable":"%s"}\\n\' "$b";; esac\n'
                "exit 0\n"
            )
            cargo.chmod(0o755)
            (root / "scripts" / "check_new_sleeps.py").write_text("import sys; sys.exit(0)\n")
            (root / "scripts" / "check_test_flags.sh").write_text("exit 0\n")
            (root / "scripts" / "check_no_js_in_tests.sh").write_text("exit 0\n")
            env.pop("MARE_UI_RATCHET_BASE", None)
            env.pop("MARE_SLEEP_BASE", None)

            # 1) Without .git and without --allow-no-git fails on ui ratchet lint
            fail_no_git = subprocess.run(
                ["sh", "scripts/accept.sh", "--steps", "ui ratchet lint"],
                cwd=root,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            self.assertNotEqual(fail_no_git.returncode, 0, fail_no_git.stdout + fail_no_git.stderr)
            self.assertIn("| ui ratchet lint | FAIL (no .git) |", fail_no_git.stdout)

            # 2) Full accept (no --steps) on a single-commit feature branch without main/origin/main:
            #    new sleeps resolves empty tree on root commit and passes, so ui ratchet lint alone sets partial=1.
            subprocess.run(["git", "init", "-q", "-b", "feature", str(root)], check=True)
            subprocess.run(["git", "-C", str(root), "config", "user.email", "test@example.com"], check=True)
            subprocess.run(["git", "-C", str(root), "config", "user.name", "Test"], check=True)
            subprocess.run(["git", "-C", str(root), "config", "commit.gpgsign", "false"], check=True)
            subprocess.run(["git", "-C", str(root), "add", "."], check=True)
            subprocess.run(["git", "-C", str(root), "commit", "-q", "-m", "init"], check=True)

            (root / "legacy-tmp").mkdir()
            full_missing_main = subprocess.run(
                [
                    "sh",
                    "scripts/accept.sh",
                    "--selftest-legacy-tmp-dir",
                    shell_path(root / "legacy-tmp"),
                ],
                cwd=root,
                check=False,
                env=env,
                capture_output=True,
                text=True,
                timeout=15,
            )
            out_missing = full_missing_main.stdout + full_missing_main.stderr
            self.assertEqual(full_missing_main.returncode, 0, out_missing)
            self.assertIn("| ui ratchet lint | n/a (unable to resolve main or origin/main; set MARE_UI_RATCHET_BASE) |", out_missing)
            self.assertIn(": PARTIAL", out_missing)
            self.assertNotIn(": PASS", out_missing)


if __name__ == "__main__":
    unittest.main()
