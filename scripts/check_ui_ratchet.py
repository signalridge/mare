#!/usr/bin/env python3
"""UI ratchet checks for RATCHET-UI (batch-1 Rust-only widget & M9 hardcoded-key ratchets).

1. No new Rust-only UI widgets in `crates/mare-cli/src/app/view/`:
   New view modules, `Modal` variants, or widget-rendering functions must be backed by
   `lua_component(...)` rather than adding new Rust-only UI widgets.
2. No new hardcoded keys in non-test Rust code:
   Outside the batch-1 §1.2 allowlisted files (terminal input decoding/normalization,
   paste state machine, R5 startup/install screens, and testkit), `KeyCode::` matches
   and UI key-name string literals must not exceed the `.config/ui_ratchet.json` baseline.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_BASELINE = ROOT / ".config/ui_ratchet.json"

WIDGET_NAME_RE = re.compile(
    r"(?:^|_)(?:render|append|overlay|which_key|modal|notice|popup|card|status_line)(?:$|_)"
)
WIDGET_SIG_RE = re.compile(
    r"\b(?:Theme|Line|Node|Span|Paragraph|Block|Rect|Frame|Buffer|Widget|Style|Text|List|Table|Scrollbar|Borders)\b|ratatui::"
)
WIDGET_BODY_OP_RE = re.compile(
    r"\b(?:Theme|Line|Node|Span|Paragraph|Block|Rect|Frame|Buffer|Widget|Style|Text|List|Table|Scrollbar|Borders)\b"
    r"|ratatui::|\.(?:render_widget|render_stateful_widget|draw)\s*\("
)
FN_DEF_RE = re.compile(
    r"(?m)^[ \t]*(?:pub(?:\([^)]*\))?[ \t]+)?(?:async[ \t]+)?fn[ \t]+([A-Za-z_][A-Za-z0-9_]*)\b"
)
MODAL_ENUM_RE = re.compile(r"\bpub(?:\([^)]*\))?\s+enum\s+Modal\s*\{")
LUA_COMPONENT_CALL_RE = re.compile(r"\blua_component\s*\(")
KEYCODE_RE = re.compile(r"\bKeyCode::")
UI_KEY_LITERAL_RE = re.compile(
    r"(?:Ctrl\+|Alt\+|Shift\+|\b(?:Esc|Tab|PgUp|PgDn|Backspace)\b"
    r"|^\s*Enter\s*$"
    r"|\b(?:[Pp]ress|[Hh]it|[Tt]ap)\s+Enter\b"
    r"|(?:^|[·,/|(\[:\s])Enter(?=\s*[,:/|)\].;]|$)"
    r"|(?:^|[·,/|(\[:\s])Enter\s+(?:to|sends|confirm|confirms|submits|accepts|selects|opens|closes|once)\b)"
)
BOOTSTRAP_EXEMPT_FILES = (
    "crates/mare-tui/src/keys.rs",
    "crates/mare-tui/src/term_input.rs",
    "crates/mare-cli/src/startup_error.rs",
    "crates/mare-cli/src/app/startup/install_input.rs",
    "crates/mare-cli/src/app/testkit.rs",
)


def strip_comments_and_cfg_test(source: str) -> str:
    """Remove Rust line/block comments and `#[cfg(test)]` items while keeping string literals."""
    out: list[str] = []
    i = 0
    n = len(source)
    while i < n:
        ch = source[i]
        # Line comment
        if ch == "/" and i + 1 < n and source[i + 1] == "/":
            nl = source.find("\n", i)
            if nl == -1:
                break
            out.append("\n")
            i = nl + 1
            continue
        # Block comment (supports nesting in Rust)
        if ch == "/" and i + 1 < n and source[i + 1] == "*":
            depth = 1
            i += 2
            while i < n and depth > 0:
                if source[i] == "/" and i + 1 < n and source[i + 1] == "*":
                    depth += 1
                    i += 2
                elif source[i] == "*" and i + 1 < n and source[i + 1] == "/":
                    depth -= 1
                    i += 2
                else:
                    if source[i] == "\n":
                        out.append("\n")
                    i += 1
            continue
        # Normal, raw, or char literal
        next_i = _skip_quoted(source, i)
        if next_i != i:
            out.append(source[i:next_i])
            i = next_i
            continue
        # #[cfg(test)] item
        if source.startswith("#[cfg(test)]", i):
            brace = source.find("{", i)
            semi = source.find(";", i)
            if brace != -1 and (semi == -1 or brace < semi):
                depth = 1
                j = brace + 1
                while j < n and depth > 0:
                    if source[j] == '"':
                        j += 1
                        while j < n:
                            if source[j] == "\\":
                                j += 2
                            elif source[j] == '"':
                                j += 1
                                break
                            else:
                                j += 1
                        continue
                    if source[j] == "{":
                        depth += 1
                    elif source[j] == "}":
                        depth -= 1
                    j += 1
                i = j
                continue
            elif semi != -1:
                i = semi + 1
                continue
        out.append(ch)
        i += 1
    return "".join(out)


def extract_brace_body(text: str, open_brace_idx: int) -> str:
    """Return the substring inside `{ ... }` starting at `open_brace_idx`."""
    depth = 0
    i = open_brace_idx
    n = len(text)
    while i < n:
        ch = text[i]
        if ch == '"':
            i += 1
            while i < n:
                if text[i] == "\\":
                    i += 2
                elif text[i] == '"':
                    i += 1
                    break
                else:
                    i += 1
            continue
        if ch == "{":
            depth += 1
        elif ch == "}":
            depth -= 1
            if depth == 0:
                return text[open_brace_idx + 1 : i]
        i += 1
    return text[open_brace_idx + 1 :]


def parse_modal_variants(modal_source: str) -> list[str]:
    """Return top-level variant names of `enum Modal`."""
    m = MODAL_ENUM_RE.search(modal_source)
    if not m:
        return []
    body = extract_brace_body(modal_source, m.end() - 1)
    variants: list[str] = []
    depth = 0
    for line in body.splitlines():
        stripped = line.strip()
        if depth == 0 and stripped:
            vm = re.match(r"^([A-Z][A-Za-z0-9_]*)\b", stripped)
            if vm:
                variants.append(vm.group(1))
        for ch in line:
            if ch in "{([":
                depth += 1
            elif ch in "})]":
                depth = max(0, depth - 1)
    return variants


def _skip_quoted(source: str, i: int) -> int:
    """If `source[i:]` starts a string or char literal, return index after it; else `i`."""
    n = len(source)
    ch = source[i]
    if ch == "'" and i + 1 < n:
        if source[i + 1] == "\\":
            end = source.find("'", i + 2)
            if end != -1 and end - i <= 8:
                return end + 1
        elif i + 2 < n and source[i + 2] == "'":
            return i + 3
        return i
    if ch == "r" and (i == 0 or not (source[i - 1].isalnum() or source[i - 1] == "_")):
        j = i + 1
        while j < n and source[j] == "#":
            j += 1
        if j < n and source[j] == '"':
            closing = '"' + "#" * (j - (i + 1))
            end = source.find(closing, j + 1)
            return end + len(closing) if end != -1 else n
        return i
    if ch == '"':
        j = i + 1
        while j < n:
            if source[j] == "\\":
                j += 2
            elif source[j] == '"':
                return j + 1
            else:
                j += 1
        return n
    return i


def strip_comments_and_strings(source: str) -> str:
    """Remove Rust comments and string/char literals while preserving code tokens."""
    no_comments = strip_comments_and_cfg_test(source)
    out: list[str] = []
    i = 0
    n = len(no_comments)
    while i < n:
        next_i = _skip_quoted(no_comments, i)
        if next_i != i:
            out.append(" ")
            i = next_i
            continue
        out.append(no_comments[i])
        i += 1
    return "".join(out)


def has_lua_component_call(source: str) -> bool:
    """Return True if `source` invokes `lua_component(...)` outside comments/strings."""
    return bool(LUA_COMPONENT_CALL_RE.search(strip_comments_and_strings(source)))


def modal_variant_has_lua_component(modal_source: str, variant: str) -> bool:
    """Return True if a match arm or `if let` block for `Modal::{variant}` calls `lua_component(`."""
    pattern = re.compile(rf"\bModal::{re.escape(variant)}\b")
    n = len(modal_source)
    for m in pattern.finditer(modal_source):
        i = m.end()
        depth = 0
        saw_assign = False
        while i < n:
            next_i = _skip_quoted(modal_source, i)
            if next_i != i:
                i = next_i
                continue
            ch = modal_source[i]
            if ch in "([{":
                if ch == "{" and saw_assign and depth <= 0:
                    body = extract_brace_body(modal_source, i)
                    if has_lua_component_call(body):
                        return True
                    break
                depth += 1
            elif ch in ")]}":
                depth -= 1
                if ch == "}" and depth < 0:
                    break
            elif ch == ";" and depth <= 0:
                break
            elif modal_source.startswith("=>", i) and depth <= 0:
                j = i + 2
                while j < n and modal_source[j].isspace():
                    j += 1
                if j < n and modal_source[j] == "{":
                    body = extract_brace_body(modal_source, j)
                else:
                    k = j
                    arm_depth = 0
                    while k < n:
                        nk = _skip_quoted(modal_source, k)
                        if nk != k:
                            k = nk
                            continue
                        c = modal_source[k]
                        if c in "([{":
                            arm_depth += 1
                        elif c in ")]}":
                            if arm_depth == 0 and c == "}":
                                break
                            arm_depth = max(0, arm_depth - 1)
                        elif arm_depth == 0 and c in (",", ";"):
                            break
                        k += 1
                    body = modal_source[j:k]
                if has_lua_component_call(body):
                    return True
                break
            elif (
                ch == "="
                and depth <= 0
                and modal_source[i : i + 2] != "=="
                and (i == 0 or modal_source[i - 1] not in ("!", "<", ">", "="))
            ):
                saw_assign = True
            i += 1
    return False


def is_widget_render_fn(name: str, sig_and_body: str) -> bool:
    """True when a function in `app/view/` has UI types in its signature or widget-rendering ops."""
    brace = sig_and_body.find("{")
    sig = sig_and_body[:brace] if brace != -1 else sig_and_body
    body = sig_and_body[brace:] if brace != -1 else ""
    return bool(WIDGET_SIG_RE.search(sig) or (WIDGET_NAME_RE.search(name) and WIDGET_BODY_OP_RE.search(body)))


def collect_view_fns(stripped_source: str) -> list[tuple[str, str]]:
    """Return `(fn_name, fn_full_text)` for all non-test functions in a view file."""
    matches = list(FN_DEF_RE.finditer(stripped_source))
    results: list[tuple[str, str]] = []
    for m in matches:
        name = m.group(1)
        brace = stripped_source.find("{", m.end())
        if brace == -1:
            continue
        body = extract_brace_body(stripped_source, brace)
        results.append((name, stripped_source[m.start() : brace + 1 + len(body) + 1]))
    return results


def lua_backed_fns(functions: list[tuple[str, str]]) -> set[str]:
    """Propagate Lua backing through calls to unambiguous helpers in this file."""
    calls_by_name: dict[str, list[set[str]]] = {}
    for name, text in functions:
        code = strip_comments_and_strings(text.partition("{")[2])
        matches = re.finditer(r"\b(?:(\w+)\s*(?:::|\.)\s*)?(\w+)\s*\(", code)
        calls = {m.group(2) for m in matches if m.group(1) in ("self", "Self") or (
            not m.group(1) and code[:m.start()].rstrip()[-1:] not in (".", ":")
        )}
        if LUA_COMPONENT_CALL_RE.search(code):
            calls.add("lua_component")
        calls_by_name.setdefault(name, []).append(calls)
    backed = {"lua_component"}
    while True:
        added = {name for name, calls in calls_by_name.items() if name not in backed
                 and all(body_calls & backed for body_calls in calls)}
        if not added:
            return backed
        backed.update(added)


def iter_string_literals(source: str) -> list[str]:
    """Extract string literal contents from comment-stripped Rust source."""
    literals: list[str] = []
    i = 0
    n = len(source)
    while i < n:
        ch = source[i]
        # Skip char literals like '"', '\'', '\x1b' without confusing lifetimes ('a).
        if ch == "'" and i + 1 < n:
            if source[i + 1] == "\\":
                end = source.find("'", i + 2)
                if end != -1 and end - i <= 8:
                    i = end + 1
                    continue
            elif i + 2 < n and source[i + 2] == "'":
                i += 3
                continue
        # Raw string literal: r"..." or r#"..."#
        if ch == "r" and (i == 0 or not (source[i - 1].isalnum() or source[i - 1] == "_")):
            j = i + 1
            while j < n and source[j] == "#":
                j += 1
            if j < n and source[j] == '"':
                hashes = "#" * (j - (i + 1))
                closing = '"' + hashes
                end = source.find(closing, j + 1)
                if end != -1:
                    literals.append(source[j + 1 : end])
                    i = end + len(closing)
                    continue
        # Normal string literal
        if ch == '"':
            j = i + 1
            while j < n:
                if source[j] == "\\":
                    j += 2
                elif source[j] == '"':
                    literals.append(source[i + 1 : j])
                    j += 1
                    break
                else:
                    j += 1
            i = j
            continue
        i += 1
    return literals


def is_test_path(rel_path: str) -> bool:
    parts = Path(rel_path).parts
    if "tests" in parts or "examples" in parts:
        return True
    name = Path(rel_path).name
    return name == "tests.rs" or name.endswith("_test.rs")


def check_baseline_monotonicity(baseline: dict, base_baseline: dict) -> list[str]:
    """Ensure baseline lists and counts only shrink or stay equal vs `base_baseline`."""
    violations: list[str] = []
    list_fields = (
        ("rust_only_widgets", "view_files"),
        ("rust_only_widgets", "modal_variants"),
        ("rust_only_widgets", "render_fns"),
        ("hardcoded_keys", "exempt_files"),
    )
    for section, key in list_fields:
        added = sorted(set(baseline[section][key]) - set(base_baseline[section][key]))
        for item in added:
            violations.append(
                f"[baseline-growth] `{section}.{key}` added `{item}` compared to base baseline"
            )

    count_fields = (
        ("hardcoded_keys", "max_keycode_by_file"),
        ("hardcoded_keys", "max_ui_key_literals_by_file"),
    )
    for section, key in count_fields:
        base_counts = base_baseline[section][key]
        for rel, count in sorted(baseline[section][key].items()):
            if rel not in base_counts:
                violations.append(
                    f"[baseline-growth] `{section}.{key}` added `{rel}` ({count}) compared to base baseline"
                )
            elif count > base_counts[rel]:
                violations.append(
                    f"[baseline-growth] `{section}.{key}` for `{rel}` grew from {base_counts[rel]} to {count}"
                )
    return violations


def _read_git_rust_sources(root: Path, commit_sha: str) -> dict[str, str]:
    """Read all `crates/**/*.rs` files at `commit_sha` via git ls-tree + cat-file --batch."""
    tree_res = subprocess.run(
        ["git", "-C", str(root), "ls-tree", "-r", commit_sha, "--", "crates"],
        capture_output=True,
        text=True,
        check=False,
    )
    if tree_res.returncode != 0:
        detail = f": {tree_res.stderr.strip()}" if tree_res.stderr.strip() else ""
        raise RuntimeError(f"failed to list crates/ at {commit_sha[:8]}{detail}")

    entries: list[tuple[str, str]] = []
    for line in tree_res.stdout.splitlines():
        if "\t" not in line:
            continue
        meta, rel = line.split("\t", 1)
        if not rel.endswith(".rs"):
            continue
        parts = meta.split()
        if len(parts) >= 3 and parts[1] == "blob":
            entries.append((parts[2], rel))

    if not entries:
        return {}

    batch_input = "".join(f"{oid}\n" for oid, _ in entries).encode("utf-8")
    cat_res = subprocess.run(
        ["git", "-C", str(root), "cat-file", "--batch"],
        input=batch_input,
        capture_output=True,
        check=False,
    )
    if cat_res.returncode != 0:
        detail = cat_res.stderr.decode("utf-8", errors="replace").strip()
        raise RuntimeError(f"failed to read blobs at {commit_sha[:8]}: {detail}")

    raw = cat_res.stdout
    pos = 0
    sources: dict[str, str] = {}
    for _, rel in entries:
        nl = raw.find(b"\n", pos)
        if nl == -1:
            raise RuntimeError(f"unexpected git cat-file --batch header for {rel}")
        header = raw[pos:nl].decode("utf-8", errors="replace").split()
        if len(header) < 3 or header[1] != "blob":
            raise RuntimeError(f"missing blob for {rel} at {commit_sha[:8]}")
        size = int(header[2])
        start = nl + 1
        sources[rel] = raw[start : start + size].decode("utf-8", errors="replace")
        pos = start + size + 1  # skip trailing LF
    return sources


def derive_baseline_from_git_commit(root: Path, commit_sha: str) -> dict:
    """Derive a strict UI ratchet baseline from the Rust sources at `commit_sha`."""
    sources = _read_git_rust_sources(root, commit_sha)
    exempt_files = [rel for rel in BOOTSTRAP_EXEMPT_FILES if rel in sources]
    exempt_set = set(exempt_files)

    view_files: list[str] = []
    modal_variants: list[str] = []
    render_fns: list[str] = []
    max_keycode: dict[str, int] = {}
    max_ui_literals: dict[str, int] = {}

    for rel in sorted(sources):
        src = sources[rel]
        stripped = strip_comments_and_cfg_test(src)
        if rel.startswith("crates/mare-cli/src/app/view/"):
            view_files.append(rel)
            if rel == "crates/mare-cli/src/app/view/modal.rs":
                modal_variants = parse_modal_variants(stripped)
            for fn_name, fn_text in collect_view_fns(stripped):
                if is_widget_render_fn(fn_name, fn_text):
                    render_fns.append(f"{rel}:{fn_name}")

        if not is_test_path(rel) and rel not in exempt_set:
            kc_count = len(KEYCODE_RE.findall(stripped))
            if kc_count > 0:
                max_keycode[rel] = kc_count
            lit_count = sum(
                1 for lit in iter_string_literals(stripped) if UI_KEY_LITERAL_RE.search(lit)
            )
            if lit_count > 0:
                max_ui_literals[rel] = lit_count

    return {
        "rust_only_widgets": {
            "view_files": view_files,
            "modal_variants": modal_variants,
            "render_fns": render_fns,
        },
        "hardcoded_keys": {
            "exempt_files": exempt_files,
            "max_keycode_by_file": max_keycode,
            "max_ui_key_literals_by_file": max_ui_literals,
        },
    }


def _pick_newer_merge_base(root: Path, resolved: list[tuple[str, str]]) -> tuple[str, str]:
    """Pick the most recent merge-base among `(ref, sha)` pairs (preferring origin/main on tie)."""
    if len(resolved) == 1:
        return resolved[0]
    (ref_a, sha_a), (ref_b, sha_b) = resolved[0], resolved[1]
    if sha_a == sha_b:
        return ref_a, sha_a
    anc_ab = subprocess.run(
        ["git", "-C", str(root), "merge-base", "--is-ancestor", sha_a, sha_b],
        capture_output=True,
        check=False,
    )
    if anc_ab.returncode == 0:
        return ref_b, sha_b
    anc_ba = subprocess.run(
        ["git", "-C", str(root), "merge-base", "--is-ancestor", sha_b, sha_a],
        capture_output=True,
        check=False,
    )
    if anc_ba.returncode == 0:
        return ref_a, sha_a
    return ref_a, sha_a


def _git_rev_parse(root: Path, rev: str) -> str | None:
    """Resolve `rev` to a full commit SHA, or return None if unresolvable."""
    res = subprocess.run(
        ["git", "-C", str(root), "rev-parse", "--verify", rev],
        capture_output=True,
        text=True,
        check=False,
    )
    if res.returncode == 0 and res.stdout.strip():
        return res.stdout.strip()
    return None


def _baseline_rel_path(root: Path, baseline_path: Path) -> str:
    """Return `baseline_path` relative to `root` in POSIX format."""
    try:
        return baseline_path.resolve().relative_to(root.resolve()).as_posix()
    except ValueError:
        return ".config/ui_ratchet.json"


def _resolve_merge_base(root: Path, base_ref: str | None = None) -> tuple[str, str]:
    """Resolve `(resolved_ref, merge_base_sha)` against `base_ref` or `origin/main` / `main`."""
    if base_ref is None:
        base_ref = os.environ.get("MARE_UI_RATCHET_BASE") or None

    candidates = (base_ref,) if base_ref is not None else ("origin/main", "main")
    resolved: list[tuple[str, str]] = []
    last_err = ""
    for ref in candidates:
        try:
            res = subprocess.run(
                ["git", "-C", str(root), "merge-base", "HEAD", ref],
                capture_output=True,
                text=True,
                check=False,
            )
        except FileNotFoundError as exc:
            raise RuntimeError("git executable not found") from exc
        if res.returncode == 0 and res.stdout.strip():
            resolved.append((ref, res.stdout.strip()))
        elif res.stderr.strip():
            last_err = res.stderr.strip()

    if not resolved:
        tried = f"`--base {base_ref}`" if base_ref is not None else ", ".join(candidates)
        detail = f": {last_err}" if last_err else ""
        raise RuntimeError(
            f"failed to resolve git merge-base for {tried}{detail} "
            "(pass `--base REF` or set `MARE_UI_RATCHET_BASE`)"
        )

    return _pick_newer_merge_base(root, resolved)


def _load_baseline_at_commit(
    root: Path, commit_sha: str, rel_path: str, ref_label: str
) -> tuple[dict, str | None]:
    """Load baseline JSON from `commit_sha`, or derive it from source tree in bootstrap mode."""
    exists_res = subprocess.run(
        ["git", "-C", str(root), "cat-file", "-e", f"{commit_sha}:{rel_path}"],
        capture_output=True,
        text=True,
        check=False,
    )
    if exists_res.returncode != 0:
        notice = (
            f"bootstrap: `{rel_path}` not yet present in merge-base {commit_sha[:8]} "
            f"({ref_label}); enforcing monotonicity against merge-base source tree"
        )
        return derive_baseline_from_git_commit(root, commit_sha), notice

    show_res = subprocess.run(
        ["git", "-C", str(root), "show", f"{commit_sha}:{rel_path}"],
        capture_output=True,
        text=True,
        check=False,
    )
    if show_res.returncode != 0:
        detail = f": {show_res.stderr.strip()}" if show_res.stderr.strip() else ""
        raise RuntimeError(f"failed to read `{rel_path}` from merge-base {commit_sha[:8]}{detail}")
    return json.loads(show_res.stdout), None


def resolve_base_baseline(
    root: Path, baseline_path: Path, base_ref: str | None = None
) -> tuple[dict, str | None]:
    """Load baseline JSON from git merge-base with `base_ref` (or `origin/main` / `main`).

    Raises `RuntimeError` if no merge-base can be resolved. When `merge_base` equals
    `HEAD` (running on `main` or `--base main`), falls back to `HEAD^1` if it exists
    so direct-to-main growth is not missed. When the target commit has no baseline
    file yet (initial RATCHET-UI merge), derives the base baseline directly from its
    source tree and returns `(derived_base, bootstrap_notice)`.
    """
    rel_path = _baseline_rel_path(root, baseline_path)
    resolved_ref, merge_base = _resolve_merge_base(root, base_ref=base_ref)

    head_sha = _git_rev_parse(root, "HEAD")
    if head_sha is not None and merge_base == head_sha:
        parent_sha = _git_rev_parse(root, "HEAD^1")
        if parent_sha is not None:
            merge_base = parent_sha
            resolved_ref = "HEAD~1"

    return _load_baseline_at_commit(root, merge_base, rel_path, resolved_ref)


def check_repo_against_base(
    root: Path, baseline_path: Path, baseline: dict, base_ref: str | None = None
) -> tuple[list[str], str | None]:
    """Run UI ratchets against `root`, enforcing both HEAD vs HEAD^1 and worktree vs HEAD on main."""
    rel_path = _baseline_rel_path(root, baseline_path)
    resolved_ref, merge_base = _resolve_merge_base(root, base_ref=base_ref)
    head_sha = _git_rev_parse(root, "HEAD")

    if head_sha is not None and merge_base == head_sha:
        head_baseline, head_notice = _load_baseline_at_commit(root, head_sha, rel_path, "HEAD")
        parent_sha = _git_rev_parse(root, "HEAD^1")
        violations: list[str] = []
        notice = head_notice
        if parent_sha is not None:
            parent_baseline, parent_notice = _load_baseline_at_commit(
                root, parent_sha, rel_path, "HEAD~1"
            )
            if head_notice is None or parent_notice is None:
                violations.extend(check_baseline_monotonicity(head_baseline, parent_baseline))
                if notice is None:
                    notice = parent_notice
        violations.extend(check_repo(root, baseline, base_baseline=head_baseline))
        return violations, notice

    base_baseline, notice = _load_baseline_at_commit(root, merge_base, rel_path, resolved_ref)
    return check_repo(root, baseline, base_baseline=base_baseline), notice


def load_base_baseline(root: Path, baseline_path: Path, base_ref: str | None = None) -> dict:
    """Load baseline JSON from git merge-base with `base_ref` (or `origin/main` / `main`)."""
    base_baseline, _ = resolve_base_baseline(root, baseline_path, base_ref=base_ref)
    return base_baseline


def check_repo(root: Path, baseline: dict, base_baseline: dict | None = None) -> list[str]:
    """Run both UI ratchets against `root` and return a list of violation messages."""
    violations: list[str] = []
    if base_baseline is not None:
        violations.extend(check_baseline_monotonicity(baseline, base_baseline))
    widgets_cfg = baseline["rust_only_widgets"]
    known_view_files = set(widgets_cfg["view_files"])
    known_modal_variants = set(widgets_cfg["modal_variants"])
    known_render_fns = set(widgets_cfg["render_fns"])

    actual_modal_variants: set[str] = set()
    actual_widget_fns: set[str] = set()

    view_dir = root / "crates/mare-cli/src/app/view"
    if view_dir.is_dir():
        for path in sorted(view_dir.rglob("*.rs")):
            rel = path.relative_to(root).as_posix()
            stripped = strip_comments_and_cfg_test(path.read_text(encoding="utf-8"))
            has_lua_component = has_lua_component_call(stripped)

            if rel not in known_view_files and not has_lua_component:
                violations.append(
                    f"[rust-only-widget] new view file `{rel}` has no `lua_component(...)` backing"
                )

            if rel == "crates/mare-cli/src/app/view/modal.rs":
                variants = parse_modal_variants(stripped)
                actual_modal_variants.update(variants)
                for variant in variants:
                    if variant not in known_modal_variants and not modal_variant_has_lua_component(
                        stripped, variant
                    ):
                        violations.append(
                            f"[rust-only-widget] new `Modal::{variant}` in `{rel}` has no `lua_component(...)` backing"
                        )

            functions = collect_view_fns(stripped)
            backed = lua_backed_fns(functions)
            for fn_name, fn_text in functions:
                key = f"{rel}:{fn_name}"
                if is_widget_render_fn(fn_name, fn_text):
                    actual_widget_fns.add(key)
                    if key not in known_render_fns and fn_name not in backed:
                        violations.append(
                            f"[rust-only-widget] new Rust-only UI function `{key}` (must use `lua_component(...)`)"
                        )

    for rel in sorted(known_view_files):
        if not (root / rel).is_file():
            violations.append(f"[baseline-sync] stale `view_files` entry `{rel}` does not exist")
    for variant in sorted(known_modal_variants - actual_modal_variants):
        violations.append(
            f"[baseline-sync] stale `modal_variants` entry `{variant}` not found in `enum Modal`"
        )
    for key in sorted(known_render_fns - actual_widget_fns):
        violations.append(
            f"[baseline-sync] stale `render_fns` entry `{key}` not found as widget render fn"
        )

    keys_cfg = baseline["hardcoded_keys"]
    exempt_files = set(keys_cfg["exempt_files"])
    max_keycode = keys_cfg["max_keycode_by_file"]
    max_ui_literals = keys_cfg["max_ui_key_literals_by_file"]

    for rel in sorted(exempt_files):
        if not (root / rel).is_file():
            violations.append(f"[baseline-sync] stale `exempt_files` entry `{rel}` does not exist")

    actual_keycodes: dict[str, int] = {}
    actual_ui_literals: dict[str, int] = {}
    crates_dir = root / "crates"
    if crates_dir.is_dir():
        for path in sorted(crates_dir.rglob("*.rs")):
            rel = path.relative_to(root).as_posix()
            if is_test_path(rel) or rel in exempt_files:
                continue
            stripped = strip_comments_and_cfg_test(path.read_text(encoding="utf-8"))
            count = len(KEYCODE_RE.findall(stripped))
            actual_keycodes[rel] = count
            allowed = max_keycode.get(rel, 0)
            if count > allowed:
                violations.append(
                    f"[hardcoded-key] `{rel}` has {count} `KeyCode::` matches (baseline max {allowed})"
                )

            lit_count = sum(
                1 for lit in iter_string_literals(stripped) if UI_KEY_LITERAL_RE.search(lit)
            )
            actual_ui_literals[rel] = lit_count
            lit_allowed = max_ui_literals.get(rel, 0)
            if lit_count > lit_allowed:
                violations.append(
                    f"[hardcoded-key] `{rel}` has {lit_count} UI key-name literals (baseline max {lit_allowed})"
                )

    for rel, expected in sorted(max_keycode.items()):
        if rel not in actual_keycodes:
            violations.append(
                f"[baseline-sync] stale `max_keycode_by_file` entry `{rel}` not found in non-test crates"
            )
        elif actual_keycodes[rel] < expected:
            violations.append(
                f"[baseline-sync] stale baseline `max_keycode_by_file` for `{rel}`: baseline={expected}, actual={actual_keycodes[rel]}"
            )

    for rel, expected in sorted(max_ui_literals.items()):
        if rel not in actual_ui_literals:
            violations.append(
                f"[baseline-sync] stale `max_ui_key_literals_by_file` entry `{rel}` not found in non-test crates"
            )
        elif actual_ui_literals[rel] < expected:
            violations.append(
                f"[baseline-sync] stale baseline `max_ui_key_literals_by_file` for `{rel}`: baseline={expected}, actual={actual_ui_literals[rel]}"
            )

    return violations


class UiRatchetSelfTests(unittest.TestCase):
    def setUp(self):
        prev = os.environ.pop("MARE_UI_RATCHET_BASE", None)
        if prev is not None:
            self.addCleanup(os.environ.__setitem__, "MARE_UI_RATCHET_BASE", prev)

    def _make_mini_repo(self, tmp: Path) -> Path:
        files = {
            "crates/mare-cli/src/app/view/modal.rs": (
                "pub enum Modal {\n    Select { title: String },\n    Help { filter: String },\n}\n"
                "impl App {\n    pub fn modal_box(&self, theme: &Theme) -> Vec<Line> { vec![] }\n}\n"
            ),
            "crates/mare-cli/src/app/view/render.rs": (
                "impl App {\n    pub fn render(&mut self) { let _ = Rect::default(); }\n}\n"
            ),
            "crates/mare-cli/src/app/input/keys.rs": "fn handle(k: KeyEvent) { let _ = k.code == KeyCode::Enter; }\n",
            "crates/mare-tui/src/keys.rs": "fn decode(k: KeyCode) { matches!(k, KeyCode::Esc | KeyCode::Enter); }\n",
        }
        for rel, source in files.items():
            p = tmp / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(source, encoding="utf-8")
        return tmp

    def _mini_baseline(self) -> dict:
        return {
            "rust_only_widgets": {
                "view_files": ["crates/mare-cli/src/app/view/modal.rs", "crates/mare-cli/src/app/view/render.rs"],
                "modal_variants": ["Select", "Help"],
                "render_fns": [
                    "crates/mare-cli/src/app/view/modal.rs:modal_box",
                    "crates/mare-cli/src/app/view/render.rs:render",
                ],
            },
            "hardcoded_keys": {
                "exempt_files": ["crates/mare-tui/src/keys.rs"],
                "max_keycode_by_file": {"crates/mare-cli/src/app/input/keys.rs": 1},
                "max_ui_key_literals_by_file": {},
            },
        }

    def test_baseline_passes(self):
        with tempfile.TemporaryDirectory() as d:
            repo = self._make_mini_repo(Path(d))
            self.assertEqual(check_repo(repo, self._mini_baseline()), [])

    def test_new_rust_only_widget_fn_fails(self):
        with tempfile.TemporaryDirectory() as d:
            repo = self._make_mini_repo(Path(d))
            render_rs = repo / "crates/mare-cli/src/app/view/render.rs"
            render_rs.write_text(
                render_rs.read_text()
                + "\nimpl App {\n    fn append_toast_popup(&self, theme: &Theme) -> Vec<Line> { vec![] }\n}\n",
                encoding="utf-8",
            )
            errs = check_repo(repo, self._mini_baseline())
            self.assertTrue(any("append_toast_popup" in e for e in errs), errs)

    def test_new_modal_variant_fails(self):
        with tempfile.TemporaryDirectory() as d:
            repo = self._make_mini_repo(Path(d))
            modal_rs = repo / "crates/mare-cli/src/app/view/modal.rs"
            modal_rs.write_text(
                "pub enum Modal {\n    Select { title: String },\n    Help { filter: String },\n    Toast { msg: String },\n}\n"
                "impl App {\n    pub fn modal_box(&self, theme: &Theme) -> Vec<Line> { vec![] }\n}\n",
                encoding="utf-8",
            )
            errs = check_repo(repo, self._mini_baseline())
            self.assertTrue(any("Modal::Toast" in e for e in errs), errs)

    def test_new_modal_variant_without_lua_fails_even_if_file_has_lua_component(self):
        with tempfile.TemporaryDirectory() as d:
            repo = self._make_mini_repo(Path(d))
            modal_rs = repo / "crates/mare-cli/src/app/view/modal.rs"
            modal_rs.write_text(
                "pub enum Modal {\n    Select { title: String },\n    Help { filter: String },\n"
                "    AuditDialog { title: String },\n}\n"
                "impl App {\n    pub fn modal_box(&self, theme: &Theme) -> Vec<Line> {\n        match &self.modal {\n"
                '            Some(Modal::Select { .. }) => { let _ = self.lua_component("Select", "render", &[]); vec![] }\n'
                "            Some(Modal::AuditDialog { .. }) => { vec![] }\n"
                "            _ => vec![],\n"
                "        }\n    }\n}\n",
                encoding="utf-8",
            )
            errs = check_repo(repo, self._mini_baseline())
            self.assertTrue(any("Modal::AuditDialog" in e for e in errs), errs)

    def test_new_modal_variant_with_own_lua_component_passes(self):
        with tempfile.TemporaryDirectory() as d:
            repo = self._make_mini_repo(Path(d))
            modal_rs = repo / "crates/mare-cli/src/app/view/modal.rs"
            modal_rs.write_text(
                "pub enum Modal {\n    Select { title: String },\n    Help { filter: String },\n"
                "    AuditDialog { title: String },\n}\n"
                "impl App {\n    pub fn modal_box(&self, theme: &Theme) -> Vec<Line> {\n        match &self.modal {\n"
                '            Some(Modal::AuditDialog { .. }) => { let _ = self.lua_component("AuditDialog", "render", &[]); vec![] }\n'
                "            _ => vec![],\n"
                "        }\n    }\n}\n",
                encoding="utf-8",
            )
            self.assertEqual(check_repo(repo, self._mini_baseline()), [])

    def test_new_view_file_without_lua_component_fails(self):
        with tempfile.TemporaryDirectory() as d:
            repo = self._make_mini_repo(Path(d))
            (repo / "crates/mare-cli/src/app/view/toast.rs").write_text(
                "pub fn draw_toast(theme: &Theme) -> Vec<Line> { vec![] }\n",
                encoding="utf-8",
            )
            errs = check_repo(repo, self._mini_baseline())
            self.assertTrue(any("toast.rs" in e for e in errs), errs)

    def test_new_lua_backed_widget_passes(self):
        with tempfile.TemporaryDirectory() as d:
            repo = self._make_mini_repo(Path(d))
            (repo / "crates/mare-cli/src/app/view/toast.rs").write_text(
                'pub fn render_toast(&self, theme: &Theme) -> Option<Node> {\n'
                '    let _ = self.lua_component("Toast", "render", &[]);\n'
                "    None\n}\n",
                encoding="utf-8",
            )
            self.assertEqual(check_repo(repo, self._mini_baseline()), [])

    def test_widget_delegating_through_same_file_helpers_passes(self):
        with tempfile.TemporaryDirectory() as d:
            repo = self._make_mini_repo(Path(d))
            (repo / "crates/mare-cli/src/app/view/toast.rs").write_text(
                "impl App {\n"
                "fn render_toast(&self, theme: &Theme) -> Option<Node> { self.middle() }\n"
                "fn middle(&self) -> Option<Node> { self.leaf() }\n"
                'fn leaf(&self) -> Option<Node> { self.lua_component("Toast", "render", &[]) }\n'
                "}\n", encoding="utf-8",
            )
            self.assertEqual(check_repo(repo, self._mini_baseline()), [])

    def test_unbacked_widget_fails_even_with_unrelated_backed_helper(self):
        with tempfile.TemporaryDirectory() as d:
            repo = self._make_mini_repo(Path(d))
            (repo / "crates/mare-cli/src/app/view/toast.rs").write_text(
                "impl App {\n"
                'fn leaf(&self) { self.lua_component("Toast", "render", &[]); }\n'
                'fn middle(&self) { let _ = "leaf()"; self.cycle(); }\n'
                "fn cycle(&self) { self.middle(); }\n"
                "fn render_toast(&self, theme: &Theme) -> Vec<Line> { self.middle(); vec![] }\n"
                "fn render_other(&self, other: &Other, theme: &Theme) -> Vec<Line> { other.leaf(); vec![] }\n"
                "fn render_chain(&self, other: &Other, theme: &Theme) -> Vec<Line> { other.get().leaf(); vec![] }\n"
                "}\n", encoding="utf-8",
            )
            errors = check_repo(repo, self._mini_baseline())
            for name in ("render_toast", "render_other", "render_chain"):
                self.assertTrue(any("[rust-only-widget]" in e and name in e for e in errors), errors)

    def test_new_hardcoded_key_fails(self):
        with tempfile.TemporaryDirectory() as d:
            repo = self._make_mini_repo(Path(d))
            keys_rs = repo / "crates/mare-cli/src/app/input/keys.rs"
            keys_rs.write_text(
                keys_rs.read_text()
                + "\nfn extra(k: KeyEvent) { let _ = k.code == KeyCode::F(12); }\n",
                encoding="utf-8",
            )
            errs = check_repo(repo, self._mini_baseline())
            self.assertTrue(any("hardcoded-key" in e and "keys.rs" in e for e in errs), errs)

    def test_new_ui_key_literal_fails(self):
        with tempfile.TemporaryDirectory() as d:
            repo = self._make_mini_repo(Path(d))
            render_rs = repo / "crates/mare-cli/src/app/view/render.rs"
            render_rs.write_text(
                'impl App {\n    pub fn render(&mut self) { let _ = "Ctrl+K help"; }\n}\n',
                encoding="utf-8",
            )
            errs = check_repo(repo, self._mini_baseline())
            self.assertTrue(any("UI key-name literals" in e for e in errs), errs)

    def test_non_render_prefix_ui_return_type_fails(self):
        for ret_ty in (
            "Vec<Span>",
            "Span<'_>",
            "Paragraph<'_>",
            "Block<'_>",
            "Rect",
            "ratatui::text::Span<'_>",
        ):
            with self.subTest(ret_ty=ret_ty), tempfile.TemporaryDirectory() as d:
                repo = self._make_mini_repo(Path(d))
                render_rs = repo / "crates/mare-cli/src/app/view/render.rs"
                render_rs.write_text(
                    render_rs.read_text()
                    + f"\nimpl App {{\n    fn paint_audit(&self) -> {ret_ty} {{ unimplemented!() }}\n}}\n",
                    encoding="utf-8",
                )
                errs = check_repo(repo, self._mini_baseline())
                self.assertTrue(any("paint_audit" in e for e in errs), (ret_ty, errs))

    def test_ui_key_literal_outside_view_fails(self):
        for rel in (
            "crates/mare-cli/src/app/input/keys.rs",
            "crates/mare-tui/src/queue_keys.rs",
        ):
            with self.subTest(rel=rel), tempfile.TemporaryDirectory() as d:
                repo = self._make_mini_repo(Path(d))
                target = repo / rel
                target.parent.mkdir(parents=True, exist_ok=True)
                existing = target.read_text() if target.exists() else ""
                target.write_text(
                    existing + '\nfn hint() -> &\'static str { "Press Ctrl+Q" }\n',
                    encoding="utf-8",
                )
                errs = check_repo(repo, self._mini_baseline())
                self.assertTrue(
                    any("UI key-name literals" in e and rel in e for e in errs),
                    (rel, errs),
                )

    def test_cfg_test_and_exempt_files_pass(self):
        with tempfile.TemporaryDirectory() as d:
            repo = self._make_mini_repo(Path(d))
            keys_rs = repo / "crates/mare-cli/src/app/input/keys.rs"
            keys_rs.write_text(
                keys_rs.read_text()
                + "\n#[cfg(test)]\nmod tests {\n    fn t() { let _ = KeyCode::F(12); }\n}\n",
                encoding="utf-8",
            )
            tui_keys = repo / "crates/mare-tui/src/keys.rs"
            tui_keys.write_text(
                tui_keys.read_text() + "\nfn more() { let _ = KeyCode::Tab; }\n",
                encoding="utf-8",
            )
            self.assertEqual(check_repo(repo, self._mini_baseline()), [])

    def test_modal_variant_with_only_string_or_comment_lua_component_fails(self):
        cases = (
            'let _ = "lua_component("; vec![]',
            'let _ = r#"lua_component("#; vec![]',
            "// lua_component(\nvec![]",
            "/* lua_component( */\nvec![]",
            "let _ = self.not_lua_component(); vec![]",
        )
        for arm_body in cases:
            with self.subTest(arm_body=arm_body), tempfile.TemporaryDirectory() as d:
                repo = self._make_mini_repo(Path(d))
                modal_rs = repo / "crates/mare-cli/src/app/view/modal.rs"
                modal_rs.write_text(
                    "pub enum Modal {\n    Select { title: String },\n    Help { filter: String },\n"
                    "    Audit { title: String },\n}\n"
                    "impl App {\n    pub fn modal_box(&self, theme: &Theme) -> Vec<Line> {\n        match &self.modal {\n"
                    f"            Some(Modal::Audit {{ .. }}) => {{ {arm_body} }}\n"
                    "            _ => vec![],\n"
                    "        }\n    }\n}\n",
                    encoding="utf-8",
                )
                errs = check_repo(repo, self._mini_baseline())
                self.assertTrue(any("Modal::Audit" in e for e in errs), (arm_body, errs))

    def test_view_file_and_fn_with_only_string_lua_component_fails(self):
        with tempfile.TemporaryDirectory() as d:
            repo = self._make_mini_repo(Path(d))
            (repo / "crates/mare-cli/src/app/view/toast.rs").write_text(
                'pub fn render_toast(&self, theme: &Theme) -> Option<Node> {\n'
                '    let _ = "lua_component(";\n'
                "    None\n}\n",
                encoding="utf-8",
            )
            errs = check_repo(repo, self._mini_baseline())
            self.assertTrue(any("toast.rs" in e for e in errs), errs)
            self.assertTrue(any("render_toast" in e for e in errs), errs)

    def test_stale_baseline_counts_and_entries_fail(self):
        with tempfile.TemporaryDirectory() as d:
            repo = self._make_mini_repo(Path(d))
            b1 = self._mini_baseline()
            b1["hardcoded_keys"]["max_keycode_by_file"]["crates/mare-cli/src/app/input/keys.rs"] = 5
            errs1 = check_repo(repo, b1)
            self.assertTrue(any("baseline" in e.lower() and "keys.rs" in e for e in errs1), errs1)

            b2 = self._mini_baseline()
            b2["hardcoded_keys"]["max_ui_key_literals_by_file"]["crates/mare-cli/src/app/view/render.rs"] = 2
            errs2 = check_repo(repo, b2)
            self.assertTrue(any("baseline" in e.lower() and "render.rs" in e for e in errs2), errs2)

            b3 = self._mini_baseline()
            b3["rust_only_widgets"]["render_fns"].append(
                "crates/mare-cli/src/app/view/render.rs:nonexistent_fn"
            )
            errs3 = check_repo(repo, b3)
            self.assertTrue(any("nonexistent_fn" in e for e in errs3), errs3)

    def test_live_repo_baseline_passes(self):
        baseline = json.loads(DEFAULT_BASELINE.read_text(encoding="utf-8"))
        base_baseline = load_base_baseline(ROOT, DEFAULT_BASELINE)
        self.assertEqual(check_repo(ROOT, baseline, base_baseline=base_baseline), [])

    def test_inflated_baseline_with_new_ui_code_fails(self):
        with tempfile.TemporaryDirectory() as d:
            repo = self._make_mini_repo(Path(d))
            base = self._mini_baseline()

            # Inflate hardcoded_keys count alongside adding a new KeyCode::
            keys_rs = repo / "crates/mare-cli/src/app/input/keys.rs"
            keys_rs.write_text(
                keys_rs.read_text() + "\nfn extra(k: KeyEvent) { let _ = k.code == KeyCode::F(12); }\n",
                encoding="utf-8",
            )
            inflated = json.loads(json.dumps(base))
            inflated["hardcoded_keys"]["max_keycode_by_file"]["crates/mare-cli/src/app/input/keys.rs"] = 2

            errs = check_repo(repo, inflated, base_baseline=base)
            self.assertTrue(any("baseline-growth" in e and "keys.rs" in e for e in errs), errs)

            # Inflate rust_only_widgets alongside adding a new Modal variant
            modal_rs = repo / "crates/mare-cli/src/app/view/modal.rs"
            modal_rs.write_text(
                "pub enum Modal {\n    Select { title: String },\n    Help { filter: String },\n    Toast { msg: String },\n}\n"
                "impl App {\n    pub fn modal_box(&self, theme: &Theme) -> Vec<Line> { vec![] }\n}\n",
                encoding="utf-8",
            )
            inflated_modal = json.loads(json.dumps(base))
            inflated_modal["rust_only_widgets"]["modal_variants"].append("Toast")
            errs_modal = check_repo(repo, inflated_modal, base_baseline=base)
            self.assertTrue(
                any("baseline-growth" in e and "Toast" in e for e in errs_modal), errs_modal
            )

    def test_git_merge_base_rejects_inflated_baseline_and_allows_shrinking(self):
        with tempfile.TemporaryDirectory() as d:
            repo = self._make_mini_repo(Path(d))
            baseline_path = repo / ".config/ui_ratchet.json"
            baseline_path.parent.mkdir(parents=True, exist_ok=True)
            base = self._mini_baseline()
            baseline_path.write_text(json.dumps(base, indent=2), encoding="utf-8")

            # Without git history / resolvable merge-base, load_base_baseline must fail loudly.
            with self.assertRaises(RuntimeError):
                load_base_baseline(repo, baseline_path)

            def git(*args: str) -> None:
                subprocess.run(
                    ["git", "-C", str(repo), *args],
                    check=True,
                    capture_output=True,
                    text=True,
                )

            git("init")
            git("checkout", "-B", "main")
            git("config", "user.email", "test@example.com")
            git("config", "user.name", "Test")
            git("add", ".")
            git("commit", "-m", "base")

            git("checkout", "-b", "feat/inflate")
            keys_rs = repo / "crates/mare-cli/src/app/input/keys.rs"
            keys_rs.write_text(
                keys_rs.read_text() + "\nfn extra(k: KeyEvent) { let _ = k.code == KeyCode::F(12); }\n",
                encoding="utf-8",
            )
            inflated = json.loads(json.dumps(base))
            inflated["hardcoded_keys"]["max_keycode_by_file"]["crates/mare-cli/src/app/input/keys.rs"] = 2
            baseline_path.write_text(json.dumps(inflated, indent=2), encoding="utf-8")
            git("add", ".")
            git("commit", "-m", "inflate baseline and add keycode")

            loaded_base = load_base_baseline(repo, baseline_path)
            self.assertEqual(loaded_base, base)
            errs = check_repo(repo, inflated, base_baseline=loaded_base)
            self.assertTrue(any("baseline-growth" in e and "keys.rs" in e for e in errs), errs)

            # Explicit --base ref works and shrinking baseline is allowed.
            keys_rs.write_text("fn handle(k: KeyEvent) {}\n", encoding="utf-8")
            shrunk = json.loads(json.dumps(base))
            shrunk["hardcoded_keys"]["max_keycode_by_file"]["crates/mare-cli/src/app/input/keys.rs"] = 0
            baseline_path.write_text(json.dumps(shrunk, indent=2), encoding="utf-8")
            explicit_base = load_base_baseline(repo, baseline_path, base_ref="main")
            self.assertEqual(check_repo(repo, shrunk, base_baseline=explicit_base), [])

            # Invalid explicit --base ref raises RuntimeError rather than silently passing.
            with self.assertRaises(RuntimeError):
                load_base_baseline(repo, baseline_path, base_ref="nonexistent-ref")

    def test_bootstrap_when_merge_base_lacks_baseline_and_rejects_subsequent_inflation(self):
        with tempfile.TemporaryDirectory() as d:
            repo = self._make_mini_repo(Path(d))

            def git(*args: str) -> None:
                subprocess.run(
                    ["git", "-C", str(repo), *args],
                    check=True,
                    capture_output=True,
                    text=True,
                )

            git("init")
            git("checkout", "-B", "main")
            git("config", "user.email", "test@example.com")
            git("config", "user.name", "Test")
            git("add", ".")
            git("commit", "-m", "main without baseline")

            # Feature branch introduces initial baseline file while main lacks it.
            git("checkout", "-b", "feat/bootstrap")
            baseline_path = repo / ".config/ui_ratchet.json"
            baseline_path.parent.mkdir(parents=True, exist_ok=True)
            base = self._mini_baseline()
            baseline_path.write_text(json.dumps(base, indent=2), encoding="utf-8")
            git("add", ".")
            git("commit", "-m", "establish initial baseline")

            loaded_base, bootstrap_notice = resolve_base_baseline(repo, baseline_path, base_ref="main")
            self.assertEqual(loaded_base, base)
            self.assertIsNotNone(bootstrap_notice)
            self.assertIn("bootstrap", bootstrap_notice.lower())
            self.assertEqual(check_repo(repo, base, base_baseline=loaded_base), [])

            # Merge into main; subsequent branch that inflates baseline must be rejected.
            git("checkout", "main")
            git("merge", "--no-ff", "feat/bootstrap", "-m", "merge initial baseline")
            git("checkout", "-b", "feat/post-bootstrap-inflate")
            keys_rs = repo / "crates/mare-cli/src/app/input/keys.rs"
            keys_rs.write_text(
                keys_rs.read_text() + "\nfn extra(k: KeyEvent) { let _ = k.code == KeyCode::F(12); }\n",
                encoding="utf-8",
            )
            inflated = json.loads(json.dumps(base))
            inflated["hardcoded_keys"]["max_keycode_by_file"]["crates/mare-cli/src/app/input/keys.rs"] = 2
            baseline_path.write_text(json.dumps(inflated, indent=2), encoding="utf-8")
            git("add", ".")
            git("commit", "-m", "inflate after bootstrap")

            post_base, post_notice = resolve_base_baseline(repo, baseline_path, base_ref="main")
            self.assertEqual(post_base, base)
            self.assertIsNone(post_notice)
            errs = check_repo(repo, inflated, base_baseline=post_base)
            self.assertTrue(any("baseline-growth" in e and "keys.rs" in e for e in errs), errs)

    def test_cli_entrypoint_bootstrap_and_inflation_rejection(self):
        with tempfile.TemporaryDirectory() as d:
            repo = self._make_mini_repo(Path(d))

            def git(*args: str) -> None:
                subprocess.run(
                    ["git", "-C", str(repo), *args],
                    check=True,
                    capture_output=True,
                    text=True,
                )

            def run_cli(
                *extra: str, env_overrides: dict[str, str] | None = None
            ) -> subprocess.CompletedProcess[str]:
                env = os.environ.copy()
                env.pop("MARE_UI_RATCHET_BASE", None)
                if env_overrides:
                    env.update(env_overrides)
                return subprocess.run(
                    [sys.executable, str(Path(__file__).resolve()), "--root", str(repo), *extra],
                    capture_output=True,
                    text=True,
                    env=env,
                    check=False,
                )

            git("init")
            git("checkout", "-B", "main")
            git("config", "user.email", "test@example.com")
            git("config", "user.name", "Test")
            git("add", ".")
            git("commit", "-m", "main without baseline")

            # Initial bootstrap commit: matching baseline succeeds with bootstrap notice.
            git("checkout", "-b", "feat/bootstrap")
            baseline_path = repo / ".config/ui_ratchet.json"
            baseline_path.parent.mkdir(parents=True, exist_ok=True)
            base = self._mini_baseline()
            baseline_path.write_text(json.dumps(base, indent=2), encoding="utf-8")
            git("add", ".")
            git("commit", "-m", "establish initial baseline")

            ok_boot = run_cli()
            self.assertEqual(ok_boot.returncode, 0, ok_boot.stderr)
            self.assertIn("ui ratchet: ok (bootstrap)", ok_boot.stdout)
            self.assertIn("NOTICE: bootstrap:", ok_boot.stderr)

            # Bootstrap commit with inflated baseline (exceeding actual repo) fails.
            bad_boot_cfg = json.loads(json.dumps(base))
            bad_boot_cfg["hardcoded_keys"]["max_keycode_by_file"][
                "crates/mare-cli/src/app/input/keys.rs"
            ] = 99
            baseline_path.write_text(json.dumps(bad_boot_cfg, indent=2), encoding="utf-8")
            bad_boot = run_cli()
            self.assertEqual(bad_boot.returncode, 1)
            self.assertIn("baseline-sync", bad_boot.stderr)

            # Bootstrap commit that ALSO adds new KeyCode:: alongside initial baseline must fail.
            keys_rs = repo / "crates/mare-cli/src/app/input/keys.rs"
            orig_keys = keys_rs.read_text(encoding="utf-8")
            keys_rs.write_text(
                orig_keys + "\nfn extra_boot(k: KeyEvent) { let _ = k.code == KeyCode::F(11); }\n",
                encoding="utf-8",
            )
            boot_grow_cfg = json.loads(json.dumps(base))
            boot_grow_cfg["hardcoded_keys"]["max_keycode_by_file"][
                "crates/mare-cli/src/app/input/keys.rs"
            ] = 2
            baseline_path.write_text(json.dumps(boot_grow_cfg, indent=2), encoding="utf-8")
            boot_grow = run_cli()
            self.assertEqual(boot_grow.returncode, 1, boot_grow.stdout + boot_grow.stderr)
            self.assertIn("baseline-growth", boot_grow.stderr)
            keys_rs.write_text(orig_keys, encoding="utf-8")

            # Restore valid baseline, merge to main, then test source+baseline growth fails via CLI.
            baseline_path.write_text(json.dumps(base, indent=2), encoding="utf-8")
            git("checkout", "main")
            git("merge", "--no-ff", "feat/bootstrap", "-m", "merge initial baseline")
            git("checkout", "-b", "feat/inflate")
            keys_rs = repo / "crates/mare-cli/src/app/input/keys.rs"
            keys_rs.write_text(
                keys_rs.read_text() + "\nfn extra(k: KeyEvent) { let _ = k.code == KeyCode::F(12); }\n",
                encoding="utf-8",
            )
            inflated = json.loads(json.dumps(base))
            inflated["hardcoded_keys"]["max_keycode_by_file"][
                "crates/mare-cli/src/app/input/keys.rs"
            ] = 2
            baseline_path.write_text(json.dumps(inflated, indent=2), encoding="utf-8")
            git("add", ".")
            git("commit", "-m", "inflate source and baseline together")

            inflate_res = run_cli()
            self.assertEqual(inflate_res.returncode, 1)
            self.assertIn("baseline-growth", inflate_res.stderr)

    def test_main_branch_false_positives_modal_id_and_placeholder_enter(self):
        with tempfile.TemporaryDirectory() as d:
            repo = self._make_mini_repo(Path(d))
            modal_rs = repo / "crates/mare-cli/src/app/view/modal.rs"
            modal_rs.write_text(
                modal_rs.read_text(encoding="utf-8")
                + "\nimpl Modal {\n"
                + "    pub(in crate::app) fn modal_id(&self) -> Option<u64> {\n"
                + "        match self { _ => None }\n"
                + "    }\n"
                + "}\n",
                encoding="utf-8",
            )
            ui_q = repo / "crates/mare-binding/src/ui_questions.rs"
            ui_q.parent.mkdir(parents=True, exist_ok=True)
            ui_q.write_text(
                'fn ask() -> (&\'static str, &\'static str) {\n'
                '    ("Enter answer...", "Enter custom answer...")\n'
                '}\n',
                encoding="utf-8",
            )
            baseline_path = repo / ".config/ui_ratchet.json"
            baseline_path.parent.mkdir(parents=True, exist_ok=True)
            baseline_path.write_text(json.dumps(self._mini_baseline(), indent=2), encoding="utf-8")

            for args in (
                ["git", "-C", str(repo), "init"],
                ["git", "-C", str(repo), "checkout", "-B", "main"],
                ["git", "-C", str(repo), "config", "user.email", "test@example.com"],
                ["git", "-C", str(repo), "config", "user.name", "Test"],
                ["git", "-C", str(repo), "add", "."],
                ["git", "-C", str(repo), "commit", "-m", "base"],
            ):
                subprocess.run(args, check=True, capture_output=True, text=True)

            env = os.environ.copy()
            env.pop("MARE_UI_RATCHET_BASE", None)
            res = subprocess.run(
                [sys.executable, str(Path(__file__).resolve()), "--root", str(repo)],
                capture_output=True,
                text=True,
                env=env,
                check=False,
            )
            self.assertEqual(res.returncode, 0, res.stderr)

    def test_missing_merge_base_fails_instead_of_silently_passing(self):
        with tempfile.TemporaryDirectory() as d:
            repo = self._make_mini_repo(Path(d))
            baseline_path = repo / ".config/ui_ratchet.json"
            baseline_path.parent.mkdir(parents=True, exist_ok=True)
            baseline_path.write_text(json.dumps(self._mini_baseline(), indent=2), encoding="utf-8")

            for args in (
                ["git", "-C", str(repo), "init"],
                ["git", "-C", str(repo), "checkout", "-B", "feat/no-main"],
                ["git", "-C", str(repo), "config", "user.email", "test@example.com"],
                ["git", "-C", str(repo), "config", "user.name", "Test"],
                ["git", "-C", str(repo), "add", "."],
                ["git", "-C", str(repo), "commit", "-m", "only feature branch"],
            ):
                subprocess.run(args, check=True, capture_output=True, text=True)

            env = os.environ.copy()
            env.pop("MARE_UI_RATCHET_BASE", None)
            res = subprocess.run(
                [sys.executable, str(Path(__file__).resolve()), "--root", str(repo)],
                capture_output=True,
                text=True,
                env=env,
                check=False,
            )
            self.assertEqual(res.returncode, 1, res.stdout + res.stderr)
            self.assertIn("merge-base", res.stderr.lower())

    def test_direct_commit_on_main_inflation_rejected(self):
        with tempfile.TemporaryDirectory() as d:
            repo = self._make_mini_repo(Path(d))
            baseline_path = repo / ".config/ui_ratchet.json"
            baseline_path.parent.mkdir(parents=True, exist_ok=True)
            base = self._mini_baseline()
            baseline_path.write_text(json.dumps(base, indent=2), encoding="utf-8")

            def git(*args: str) -> None:
                subprocess.run(
                    ["git", "-C", str(repo), *args],
                    check=True,
                    capture_output=True,
                    text=True,
                )

            def run_cli(
                *extra: str, env_overrides: dict[str, str] | None = None
            ) -> subprocess.CompletedProcess[str]:
                env = os.environ.copy()
                env.pop("MARE_UI_RATCHET_BASE", None)
                if env_overrides:
                    env.update(env_overrides)
                return subprocess.run(
                    [sys.executable, str(Path(__file__).resolve()), "--root", str(repo), *extra],
                    capture_output=True,
                    text=True,
                    env=env,
                    check=False,
                )

            git("init")
            git("checkout", "-B", "main")
            git("config", "user.email", "test@example.com")
            git("config", "user.name", "Test")
            git("add", ".")
            git("commit", "-m", "initial baseline on main")

            # Initial commit on main (no parent) should still pass cleanly.
            init_res = run_cli()
            self.assertEqual(init_res.returncode, 0, init_res.stdout + init_res.stderr)

            # Direct commit on main that adds KeyCode:: and inflates baseline together must fail.
            keys_rs = repo / "crates/mare-cli/src/app/input/keys.rs"
            keys_rs.write_text(
                keys_rs.read_text(encoding="utf-8")
                + "\nfn extra_on_main(k: KeyEvent) { let _ = k.code == KeyCode::F(12); }\n",
                encoding="utf-8",
            )
            inflated = json.loads(json.dumps(base))
            inflated["hardcoded_keys"]["max_keycode_by_file"][
                "crates/mare-cli/src/app/input/keys.rs"
            ] = 2
            baseline_path.write_text(json.dumps(inflated, indent=2), encoding="utf-8")
            git("add", ".")
            git("commit", "-m", "direct commit on main inflating baseline and counts")

            main_res = run_cli()
            self.assertEqual(main_res.returncode, 1, main_res.stdout + main_res.stderr)
            self.assertIn("baseline-growth", main_res.stderr)

            explicit_res = run_cli("--base", "HEAD~1")
            self.assertEqual(explicit_res.returncode, 1, explicit_res.stdout + explicit_res.stderr)
            self.assertIn("baseline-growth", explicit_res.stderr)

            explicit_main_res = run_cli("--base", "main")
            self.assertEqual(
                explicit_main_res.returncode, 1, explicit_main_res.stdout + explicit_main_res.stderr
            )
            self.assertIn("baseline-growth", explicit_main_res.stderr)

            env_main_res = run_cli(env_overrides={"MARE_UI_RATCHET_BASE": "main"})
            self.assertEqual(env_main_res.returncode, 1, env_main_res.stdout + env_main_res.stderr)
            self.assertIn("baseline-growth", env_main_res.stderr)

    def test_shrink_on_main_then_uncommitted_growth_rejected(self):
        with tempfile.TemporaryDirectory() as d:
            repo = self._make_mini_repo(Path(d))
            keys_rs = repo / "crates/mare-cli/src/app/input/keys.rs"
            keys_rs.write_text(
                keys_rs.read_text(encoding="utf-8")
                + "\nfn second(k: KeyEvent) { let _ = k.code == KeyCode::F(2); }\n",
                encoding="utf-8",
            )
            baseline_path = repo / ".config/ui_ratchet.json"
            baseline_path.parent.mkdir(parents=True, exist_ok=True)
            base_2 = self._mini_baseline()
            base_2["hardcoded_keys"]["max_keycode_by_file"][
                "crates/mare-cli/src/app/input/keys.rs"
            ] = 2
            baseline_path.write_text(json.dumps(base_2, indent=2), encoding="utf-8")

            def git(*args: str) -> None:
                subprocess.run(
                    ["git", "-C", str(repo), *args],
                    check=True,
                    capture_output=True,
                    text=True,
                )

            def run_cli(
                *extra: str, env_overrides: dict[str, str] | None = None
            ) -> subprocess.CompletedProcess[str]:
                env = os.environ.copy()
                env.pop("MARE_UI_RATCHET_BASE", None)
                if env_overrides:
                    env.update(env_overrides)
                return subprocess.run(
                    [sys.executable, str(Path(__file__).resolve()), "--root", str(repo), *extra],
                    capture_output=True,
                    text=True,
                    env=env,
                    check=False,
                )

            git("init")
            git("checkout", "-B", "main")
            git("config", "user.email", "test@example.com")
            git("config", "user.name", "Test")
            git("add", ".")
            git("commit", "-m", "main with budget 2")

            # HEAD on main shrinks budget from 2 to 0.
            keys_rs.write_text("fn handle(k: KeyEvent) {}\n", encoding="utf-8")
            shrunk_0 = self._mini_baseline()
            shrunk_0["hardcoded_keys"]["max_keycode_by_file"][
                "crates/mare-cli/src/app/input/keys.rs"
            ] = 0
            baseline_path.write_text(json.dumps(shrunk_0, indent=2), encoding="utf-8")
            git("add", ".")
            git("commit", "-m", "shrink budget to 0 on main")

            clean_res = run_cli()
            self.assertEqual(clean_res.returncode, 0, clean_res.stdout + clean_res.stderr)

            # Uncommitted working tree inflates back to 1 (still < HEAD^1's 2, but > HEAD's 0).
            keys_rs.write_text(
                "fn handle(k: KeyEvent) { let _ = k.code == KeyCode::Enter; }\n",
                encoding="utf-8",
            )
            inflated_1 = self._mini_baseline()
            inflated_1["hardcoded_keys"]["max_keycode_by_file"][
                "crates/mare-cli/src/app/input/keys.rs"
            ] = 1
            baseline_path.write_text(json.dumps(inflated_1, indent=2), encoding="utf-8")

            for label, res in (
                ("default", run_cli()),
                ("--base main", run_cli("--base", "main")),
                ("MARE_UI_RATCHET_BASE=main", run_cli(env_overrides={"MARE_UI_RATCHET_BASE": "main"})),
            ):
                with self.subTest(case=label):
                    self.assertEqual(res.returncode, 1, res.stdout + res.stderr)
                    self.assertIn("baseline-growth", res.stderr)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true", help="Run ratchet self-tests")
    parser.add_argument("--root", type=Path, default=ROOT, help="Repository root (default: this script's repo)")
    parser.add_argument("--baseline", type=Path, help="Baseline JSON (default: <root>/.config/ui_ratchet.json)")
    parser.add_argument("--base", help="Base git ref (default: auto-detect main/origin/main)")
    args = parser.parse_args()

    if args.self_test:
        suite = unittest.defaultTestLoader.loadTestsFromTestCase(UiRatchetSelfTests)
        result = unittest.TextTestRunner(verbosity=2).run(suite)
        return 0 if result.wasSuccessful() else 1

    root = args.root.resolve()
    baseline_path = args.baseline.resolve() if args.baseline is not None else root / ".config/ui_ratchet.json"
    baseline = json.loads(baseline_path.read_text(encoding="utf-8"))
    try:
        violations, bootstrap_notice = check_repo_against_base(
            root, baseline_path, baseline, base_ref=args.base
        )
    except (RuntimeError, ValueError, json.JSONDecodeError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1
    if bootstrap_notice is not None:
        print(f"NOTICE: {bootstrap_notice}", file=sys.stderr)
    if violations:
        for v in violations:
            print(f"ERROR: {v}", file=sys.stderr)
        return 1
    print("ui ratchet: ok (bootstrap)" if bootstrap_notice is not None else "ui ratchet: ok")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
