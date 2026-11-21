#!/usr/bin/env python3
"""Exercise the nextest home wrapper without running Cargo or touching the user's home."""

import json
import os
import select
import signal
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

import nextest_test_home

WRAPPER = Path(__file__).with_name("nextest_test_home.py")


class TestHomeWrapper(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(
            prefix="mare-wrapper-tests-", dir=os.environ.get("MARE_TMPDIR")
        )
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.parent = self.root / "tmp"
        self.parent.mkdir()
        self.fake_home = self.root / "fake-user"
        self.fake_home.mkdir()
        self.env = os.environ.copy()
        self.env.update(
            {
                "HOME": str(self.fake_home),
                "USERPROFILE": str(self.fake_home),
                "MARE_HOME": str(self.fake_home / "mare"),
                "MARE_TMPDIR": str(self.parent),
                "TMPDIR": str(self.parent),
                "CARGO_HOME": str(self.root / "cargo"),
                "RUSTUP_HOME": str(self.root / "rustup"),
            }
        )

    def run_wrapper(self, *args, env=None):
        return subprocess.run(
            [sys.executable, str(WRAPPER), *args],
            env=self.env if env is None else env,
            capture_output=True,
            check=False,
            timeout=15,
        )

    def test_arguments_environment_output_and_exit_are_forwarded(self):
        code = """
import json, os, pathlib, sys
p = pathlib.Path(os.environ['MARE_HOME'])
keys = ['HOME', 'USERPROFILE', 'MARE_HOME', 'XDG_STATE_HOME', 'XDG_CONFIG_HOME',
        'XDG_DATA_HOME', 'XDG_CACHE_HOME', 'CARGO_HOME', 'RUSTUP_HOME', 'TMPDIR']
print(json.dumps({'args':sys.argv[1:], 'env':{k:os.environ[k] for k in keys},
                  'mode':p.parent.stat().st_mode & 0o777}), flush=True)
sys.stderr.buffer.write(b'stderr marker\\n')
sys.exit(17)
"""
        result = self.run_wrapper(sys.executable, "-c", code, "spaces and quotes", "µ")
        self.assertEqual(result.returncode, 17, result.stderr)
        self.assertEqual(result.stderr, b"stderr marker\n")
        obj = json.loads(result.stdout)
        self.assertEqual(obj["args"], ["spaces and quotes", "µ"])
        actual = obj["env"]
        root = Path(actual["MARE_HOME"]).parent
        self.assertEqual(root.parent, self.parent)
        for name, directory in [
            ("MARE_HOME", "mare"),
            ("HOME", "home"),
            ("USERPROFILE", "home"),
            ("XDG_STATE_HOME", "xdg-state"),
            ("XDG_CONFIG_HOME", "xdg-config"),
            ("XDG_DATA_HOME", "xdg-data"),
            ("XDG_CACHE_HOME", "xdg-cache"),
        ]:
            self.assertEqual(Path(actual[name]), root / directory)
        for name in ("TMPDIR", "CARGO_HOME", "RUSTUP_HOME"):
            self.assertEqual(actual[name], self.env[name])
        if os.name != "nt":
            self.assertEqual(obj["mode"], 0o700)
        self.assertFalse(root.exists(), "wrapper must remove its own root")

    def test_fake_user_state_is_not_read_or_overwritten(self):
        fake = self.fake_home / "mare"
        names = [
            "state/state.json",
            "state/trust.json",
            "config/auth.json",
            "state/host/token",
        ]
        before = {}
        for name in names:
            path = fake / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(b"fake user sentinel")
            info = path.stat()
            before[name] = (path.read_bytes(), info.st_ino, info.st_mtime_ns)
        code = """
import os, pathlib
root = pathlib.Path(os.environ['MARE_HOME'])
for name in ['state/state.json', 'state/trust.json', 'config/auth.json', 'state/host/token']:
    path = root / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text('test state')
"""
        result = self.run_wrapper(sys.executable, "-c", code)
        self.assertEqual(result.returncode, 0, result.stderr)
        for name in names:
            path = fake / name
            info = path.stat()
            self.assertEqual(
                (path.read_bytes(), info.st_ino, info.st_mtime_ns), before[name], name
            )

    def test_rejects_missing_command_and_nonabsolute_or_sensitive_temp_root(self):
        self.assertNotEqual(self.run_wrapper().returncode, 0)
        self.assertNotEqual(
            self.run_wrapper(str(self.root / "missing-program")).returncode, 0
        )
        env = dict(self.env, MARE_TMPDIR="relative-temp")
        self.assertNotEqual(
            self.run_wrapper(sys.executable, "-c", "pass", env=env).returncode, 0
        )
        sensitive = self.fake_home / ".local" / "state" / "mare"
        sensitive.mkdir(parents=True)
        env = dict(self.env, MARE_TMPDIR=str(sensitive))
        self.assertNotEqual(
            self.run_wrapper(sys.executable, "-c", "pass", env=env).returncode, 0
        )
        env = dict(self.env, MARE_TMPDIR=str(self.root / "does-not-exist"))
        self.assertNotEqual(
            self.run_wrapper(sys.executable, "-c", "pass", env=env).returncode, 0
        )

    def test_unset_toolchain_homes_keep_their_original_defaults(self):
        env = self.env.copy()
        env.pop("CARGO_HOME")
        env.pop("RUSTUP_HOME")
        code = "import json,os; print(json.dumps([os.environ['CARGO_HOME'],os.environ['RUSTUP_HOME']]))"
        result = self.run_wrapper(sys.executable, "-c", code, env=env)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            json.loads(result.stdout),
            [str(self.fake_home / ".cargo"), str(self.fake_home / ".rustup")],
        )

    def test_temporary_parent_cannot_be_inside_system_home_state(self):
        real = self.root / "simulated-system-home"
        sensitive = real / ".local" / "state" / "mare"
        sensitive.mkdir(parents=True)
        env = dict(self.env, MARE_TMPDIR=str(sensitive))
        with (
            mock.patch.object(
                nextest_test_home, "_system_home", return_value=real, create=True
            ),
            self.assertRaises(ValueError),
        ):
            nextest_test_home._temp_parent(env)

    @unittest.skipIf(
        os.name == "nt", "symlink replacement fixture requires POSIX symlink creation"
    )
    def test_replaced_root_does_not_delete_an_external_directory(self):
        victim = self.root / "victim"
        victim.mkdir()
        sentinel = victim / "sentinel"
        sentinel.write_text("keep", encoding="utf-8")
        code = """
import os, pathlib, sys
root = pathlib.Path(os.environ['MARE_HOME']).parent
root.rename(root.with_name(root.name + '-moved'))
root.symlink_to(sys.argv[1], target_is_directory=True)
"""
        result = self.run_wrapper(sys.executable, "-c", code, str(victim))
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(sentinel.read_text(encoding="utf-8"), "keep")

    def test_replaced_directory_with_new_inode_is_not_deleted(self):
        code = """
import os, pathlib
root = pathlib.Path(os.environ['MARE_HOME']).parent
root.rename(root.with_name(root.name + '-moved'))
root.mkdir()
(root / 'sentinel').write_text('keep')
print(root)
"""
        result = self.run_wrapper(sys.executable, "-c", code)
        self.assertNotEqual(result.returncode, 0)
        replacement = Path(result.stdout.decode().strip())
        self.assertEqual((replacement / "sentinel").read_text(encoding="utf-8"), "keep")

    def test_unverified_target_runner_fails_closed(self):
        marker = self.root / "runner-was-executed"
        env = dict(
            self.env, NEXTEST_VERSION="0.9.152", NEXTEST_BINARY_ID="fixture::target"
        )
        code = "import pathlib,sys; pathlib.Path(sys.argv[1]).write_text('ran')"
        result = self.run_wrapper(sys.executable, "-c", code, str(marker), env=env)
        self.assertNotEqual(result.returncode, 0, "an unverified runner must not start")
        self.assertFalse(marker.exists())

    def test_cross_platform_binary_fails_closed(self):
        binary = self.root / (
            "target-0123456789abcdef.exe"
            if os.name == "nt"
            else "target-0123456789abcdef"
        )
        binary.write_bytes(b"\x7fELF" if os.name == "nt" else b"MZ\x00\x00")
        binary.chmod(0o700)
        env = dict(
            self.env, NEXTEST_VERSION="0.9.152", NEXTEST_BINARY_ID="fixture::target"
        )
        result = self.run_wrapper(str(binary), env=env)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn(b"cross-platform test binary", result.stderr)

    def test_windows_acl_validation_rejects_unknown_or_broad_access(self):
        validate = nextest_test_home._validate_windows_dacl
        canonical = lambda sid: sid
        owner, user = "S-1-5-21-user", "S-1-5-21-user"
        validate(
            "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;S-1-5-21-user)",
            user,
            owner,
            canonical,
        )
        for dacl in [
            "D:NO_ACCESS_CONTROL",
            "D:(A;OICI;FR;;;WD)",
            "D:(A;IO;FR;;;WD)",
            "D:(OA;;FR;;;WD)",
            "D:(XA;;FR;;;WD;(TRUE))",
        ]:
            with self.subTest(dacl=dacl), self.assertRaises(ValueError):
                validate(dacl, user, owner, canonical)
        with self.assertRaises(ValueError):
            validate("D:(A;;FA;;;OW)", user, "S-1-5-21-other", canonical)

    def test_concurrent_and_subsequent_invocations_get_distinct_roots(self):
        code = "import os,sys; print(os.environ['MARE_HOME'], flush=True); sys.stdin.readline()"

        def start():
            return subprocess.Popen(
                [sys.executable, str(WRAPPER), sys.executable, "-c", code],
                env=self.env,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            )

        one, two = start(), start()
        try:
            roots = [
                Path(p.stdout.readline().decode().strip()).parent for p in (one, two)
            ]
            self.assertNotEqual(roots[0], roots[1])
            self.assertTrue(all(root.is_dir() for root in roots))
            for p in (one, two):
                p.stdin.write(b"\n")
                p.stdin.flush()
            for p in (one, two):
                self.assertEqual(p.wait(timeout=10), 0, p.stderr.read())
            self.assertTrue(all(not root.exists() for root in roots))
        finally:
            for p in (one, two):
                if p.poll() is None:
                    p.kill()
                    p.wait()
                for stream in (p.stdin, p.stdout, p.stderr):
                    stream.close()
        third = self.run_wrapper(
            sys.executable, "-c", "import os; print(os.environ['MARE_HOME'])"
        )
        self.assertEqual(third.returncode, 0, third.stderr)
        self.assertNotIn(Path(third.stdout.decode().strip()).parent, roots)

    def test_doctest_driver_isolates_merged_examples_and_preserves_failures(self):
        crate = self.root / "doc-fixture"
        (crate / "src").mkdir(parents=True)
        (crate / "Cargo.toml").write_text(
            '[package]\nname = "home-doctest-fixture"\nversion = "0.1.0"\nedition = "2024"\n',
            encoding="utf-8",
        )
        record = self.root / "doc-roots"
        snippet = (
            "//! use std::io::Write;\n"
            "//! writeln!(std::fs::OpenOptions::new().create(true).append(true).open("
            'std::env::var("DOC_PROBE_RECORD").unwrap()).unwrap(), "{}", '
            'std::env::var("MARE_HOME").unwrap()).unwrap();\n'
        )
        src = crate / "src" / "lib.rs"
        src.write_text(
            "//! ```\n" + snippet + "//! ```\n//! ```ignore\n//! panic!();\n//! ```\n"
            "//! ```\n" + snippet + "//! ```\n"
            '//! ```should_panic\n//! panic!("expected");\n//! ```\n'
            '//! ```compile_fail\n//! let _: u32 = "not a number";\n//! ```\n',
            encoding="utf-8",
        )
        env = dict(
            self.env,
            DOC_PROBE_RECORD=str(record),
            MARE_DOC_SLOT_HOME=os.environ.get("HOME", ""),
        )
        for key, default in [("CARGO_HOME", ".cargo"), ("RUSTUP_HOME", ".rustup")]:
            env[key] = os.environ.get(key) or str(
                Path(os.environ.get("HOME") or os.environ["USERPROFILE"]) / default
            )
        result = subprocess.run(
            [
                sys.executable,
                str(WRAPPER),
                "--doc",
                "--manifest-path",
                str(crate / "Cargo.toml"),
            ],
            env=env,
            capture_output=True,
            check=False,
            timeout=120,
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        roots = record.read_text(encoding="utf-8").splitlines()
        self.assertEqual(len(roots), 2, roots)
        self.assertEqual(len(set(roots)), 2, roots)
        self.assertTrue(all(not Path(root).exists() for root in roots))
        src.write_text(
            '//! ```\n//! panic!("doctest failure must propagate");\n//! ```\n',
            encoding="utf-8",
        )
        failed = subprocess.run(
            [
                sys.executable,
                str(WRAPPER),
                "--doc",
                "--manifest-path",
                str(crate / "Cargo.toml"),
            ],
            env=env,
            capture_output=True,
            check=False,
            timeout=120,
        )
        self.assertNotEqual(failed.returncode, 0, failed.stdout + failed.stderr)
        self.assertIn(b"doctest failure must propagate", failed.stdout + failed.stderr)

    @unittest.skipIf(os.name == "nt", "POSIX signal forwarding")
    def test_doctest_driver_forwards_termination_and_cleans_up(self):
        fake_cargo = self.root / "fake-cargo"
        marker = self.root / "doc-signal"
        fake_cargo.write_text(
            f"#!{sys.executable}\n"
            "import os,pathlib,signal,sys\n"
            "def stop(sig, frame):\n"
            "    pathlib.Path(os.environ['DOC_SIGNAL_MARKER']).write_text(str(sig))\n"
            "    sys.exit(128 + sig)\n"
            "signal.signal(signal.SIGTERM, stop)\n"
            "print(os.environ['MARE_HOME'], file=sys.stderr, flush=True)\n"
            "signal.pause()\n",
            encoding="utf-8",
        )
        fake_cargo.chmod(0o700)
        env = dict(
            self.env, MARE_DOC_CARGO=str(fake_cargo), DOC_SIGNAL_MARKER=str(marker)
        )
        p = subprocess.Popen(
            [sys.executable, str(WRAPPER), "--doc"],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        try:
            self.assertTrue(
                select.select([p.stderr], [], [], 10)[0], "doctest child did not start"
            )
            root = Path(p.stderr.readline().decode().strip()).parent
            p.send_signal(signal.SIGTERM)
            self.assertEqual(p.wait(timeout=10), -signal.SIGTERM)
            self.assertEqual(marker.read_text(), str(signal.SIGTERM))
            self.assertFalse(root.exists())
        finally:
            if p.poll() is None:
                p.kill()
                p.wait()
            p.stdout.close()
            p.stderr.close()

    @unittest.skipIf(os.name == "nt", "POSIX signal forwarding")
    def test_termination_reaches_child_and_cleans_up(self):
        marker = self.root / "child-received-signal"
        code = """
import os, pathlib, signal, sys
def stop(signum, frame):
    pathlib.Path(sys.argv[1]).write_text(str(signum))
    sys.exit(128 + signum)
signal.signal(signal.SIGTERM, stop)
print(os.environ['MARE_HOME'], flush=True)
signal.pause()
"""
        p = subprocess.Popen(
            [sys.executable, str(WRAPPER), sys.executable, "-c", code, str(marker)],
            env=self.env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        try:
            root = Path(p.stdout.readline().decode().strip()).parent
            p.send_signal(signal.SIGTERM)
            self.assertEqual(p.wait(timeout=10), -signal.SIGTERM)
            self.assertEqual(marker.read_text(), str(signal.SIGTERM))
            self.assertFalse(root.exists())
        finally:
            if p.poll() is None:
                p.kill()
                p.wait()
            p.stdout.close()
            p.stderr.close()

    @unittest.skipIf(os.name == "nt", "POSIX signal forwarding")
    def test_repeated_termination_signals_reach_the_child(self):
        code = """
import os, signal, sys
count = 0
def stop(signum, frame):
    global count
    count += 1
    print('signal', count, flush=True)
    if count == 2: sys.exit(128 + signum)
signal.signal(signal.SIGTERM, stop)
print(os.getpid(), os.environ['MARE_HOME'], flush=True)
while True: signal.pause()
"""
        p = subprocess.Popen(
            [sys.executable, str(WRAPPER), sys.executable, "-c", code],
            env=self.env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        )
        child_pid = None
        try:
            self.assertTrue(
                select.select([p.stdout], [], [], 10)[0], "child did not start"
            )
            pid, home = p.stdout.readline().decode().split()
            child_pid = int(pid)
            p.send_signal(signal.SIGTERM)
            self.assertTrue(
                select.select([p.stdout], [], [], 5)[0],
                "first signal did not reach child",
            )
            self.assertEqual(p.stdout.readline().strip(), b"signal 1")
            p.send_signal(signal.SIGTERM)
            self.assertEqual(p.wait(timeout=5), -signal.SIGTERM)
            self.assertEqual(p.stdout.readline().strip(), b"signal 2")
            self.assertFalse(Path(home).parent.exists())
        finally:
            if p.poll() is None:
                if child_pid is not None:
                    try:
                        os.kill(child_pid, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                p.kill()
                p.wait()
            p.stdout.close()
            p.stderr.close()


if __name__ == "__main__":
    unittest.main()
