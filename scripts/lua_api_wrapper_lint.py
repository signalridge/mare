#!/usr/bin/env python3
"""Enforce that Lua callables register only through `mare_shared::lua::reg`.

Any occurrence of raw mlua callable registration APIs (`create_async_function`,
`create_function`, `add_async_method`, `add_method`, `add_meta_method`, etc.)
anywhere under `crates/` outside `crates/mare-shared/src/lua/reg.rs` — whether
called via dot method, multiline chain, qualified Rust path (`mlua::...`), or
method reference/closure — is forbidden so bindings cannot bypass the runtime
parity manifest. Stdlib-only.
"""

from __future__ import annotations

import argparse
import pathlib
import sys
import tempfile
import unittest

WRAPPER_REL = pathlib.Path("crates/mare-shared/src/lua/reg.rs")
# reg.rs's own unit tests (`#[path = "reg_tests.rs"] mod tests;`) are part of the wrapper.
WRAPPER_RELS = frozenset({WRAPPER_REL, WRAPPER_REL.with_name("reg_tests.rs")})
WORKER_ALLOWED_RELS = frozenset(
    pathlib.Path("crates/mare-binding/src/sandbox") / name for name in ("worker.rs", "timers.rs", "local.rs", "bridge.rs")
)
WORKER_HELPERS = frozenset({"worker_sync_fn", "worker_async_fn"})
TEST_HELPERS = frozenset({"test_sync_fn", "test_sync_fn_mut", "test_async_fn"})
TEST_ONLY_FILENAMES = frozenset({"tests.rs", "test_support.rs"})
FORBIDDEN_IDENTIFIERS = frozenset(
    {
        "create_async_function",
        "add_async_method",
        "add_async_method_mut",
        "add_async_method_once",
        "add_async_function",
        "add_async_function_mut",
        "add_async_meta_method",
        "add_async_meta_method_mut",
        "add_async_meta_function",
        "add_async_meta_function_mut",
        "create_function",
        "create_function_mut",
        "add_method",
        "add_method_mut",
        "add_method_once",
        "add_function",
        "add_function_mut",
        "add_meta_method",
        "add_meta_method_mut",
        "add_meta_function",
        "add_meta_function_mut",
    }
)


def _is_ident_start(ch: str) -> bool:
    return ch == "_" or ("a" <= ch <= "z") or ("A" <= ch <= "Z")


def _is_ident_cont(ch: str) -> bool:
    return _is_ident_start(ch) or ("0" <= ch <= "9")


def tokenize_rust(src: str):
    """Yield `(kind, text, line_no)` tokens outside Rust comments and string/char literals."""
    i = 0
    n = len(src)
    line = 1
    while i < n:
        ch = src[i]
        if ch == "\n":
            line += 1
            i += 1
            continue

        # Line comment
        if ch == "/" and i + 1 < n and src[i + 1] == "/":
            i += 2
            while i < n and src[i] != "\n":
                i += 1
            continue

        # Nested block comment
        if ch == "/" and i + 1 < n and src[i + 1] == "*":
            depth = 1
            i += 2
            while i < n and depth > 0:
                if src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1
                    i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1
                    i += 2
                else:
                    if src[i] == "\n":
                        line += 1
                    i += 1
            continue

        prev_is_ident = i > 0 and _is_ident_cont(src[i - 1])

        # Raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#
        if not prev_is_ident and ch in ("r", "b", "c"):
            r_idx = i + 1 if ch in ("b", "c") else i
            if (ch == "r" or (r_idx < n and src[r_idx] == "r")) and r_idx < n:
                k = r_idx + 1
                hashes = 0
                while k < n and src[k] == "#":
                    hashes += 1
                    k += 1
                if k < n and src[k] == '"':
                    i = k + 1
                    end_delim = '"' + ("#" * hashes)
                    while i < n:
                        if src.startswith(end_delim, i):
                            i += len(end_delim)
                            break
                        if src[i] == "\n":
                            line += 1
                        i += 1
                    continue

        # Raw identifier: r#ident
        if not prev_is_ident and ch == "r" and i + 2 < n and src[i + 1] == "#" and _is_ident_start(src[i + 2]):
            i += 2
            start = i
            while i < n and _is_ident_cont(src[i]):
                i += 1
            yield "ident", src[start:i], line
            continue

        # Normal, byte, or C string literal
        if ch == '"' or (not prev_is_ident and ch in ("b", "c") and i + 1 < n and src[i + 1] == '"'):
            i += 1 if ch == '"' else 2
            while i < n:
                c = src[i]
                if c == "\\":
                    i += 1
                    if i < n:
                        if src[i] == "\n":
                            line += 1
                        i += 1
                    continue
                if c == '"':
                    i += 1
                    break
                if c == "\n":
                    line += 1
                i += 1
            continue

        # Byte character literal: b'...'
        if not prev_is_ident and ch == "b" and i + 1 < n and src[i + 1] == "'":
            i += 2
            while i < n:
                c = src[i]
                if c == "\\":
                    i += 2
                    continue
                if c == "'" or c == "\n":
                    if c == "\n":
                        line += 1
                    i += 1
                    break
                i += 1
            continue

        # Character literal vs lifetime ('a / 'static / '_)
        if ch == "'":
            if i + 1 < n and src[i + 1] == "\\":
                i += 2
                while i < n:
                    c = src[i]
                    if c == "\\":
                        i += 2
                        continue
                    if c == "'" or c == "\n":
                        if c == "\n":
                            line += 1
                        i += 1
                        break
                    i += 1
                continue
            if i + 2 < n and src[i + 2] == "'" and src[i + 1] not in ("\n", "\r", "'", "\\"):
                i += 3
                continue
            i += 1
            continue

        if _is_ident_start(ch):
            start = i
            i += 1
            while i < n and _is_ident_cont(src[i]):
                i += 1
            yield "ident", src[start:i], line
            continue

        if not ch.isspace():
            yield "punct", ch, line
        i += 1


def iter_rust_identifiers(src: str):
    """Yield `(identifier, line_no)` pairs outside Rust comments and literals."""
    for kind, text, line_no in tokenize_rust(src):
        if kind == "ident":
            yield text, line_no


def _is_test_only_path(rel: pathlib.Path) -> bool:
    parts = rel.parts
    name = rel.name
    return (
        any(p == "tests" or p.endswith("_tests") for p in parts)
        or name in TEST_ONLY_FILENAMES
        or name.endswith("_tests.rs")
        or "_tests_" in name
    )


def _is_cfg_test_attribute(attr_tokens: list[tuple[str, str]]) -> bool:
    """Return True if balanced tokens inside `#[...]` represent `cfg(test)` or `cfg(all(..., test, ...))`."""
    if len(attr_tokens) < 4 or attr_tokens[0] != ("ident", "cfg") or attr_tokens[1] != ("punct", "("):
        return False
    inner = attr_tokens[2:-1]
    if inner == [("ident", "test")]:
        return True
    if len(inner) >= 4 and inner[0] == ("ident", "all") and inner[1] == ("punct", "(") and inner[-1] == ("punct", ")"):
        args = inner[2:-1]
        depth = 0
        top_idents: list[str] = []
        current_ident: str | None = None
        for kind, text in args:
            if text in ("(", "[", "{"):
                depth += 1
                current_ident = None
            elif text in (")", "]", "}"):
                depth -= 1
                current_ident = None
            elif depth == 0:
                if kind == "punct" and text == ",":
                    if current_ident is not None:
                        top_idents.append(current_ident)
                    current_ident = None
                elif kind == "ident":
                    current_ident = text if current_ident is None else ""
                else:
                    current_ident = ""
        if current_ident:
            top_idents.append(current_ident)
        return "test" in top_idents
    return False


def find_violations(repo_root: pathlib.Path) -> list[tuple[pathlib.Path, int, str]]:
    crates_dir = repo_root / "crates"
    violations: list[tuple[pathlib.Path, int, str]] = []
    if not crates_dir.is_dir():
        return violations
    for rs_path in sorted(crates_dir.rglob("*.rs")):
        rel = rs_path.relative_to(repo_root)
        if rel in WRAPPER_RELS:
            continue
        raw = rs_path.read_text(encoding="utf-8")
        raw_lines = raw.splitlines()
        tokens = list(tokenize_rust(raw))
        seen_lines: set[int] = set()
        worker_allowed = rel in WORKER_ALLOWED_RELS
        is_test_path = _is_test_only_path(rel)

        brace_depth = 0
        paren_depth = 0
        bracket_depth = 0
        pending_cfg_test = False
        cfg_test_item_depth: int | None = None
        pending_cfg_test_item_depth: int | None = None
        pending_cfg_test_kind: str | None = None  # "semi" | "braced" | "other"

        idx = 0
        ntok = len(tokens)
        while idx < ntok:
            kind, tok, line_no = tokens[idx]
            if kind == "punct" and tok == "#":
                if idx + 1 < ntok and tokens[idx + 1][0] == "punct" and tokens[idx + 1][1] == "[":
                    j = idx + 2
                    bdepth = 1
                    attr_body: list[tuple[str, str]] = []
                    while j < ntok and bdepth > 0:
                        k2, t2, _ = tokens[j]
                        if k2 == "punct" and t2 == "[":
                            bdepth += 1
                        elif k2 == "punct" and t2 == "]":
                            bdepth -= 1
                            if bdepth == 0:
                                break
                        attr_body.append((k2, t2))
                        j += 1
                    if cfg_test_item_depth is None and _is_cfg_test_attribute(attr_body):
                        pending_cfg_test = True
                        pending_cfg_test_item_depth = brace_depth
                        pending_cfg_test_kind = None
                    idx = j + 1
                    continue

            if kind == "punct":
                in_item_header = paren_depth == 0 and bracket_depth == 0
                if tok == "(":
                    paren_depth += 1
                elif tok == ")":
                    paren_depth = max(0, paren_depth - 1)
                elif tok == "[":
                    bracket_depth += 1
                elif tok == "]":
                    bracket_depth = max(0, bracket_depth - 1)
                elif tok == "{":
                    prev_is_fat_arrow = (
                        idx >= 2 and tokens[idx - 2][:2] == ("punct", "=") and tokens[idx - 1][:2] == ("punct", ">")
                    )
                    if (
                        in_item_header
                        and pending_cfg_test
                        and cfg_test_item_depth is None
                        and brace_depth == pending_cfg_test_item_depth
                        and (pending_cfg_test_kind in (None, "braced") or (pending_cfg_test_kind == "other" and prev_is_fat_arrow))
                    ):
                        cfg_test_item_depth = brace_depth
                        pending_cfg_test = False
                        pending_cfg_test_item_depth = None
                        pending_cfg_test_kind = None
                    brace_depth += 1
                elif tok == "}":
                    brace_depth = max(0, brace_depth - 1)
                    if in_item_header and cfg_test_item_depth is not None and brace_depth == cfg_test_item_depth:
                        cfg_test_item_depth = None
                    if (
                        pending_cfg_test
                        and pending_cfg_test_item_depth is not None
                        and brace_depth < pending_cfg_test_item_depth
                    ):
                        pending_cfg_test = False
                        pending_cfg_test_item_depth = None
                        pending_cfg_test_kind = None
                elif tok == ";":
                    if in_item_header and pending_cfg_test and brace_depth == pending_cfg_test_item_depth:
                        pending_cfg_test = False
                        pending_cfg_test_item_depth = None
                        pending_cfg_test_kind = None
                elif tok == ",":
                    if (
                        in_item_header
                        and pending_cfg_test
                        and pending_cfg_test_kind == "other"
                        and brace_depth == pending_cfg_test_item_depth
                    ):
                        pending_cfg_test = False
                        pending_cfg_test_item_depth = None
                        pending_cfg_test_kind = None
                idx += 1
                continue

            if (
                pending_cfg_test
                and pending_cfg_test_kind is None
                and brace_depth == pending_cfg_test_item_depth
                and paren_depth == 0
                and bracket_depth == 0
            ):
                if tok in ("pub", "async", "unsafe", "default", "extern"):
                    pass
                elif tok in ("use", "static", "type", "let", "crate"):
                    pending_cfg_test_kind = "semi"
                elif tok == "const":
                    k_idx = idx + 1
                    while k_idx < ntok and tokens[k_idx][0] == "ident" and tokens[k_idx][1] in ("unsafe", "extern"):
                        k_idx += 1
                    is_const_fn = (
                        k_idx < ntok
                        and tokens[k_idx][:2] == ("ident", "fn")
                        and not (k_idx + 1 < ntok and tokens[k_idx + 1][:2] == ("punct", ":"))
                    )
                    pending_cfg_test_kind = "braced" if is_const_fn else "semi"
                elif tok in ("fn", "mod", "struct", "enum", "trait", "impl", "union", "macro_rules"):
                    pending_cfg_test_kind = "braced"
                else:
                    pending_cfg_test_kind = "other"

            in_test_scope = is_test_path or cfg_test_item_depth is not None or pending_cfg_test
            snippet = raw_lines[line_no - 1].strip() if line_no <= len(raw_lines) else tok
            if tok in FORBIDDEN_IDENTIFIERS and line_no not in seen_lines:
                seen_lines.add(line_no)
                violations.append((rel, line_no, f"{tok}: {snippet}"))
            elif tok in WORKER_HELPERS and not worker_allowed and line_no not in seen_lines:
                seen_lines.add(line_no)
                violations.append((rel, line_no, f"{tok} outside worker VM modules: {snippet}"))
            elif tok in TEST_HELPERS and not in_test_scope and line_no not in seen_lines:
                seen_lines.add(line_no)
                violations.append((rel, line_no, f"{tok} outside test scope: {snippet}"))
            idx += 1
    return violations


def check_repo(repo_root: pathlib.Path | None = None) -> int:
    root = repo_root or pathlib.Path(__file__).resolve().parent.parent
    violations = find_violations(root)
    if violations:
        for rel, line_no, snippet in violations:
            print(
                f"{rel}:{line_no}: direct raw mlua registration outside {WRAPPER_REL}; "
                f"use mare_shared::lua::reg::* instead ({snippet})",
                file=sys.stderr,
            )
        return 1
    print("lua_api_wrapper_lint: OK (0 direct raw Lua registrations outside wrapper)")
    return 0


def self_test() -> None:
    class Tests(unittest.TestCase):
        def _run_on_source(self, source: str) -> list[tuple[pathlib.Path, int, str]]:
            with tempfile.TemporaryDirectory() as tmp:
                root = pathlib.Path(tmp)
                (root / "crates/mare-shared/src/lua").mkdir(parents=True)
                (root / WRAPPER_REL).write_text(
                    "pub fn async_fn() { lua.create_async_function(|_, ()| async { Ok(()) }); }\n",
                    encoding="utf-8",
                )
                (root / "crates/mare-binding/src").mkdir(parents=True)
                (root / "crates/mare-binding/src/probe.rs").write_text(source, encoding="utf-8")
                return find_violations(root)

        def test_detects_all_forbidden_call_forms(self) -> None:
            source = (
                "// .create_async_function comment is fine\n"
                "/* nested /* add_method */ still comment */\n"
                'let _s = ".add_async_method string is fine";\n'
                'let _r = r#".create_function raw string"#;\n'
                'let _br = br#"add_meta_method"#;\n'
                "let _c: char = '\"';\n"
                "fn life<'static>() { let _x = 'a'; }\n"
                "lua.create_async_function(|_, ()| async { Ok(()) });\n"
                "lua\n"
                "    .\n"
                "    create_function(|_, ()| Ok(()));\n"
                'mlua::Lua::create_async_function(&lua, |_, ()| async { Ok(()) });\n'
                'm.\nadd_async_method("bar", |_, _, ()| async { Ok(()) });\n'
                "let f = mlua::UserDataMethods::add_method;\n"
                "let g = Scope::add_async_method_mut;\n"
                "let r#match = 1;\n"
            )
            found = self._run_on_source(source)
            lines = [entry[1] for entry in found]
            self.assertEqual(lines, [8, 11, 12, 14, 15, 16], found)

        def test_passes_with_wrapper_calls_and_lifetime_before_valid_code(self) -> None:
            source = (
                "pub fn install<'a>(lua: &'a mlua::Lua) -> mlua::Result<()> {\n"
                '    let _q = r#"create_function add_method create_async_function"#;\n'
                '    reg::async_fn(lua, "mare.ok", |_, ()| async { Ok(()) })?;\n'
                '    reg::sync_fn(lua, "mare.sync", |_, ()| Ok(()))?;\n'
                '    reg::async_method(m, "mare.Ok", "run", |_, _, ()| async { Ok(()) });\n'
                '    reg::sync_method(m, "mare.Ok", "stat", |_, _, ()| Ok(()));\n'
                "    Ok(())\n"
                "}\n"
            )
            self.assertEqual(self._run_on_source(source), [])

        def test_enforces_worker_and_test_helper_scopes(self) -> None:
            bad = (
                "pub fn leak(lua: &mlua::Lua) {\n"
                "    let _ = reg::worker_sync_fn(lua, |_, ()| Ok(()));\n"
                "    let _ = reg::test_sync_fn(lua, |_, ()| Ok(()));\n"
                "    // #[cfg(test)] inside a comment must NOT open test scope!\n"
                "    let _ = reg::test_async_fn(lua, |_, ()| async { Ok(()) });\n"
                "}\n"
                "#[cfg(test)]\n"
                "mod tests {\n"
                "    fn ok(lua: &mlua::Lua) {\n"
                "        if true { let _ = reg::test_async_fn(lua, |_, ()| async { Ok(()) }); }\n"
                "    }\n"
                "}\n"
                "pub fn after_cfg_test_mod_closes(lua: &mlua::Lua) {\n"
                "    let _ = reg::test_sync_fn(lua, |_, ()| Ok(()));\n"
                "}\n"
                "#[cfg(not(test))]\n"
                "pub fn not_test_fn(lua: &mlua::Lua) {\n"
                "    let _ = reg::test_sync_fn(lua, |_, ()| Ok(()));\n"
                "}\n"
                "#[cfg(test)]\n"
                "#[allow(dead_code)]\n"
                "use mare_shared::lua::reg::test_sync_fn;\n"
                "#[cfg(test)]\n"
                "use mare_shared::lua::{reg::test_async_fn};\n"
                "#[cfg(test)]\n"
                "const ARR_OK: [fn(&mlua::Lua); 1] = [reg::test_sync_fn];\n"
                "#[cfg(test)]\n"
                "fn arr_ret_ok(lua: &mlua::Lua) -> [u8; { 2 }] {\n"
                "    let _ = reg::test_sync_fn(lua, |_, ()| Ok(()));\n"
                "    [0; 2]\n"
                "}\n"
                "#[cfg(test)]\n"
                "const BLOCK_OK: () = { let _ = reg::test_sync_fn; };\n"
                "#[cfg(test)]\n"
                'extern "C" { fn ext_ok(); }\n'
                "#[cfg(test)]\n"
                "fn generic_ok<A, B>(lua: &mlua::Lua) {\n"
                "    let _ = reg::test_sync_fn(lua, |_, ()| Ok(()));\n"
                "}\n"
                "struct FieldCfg { #[cfg(test)] f: u8 }\n"
                "enum VariantCfg { #[cfg(test)] TestOnly, Prod }\n"
                "fn match_arm_cfg(x: u8) -> u8 {\n"
                "    match x {\n"
                "        #[cfg(test)] 0 => 1,\n"
                "        _ => 2,\n"
                "    }\n"
                "}\n"
                "pub fn after_cfg_test_use(lua: &mlua::Lua) {\n"
                "    let _ = reg::test_sync_fn(lua, |_, ()| Ok(()));\n"
                "}\n"
            )
            found = self._run_on_source(bad)
            self.assertEqual([entry[1] for entry in found], [2, 3, 5, 14, 18, 49], found)

        def test_cfg_test_compound_items_and_production_leaks(self) -> None:
            source = (
                "#[cfg(test)]\n"
                "const VALUE: () = if true {\n"
                "    let _ = reg::test_sync_fn;\n"
                "} else {\n"
                "    let _ = reg::test_sync_fn;\n"
                "};\n"
                "pub fn leak_after_if_else_const(lua: &mlua::Lua) {\n"
                "    let _ = reg::test_sync_fn(lua, |_, ()| Ok(()));\n"
                "}\n"
                "#[cfg(test)]\n"
                "pub(crate) static STAT_OK: () = if false { () } else {\n"
                "    let _ = reg::test_async_fn;\n"
                "};\n"
                "#[cfg(test)]\n"
                "const fn const_fn_ok(lua: &mlua::Lua) {\n"
                "    let _ = reg::test_sync_fn(lua, |_, ()| Ok(()));\n"
                "}\n"
                "pub fn leak_after_const_fn(lua: &mlua::Lua) {\n"
                "    let _ = reg::test_sync_fn(lua, |_, ()| Ok(()));\n"
                "}\n"
                "struct FieldFn {\n"
                "    #[cfg(test)] f: fn(&mlua::Lua),\n"
                "    g: fn(&mlua::Lua),\n"
                "}\n"
                "fn match_if_arm(x: u8) {\n"
                "    match x {\n"
                "        #[cfg(test)] 0 => if true { let _ = reg::test_sync_fn; } else { let _ = reg::test_sync_fn; },\n"
                "        _ => { let _ = reg::test_sync_fn; }\n"
                "    }\n"
                "}\n"
                "fn match_block_arm(x: u8) {\n"
                "    match x {\n"
                "        #[cfg(test)] 0 => { let _ = reg::test_sync_fn; }\n"
                "        _ => { let _ = reg::test_sync_fn; }\n"
                "    }\n"
                "}\n"
            )
            found = self._run_on_source(source)
            self.assertEqual([entry[1] for entry in found], [8, 19, 28, 34], found)

        def test_enforces_worker_helper_allowed_modules_only(self) -> None:
            with tempfile.TemporaryDirectory() as tmp:
                root = pathlib.Path(tmp)
                (root / "crates/mare-shared/src/lua").mkdir(parents=True)
                (root / WRAPPER_REL).write_text("pub fn ok() {}\n", encoding="utf-8")
                (root / "crates/mare-binding/src/sandbox").mkdir(parents=True)
                (root / "crates/mare-binding/src/sandbox/worker.rs").write_text(
                    "pub fn w(lua: &mlua::Lua) { let _ = reg::worker_sync_fn(lua, |_, ()| Ok(())); }\n",
                    encoding="utf-8",
                )
                (root / "crates/mare-binding/src/sandbox/execution.rs").write_text(
                    "pub fn h(lua: &mlua::Lua) { let _ = reg::worker_async_fn(lua, |_, ()| async { Ok(()) }); }\n",
                    encoding="utf-8",
                )
                found = find_violations(root)
                self.assertEqual(
                    [(str(p), ln) for p, ln, _ in found],
                    [("crates/mare-binding/src/sandbox/execution.rs", 1)],
                    found,
                )

    suite = unittest.defaultTestLoader.loadTestsFromTestCase(Tests)
    result = unittest.TextTestRunner(verbosity=0).run(suite)
    if not result.wasSuccessful():
        sys.exit(1)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true", help="Run unit self-tests")
    parser.add_argument("--root", type=pathlib.Path, default=pathlib.Path(__file__).resolve().parent.parent)
    args = parser.parse_args()
    if args.self_test:
        self_test()
        print("lua_api_wrapper_lint: self-test OK")
        return 0
    return check_repo(args.root)


if __name__ == "__main__":
    sys.exit(main())
