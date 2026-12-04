#!/usr/bin/env python3
"""Verify the generated NUR Nix derivation end-to-end (packaging, wrapper, clean-PATH git fallback).

Stdlib-only. Supports `--self-test` (offline unit tests) and `--mare-bin <path>`
(builds the generated `nur/default.nix` with `nix-build` and runs `mare plugin sync`
with `PATH=/nonexistent`).
"""

from __future__ import annotations

import argparse
import hashlib
import os
import pathlib
import platform
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile
import unittest

REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT / "scripts"))
import release_manifests  # noqa: E402

SYSTEM_TO_TARGET = {
    "x86_64-linux": ("x86_64-unknown-linux-musl", ".tar.gz"),
    "aarch64-linux": ("aarch64-unknown-linux-musl", ".tar.gz"),
    "x86_64-darwin": ("x86_64-apple-darwin", ".tar.gz"),
    "aarch64-darwin": ("aarch64-apple-darwin", ".tar.gz"),
}

ALL_ARCHIVE_TEMPLATES = (
    "mare-{tag}-x86_64-apple-darwin.tar.gz",
    "mare-{tag}-aarch64-apple-darwin.tar.gz",
    "mare-{tag}-x86_64-unknown-linux-musl.tar.gz",
    "mare-{tag}-aarch64-unknown-linux-musl.tar.gz",
    "mare-{tag}-x86_64-pc-windows-msvc.zip",
    "mare-{tag}-aarch64-pc-windows-msvc.zip",
)


def detect_nix_system() -> str:
    sys_name = platform.system()
    machine = platform.machine().lower()
    if machine in ("amd64", "x86_64"):
        arch = "x86_64"
    elif machine in ("arm64", "aarch64"):
        arch = "aarch64"
    else:
        raise RuntimeError(f"unsupported architecture for NUR test: {machine!r}")

    if sys_name == "Linux":
        return f"{arch}-linux"
    if sys_name == "Darwin":
        return f"{arch}-darwin"
    raise RuntimeError(f"unsupported OS for NUR test: {sys_name!r}")


def resolve_unwrapped_mare_bin(mare_bin: pathlib.Path) -> pathlib.Path:
    """Return the unwrapped binary if `mare_bin` is a Nix `makeBinaryWrapper` wrapper.

    `nix build .#mare` replaces `$out/bin/mare` with a binary wrapper pointing at
    `.mare-wrapped`. Staging the unwrapped ELF binary ensures the NUR derivation's
    own `wrapProgram ... --suffix PATH : git` is genuinely exercised.
    """
    resolved = mare_bin.resolve()
    if not resolved.is_file():
        raise FileNotFoundError(f"mare binary not found: {mare_bin}")
    wrapped_sibling = resolved.parent / f".{resolved.name}-wrapped"
    if wrapped_sibling.is_file():
        return wrapped_sibling
    return resolved


def stage_nur_archive_and_manifest(
    *,
    repo_root: pathlib.Path,
    mare_bin: pathlib.Path,
    work_dir: pathlib.Path,
    nix_system: str,
    version: str = "0.0.0-test",
) -> dict[str, str]:
    """Create a staged release tarball + checksums.txt and run `generate_manifests`."""
    if nix_system not in SYSTEM_TO_TARGET:
        raise ValueError(f"unsupported Nix system: {nix_system!r}")
    target_triple, suffix = SYSTEM_TO_TARGET[nix_system]
    tag = f"v{version}"
    asset_dir = f"mare-{tag}-{target_triple}"
    asset_name = f"{asset_dir}{suffix}"

    stage_root = work_dir / "stage" / asset_dir
    (stage_root / "licenses").mkdir(parents=True, exist_ok=True)

    unwrapped_bin = resolve_unwrapped_mare_bin(mare_bin)
    dst_bin = stage_root / "mare"
    shutil.copy2(unwrapped_bin, dst_bin)
    dst_bin.chmod(dst_bin.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)

    for rel_src, rel_dst in (
        ("LICENSE", "LICENSE"),
        ("THIRD_PARTY_NOTICES.md", "THIRD_PARTY_NOTICES.md"),
        ("README.md", "README.md"),
        ("crates/mare-kernel/lua/cordis/LICENSE", "licenses/cordis-LICENSE"),
    ):
        src = repo_root / rel_src
        if not src.is_file():
            raise FileNotFoundError(f"required release file missing: {src}")
        shutil.copy2(src, stage_root / rel_dst)

    rust_notices = repo_root / "licenses" / "RUST-THIRD-PARTY-NOTICES.txt"
    dst_rust_notices = stage_root / "licenses" / "RUST-THIRD-PARTY-NOTICES.txt"
    if rust_notices.is_file():
        shutil.copy2(rust_notices, dst_rust_notices)
    else:
        dst_rust_notices.write_text(
            "Synthetic Rust third-party notices for NUR derivation verification.\n",
            encoding="utf-8",
        )

    types_src = repo_root / "crates" / "mare-plugin" / "preset" / "types"
    if not types_src.is_dir():
        raise FileNotFoundError(f"required types directory missing: {types_src}")
    shutil.copytree(types_src, stage_root / "types")

    dist_dir = work_dir / "dist"
    dist_dir.mkdir(parents=True, exist_ok=True)
    tarball_path = dist_dir / asset_name
    with tarfile.open(tarball_path, "w:gz") as tf:
        tf.add(stage_root, arcname=asset_dir)

    archive_sha256 = hashlib.sha256(tarball_path.read_bytes()).hexdigest()
    checksum_lines = []
    for idx, tmpl in enumerate(ALL_ARCHIVE_TEMPLATES):
        name = tmpl.format(tag=tag)
        digest = archive_sha256 if name == asset_name else hashlib.sha256(f"{idx}:{name}".encode()).hexdigest()
        checksum_lines.append(f"{digest}  {name}")
    (dist_dir / "checksums.txt").write_text("\n".join(checksum_lines) + "\n", encoding="utf-8")

    manifests_dir = work_dir / "manifests"
    release_manifests.generate_manifests(
        tag=tag,
        version=version,
        dist_dir=dist_dir,
        manifests_dir=manifests_dir,
        existing_tags=[],
    )

    default_nix = manifests_dir / "nur" / "default.nix"
    if not default_nix.is_file():
        raise RuntimeError(f"generate_manifests did not produce {default_nix}")

    expected_url = f"https://github.com/signalridge/mare/releases/download/{tag}/{asset_name}"
    return {
        "version": version,
        "tag": tag,
        "nix_system": nix_system,
        "asset_name": asset_name,
        "tarball_path": str(tarball_path),
        "sha256": archive_sha256,
        "expected_url": expected_url,
        "default_nix": str(default_nix),
        "unwrapped_bin": str(unwrapped_bin),
    }


def nix_escape(value: str) -> str:
    return value.replace("\\", "\\\\").replace('"', '\\"').replace("${", "\\${")


def render_build_wrapper_nix(
    *,
    nixpkgs_path: str,
    default_nix: str,
    expected_url: str,
    expected_sha256: str,
    tarball_path: str,
) -> str:
    """Render a Nix expression calling the generated `nur/default.nix` with local `builtins.fetchurl`."""
    return f"""let
  pkgs = import "{nix_escape(nixpkgs_path)}" {{ }};
  expectedUrl = "{nix_escape(expected_url)}";
  expectedSha256 = "{nix_escape(expected_sha256)}";
  localArchive = builtins.fetchurl {{
    url = "file://{nix_escape(tarball_path)}";
    sha256 = expectedSha256;
  }};
  localFetchurl = {{ url, sha256 }}:
    if url != expectedUrl then
      throw "unexpected NUR fetchurl url: ${{url}} (expected ${{expectedUrl}})"
    else if sha256 != expectedSha256 then
      throw "unexpected NUR fetchurl sha256: ${{sha256}} (expected ${{expectedSha256}})"
    else
      localArchive;
in
pkgs.callPackage "{nix_escape(default_nix)}" {{
  fetchurl = localFetchurl;
}}
"""


def resolve_nixpkgs_path(explicit: str | None = None) -> str:
    if explicit:
        return explicit
    env_val = os.environ.get("NIXPKGS_PATH")
    if env_val:
        return env_val
    for cmd in (
        ["nix", "eval", "--offline", "--raw", "nixpkgs#path"],
        ["nix", "eval", "--raw", "nixpkgs#path"],
    ):
        proc = subprocess.run(cmd, cwd=REPO_ROOT, capture_output=True, text=True, check=False)
        if proc.returncode == 0 and proc.stdout.strip():
            return proc.stdout.strip()
    raise RuntimeError("unable to resolve nixpkgs#path via `nix eval`; pass --nixpkgs or set NIXPKGS_PATH")


def run_cmd(cmd: list[str], *, env: dict[str, str] | None = None, cwd: pathlib.Path | None = None) -> subprocess.CompletedProcess[str]:
    proc = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        raise RuntimeError(
            f"command failed (rc={proc.returncode}): {' '.join(cmd)}\n"
            f"stdout:\n{proc.stdout}\n"
            f"stderr:\n{proc.stderr}"
        )
    return proc


def verify_nur_derivation(mare_bin: pathlib.Path, *, nixpkgs_path: str | None = None) -> None:
    nix_system = detect_nix_system()
    resolved_nixpkgs = resolve_nixpkgs_path(nixpkgs_path)

    with tempfile.TemporaryDirectory(prefix="mare-nur-verify-") as td:
        work_dir = pathlib.Path(td)
        staged = stage_nur_archive_and_manifest(
            repo_root=REPO_ROOT,
            mare_bin=mare_bin,
            work_dir=work_dir,
            nix_system=nix_system,
        )

        wrapper_nix = work_dir / "build-nur.nix"
        wrapper_nix.write_text(
            render_build_wrapper_nix(
                nixpkgs_path=resolved_nixpkgs,
                default_nix=staged["default_nix"],
                expected_url=staged["expected_url"],
                expected_sha256=staged["sha256"],
                tarball_path=staged["tarball_path"],
            ),
            encoding="utf-8",
        )

        result_link = work_dir / "result"
        build_proc = run_cmd(
            ["nix-build", str(wrapper_nix), "-o", str(result_link)],
            cwd=work_dir,
        )
        store_out = pathlib.Path(build_proc.stdout.strip().splitlines()[-1])
        built_mare = result_link / "bin" / "mare"
        if not built_mare.is_file():
            raise RuntimeError(f"built NUR output missing bin/mare: {result_link}")

        expected_files = (
            "share/licenses/mare/LICENSE",
            "share/licenses/mare/THIRD_PARTY_NOTICES.md",
            "share/licenses/mare/cordis-LICENSE",
            "share/licenses/mare/RUST-THIRD-PARTY-NOTICES.txt",
            "share/doc/mare/README.md",
            "share/mare/types/mare.lua",
        )
        for rel in expected_files:
            p = result_link / rel
            if not p.is_file():
                raise RuntimeError(f"built NUR output missing {rel}: {p}")

        ver = run_cmd([str(built_mare), "--version"])
        run_cmd([str(built_mare), "--help"])

        # Exact clean-PATH Git fallback test (matches .github/workflows/nix.yaml).
        sync_tmp = work_dir / "clean-path-sync"
        repo_dir = sync_tmp / "repo"
        plugin_dir = repo_dir / "plugins" / "smoke"
        home_dir = sync_tmp / "home"
        cfg_dir = home_dir / "config"
        plugin_dir.mkdir(parents=True, exist_ok=True)
        cfg_dir.mkdir(parents=True, exist_ok=True)
        (plugin_dir / "init.lua").write_text('return { name = "smoke" }\n', encoding="utf-8")

        run_cmd(["git", "-C", str(repo_dir), "init", "-q", "-b", "main"])
        run_cmd(["git", "-C", str(repo_dir), "config", "user.name", "test"])
        run_cmd(["git", "-C", str(repo_dir), "config", "user.email", "test@example.invalid"])
        run_cmd(["git", "-C", str(repo_dir), "add", "-A"])
        run_cmd(["git", "-C", str(repo_dir), "-c", "commit.gpgsign=false", "commit", "-q", "-m", "init"])

        (cfg_dir / "init.lua").write_text(
            f'mare.plugins.add {{ {{ "local/smoke", url = "{repo_dir}" }} }}\n',
            encoding="utf-8",
        )

        clean_env = {
            "HOME": str(home_dir),
            "MARE_HOME": str(home_dir),
            "PATH": "/nonexistent",
        }
        run_cmd([str(built_mare), "plugin", "sync"], env=clean_env)

        lock_path = cfg_dir / "mare-lock.json"
        lock_text = lock_path.read_text(encoding="utf-8")
        if '"local/smoke"' not in lock_text:
            raise RuntimeError(f'expected "local/smoke" in {lock_path}, got:\n{lock_text}')

        print(f"nur_verify: ok (system={nix_system}, store={store_out}, version={ver.stdout.strip()})")
        print(f"nur_verify: clean-PATH plugin sync locked local/smoke in {lock_path}")


class NurDerivationSelfTests(unittest.TestCase):
    def test_stage_nur_archive_and_manifest_generates_valid_default_nix(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mare-nur-selftest-") as td:
            root = pathlib.Path(td)
            fake_bin = root / "mare"
            fake_bin.write_text("#!/bin/sh\necho fake\n", encoding="utf-8")
            fake_bin.chmod(0o755)

            staged = stage_nur_archive_and_manifest(
                repo_root=REPO_ROOT,
                mare_bin=fake_bin,
                work_dir=root / "work",
                nix_system="x86_64-linux",
                version="1.2.3",
            )

            default_nix = pathlib.Path(staged["default_nix"]).read_text(encoding="utf-8")
            self.assertIn('version = "1.2.3";', default_nix)
            self.assertIn("makeBinaryWrapper", default_nix)
            self.assertIn("--suffix PATH : ${lib.makeBinPath [ git ]}", default_nix)
            self.assertIn("share/licenses/mare/cordis-LICENSE", default_nix)
            self.assertIn("share/licenses/mare/RUST-THIRD-PARTY-NOTICES.txt", default_nix)
            self.assertIn("share/mare/types", default_nix)
            self.assertIn(staged["sha256"], default_nix)

            with tarfile.open(staged["tarball_path"], "r:gz") as tf:
                names = set(tf.getnames())
            prefix = "mare-v1.2.3-x86_64-unknown-linux-musl"
            for required in (
                f"{prefix}/mare",
                f"{prefix}/LICENSE",
                f"{prefix}/THIRD_PARTY_NOTICES.md",
                f"{prefix}/README.md",
                f"{prefix}/licenses/cordis-LICENSE",
                f"{prefix}/licenses/RUST-THIRD-PARTY-NOTICES.txt",
                f"{prefix}/types/mare.lua",
            ):
                self.assertIn(required, names)

            wrapper = render_build_wrapper_nix(
                nixpkgs_path="/nix/store/dummy-nixpkgs",
                default_nix=staged["default_nix"],
                expected_url=staged["expected_url"],
                expected_sha256=staged["sha256"],
                tarball_path=staged["tarball_path"],
            )
            self.assertIn("builtins.fetchurl", wrapper)
            self.assertIn("fetchurl = localFetchurl;", wrapper)
            self.assertIn(staged["expected_url"], wrapper)

    def test_resolve_unwrapped_mare_bin_prefers_dot_wrapped_sibling(self) -> None:
        with tempfile.TemporaryDirectory(prefix="mare-nur-wrap-") as td:
            bin_dir = pathlib.Path(td) / "bin"
            bin_dir.mkdir()
            wrapper = bin_dir / "mare"
            wrapped = bin_dir / ".mare-wrapped"
            wrapper.write_text("wrapper", encoding="utf-8")
            wrapped.write_text("real-elf", encoding="utf-8")
            self.assertEqual(resolve_unwrapped_mare_bin(wrapper), wrapped.resolve())

            standalone = bin_dir / "mare-standalone"
            standalone.write_text("standalone-elf", encoding="utf-8")
            self.assertEqual(resolve_unwrapped_mare_bin(standalone), standalone.resolve())

    def test_resolve_unwrapped_mare_bin_rejects_missing_binary(self) -> None:
        with self.assertRaises(FileNotFoundError):
            resolve_unwrapped_mare_bin(pathlib.Path("/nonexistent/mare-bin"))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true", help="Run offline unit tests.")
    parser.add_argument("--mare-bin", help="Path to built mare binary to package and verify via nix-build.")
    parser.add_argument("--nixpkgs", help="Optional explicit nixpkgs store path for offline nix-build.")
    args = parser.parse_args(argv)

    if not args.self_test and not args.mare_bin:
        parser.error("pass --self-test and/or --mare-bin <path>")

    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(NurDerivationSelfTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        if not result.wasSuccessful():
            return 1

    if args.mare_bin:
        verify_nur_derivation(pathlib.Path(args.mare_bin), nixpkgs_path=args.nixpkgs)

    return 0


if __name__ == "__main__":
    raise SystemExit(main())
