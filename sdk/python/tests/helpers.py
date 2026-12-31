"""Shared test helpers for the mare Python SDK unittest suite."""

from __future__ import annotations

import json
import os
import sys
import tempfile
from collections.abc import Iterator
from contextlib import contextmanager
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[3]
DEFAULT_MARE_BIN = REPO_ROOT / "target" / "debug" / ("mare.exe" if sys.platform == "win32" else "mare")


def resolve_test_mare_bin() -> str:
    candidate = os.environ.get("MARE_BIN") or str(DEFAULT_MARE_BIN)
    if not Path(candidate).exists():
        raise RuntimeError(
            f"mare binary not found at {candidate}; build it with 'cargo build -p mare-cli --bin mare' or set MARE_BIN"
        )
    return candidate


def temp_base() -> str | None:
    return os.environ.get("MARE_TMPDIR") or os.environ.get("TMPDIR") or None


@contextmanager
def faux_env(turns: list[dict[str, Any]]) -> Iterator[tuple[str, str, str, dict[str, str]]]:
    with tempfile.TemporaryDirectory(prefix="mare-sdk-py-", dir=temp_base()) as tmp:
        root = Path(tmp)
        home = root / "home"
        cwd = root / "work"
        script_path = root / "faux.json"
        home.mkdir(parents=True)
        cwd.mkdir(parents=True)
        script_path.write_text(json.dumps(turns), encoding="utf-8")
        env = dict(os.environ)
        env["MARE_HOME"] = str(home)
        env["MARE_TEST_OFFLINE"] = "1"
        env["MARE_FAUX_SCRIPT"] = str(script_path)
        yield resolve_test_mare_bin(), str(home), str(cwd), env


@contextmanager
def python_child_script(code: str) -> Iterator[str]:
    """Create a runnable script invoking the current Python interpreter."""
    with tempfile.TemporaryDirectory(prefix="mare-sdk-child-", dir=temp_base()) as tmp:
        script = Path(tmp) / "child.py"
        script.write_text(f"#!{sys.executable}\n{code}", encoding="utf-8")
        if sys.platform != "win32":
            script.chmod(0o755)
        yield str(script)
