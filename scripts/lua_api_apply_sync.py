"""Static lint forbidding yielding calls and async wrappers inside built-in plugin `apply`."""

from __future__ import annotations

import re
import subprocess
import sys
from collections import Counter
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from lua_api_runner import ROOT, _unwrap_parens, ast_grep_matches, isolated_temp_dir

_BUILTIN_APPLY_YIELDING_CALLS = frozenset(
    {
        "coroutine.yield",
        "cordis.await",
        "cordis.tick",
        "mare.task.sleep",
        "mare.task.yield",
        "mare.task.select",
        "mare.task.timeout",
        "mare.fs.read",
        "mare.fs.read_window",
        "mare.fs.sniff",
        "mare.fs.write",
        "mare.fs.list",
        "mare.fs.walk",
        "mare.fs.remove",
        "mare.fs.watch",
        "mare.proc.run",
        "mare.http.request",
        "mare.http.stream",
        "loadfile",
        "dofile",
        "ui.select",
        "ui.confirm",
        "ui.input",
        "ui.ask",
        "mare.ui.select",
        "mare.ui.confirm",
        "mare.ui.input",
        "mare.ui.ask",
    }
)

# Strictly shrinking static lint exceptions for built-in plugin entry files whose `apply` still
# reaches a yielding API within the same file (directly or via an intra-file helper).
#
# Relationship with `DEFERRED_IO_BUILTINS` in
# `crates/mare-cli/tests/suite/plugins/builtin_apply_budgets.rs`:
# - This table covers static single-file yields.
# - `DEFERRED_IO_BUILTINS` covers cross-module yields observed at runtime during full boot.
#
# Both lists are now empty (0 exceptions) and enforce a one-way ratchet: any new entry or stale
# exception fails the lint/test.
_BUILTIN_APPLY_YIELD_EXCEPTIONS: dict[tuple[str, str], int] = {}

_CALLEE_PREFIX_RE = re.compile(r"^([A-Za-z_][A-Za-z0-9_.:]*(?:\s*\.\s*[A-Za-z_][A-Za-z0-9_]*)*)")
_SIMPLE_IDENT_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
_LOCAL_FN_NAME_RE = re.compile(
    r"^(?:local\s+function\s+([A-Za-z_][A-Za-z0-9_]*)\s*\(|local\s+([A-Za-z_][A-Za-z0-9_]*)\s*=\s*function\s*\()"
)
_TOP_LEVEL_SPAN = (-1, -1)
_REQUIRE_CALL_RE = re.compile(
    r"""^\s*require\s*(?:\(\s*(?:(['"])([\w.-]+)\1|\[\[([\w.-]+)\]\])\s*\)|(['"])([\w.-]+)\4|\[\[([\w.-]+)\]\])\s*$"""
)
_REQUIRE_IMMED_CALL_RE = re.compile(
    r"""^\s*(?:\(\s*)?require\s*(?:\(\s*(?:(['"])([\w.-]+)\1|\[\[([\w.-]+)\]\])\s*\)|(['"])([\w.-]+)\4|\[\[([\w.-]+)\]\])(?:\s*\))?\s*\("""
)
_REQUIRE_METHOD_CALL_RE = re.compile(
    r"""^\s*(?:\(\s*)?require\s*(?:\(\s*(?:(['"])([\w.-]+)\1|\[\[([\w.-]+)\]\])\s*\)|(['"])([\w.-]+)\4|\[\[([\w.-]+)\]\])(?:\s*\))?\s*[.:]\s*([A-Za-z_][A-Za-z0-9_]*)\s*\("""
)
_LOCAL_REQUIRE_BIND_RE = re.compile(
    r"""^\s*local\s+([A-Za-z_][A-Za-z0-9_]*)\s*=\s*require\s*(?:\(\s*(?:(['"])([\w.-]+)\2|\[\[([\w.-]+)\]\])\s*\)|(['"])([\w.-]+)\5|\[\[([\w.-]+)\]\])\s*(\()?\s*"""
)
_TABLE_FN_DECL_RE = re.compile(r"^function\s+([A-Za-z_][A-Za-z0-9_]*)[.:]([A-Za-z_][A-Za-z0-9_]*)\s*\(")
_TABLE_FIELD_FN_RE = re.compile(r"^([A-Za-z_][A-Za-z0-9_]*)\.([A-Za-z_][A-Za-z0-9_]*)\s*=\s*function\s*\(")
_TABLE_FIELD_IDENT_RE = re.compile(r"^([A-Za-z_][A-Za-z0-9_]*)\.([A-Za-z_][A-Za-z0-9_]*)\s*=\s*([A-Za-z_][A-Za-z0-9_]*)\s*$")
_RETURN_IDENT_RE = re.compile(r"^return\s+([A-Za-z_][A-Za-z0-9_]*)\s*$")
_RETURN_FN_RE = re.compile(r"^return\s+function\s*\(")
_MEMBER_CALL_RE = re.compile(r"^([A-Za-z_][A-Za-z0-9_]*)[.:]([A-Za-z_][A-Za-z0-9_]*)\s*\(")
_PCALL_ARG_RE = re.compile(r"^(?:pcall|xpcall)\s*\(\s*([A-Za-z_][A-Za-z0-9_.]*)(?:\s*,|\s*\))")
_ALIAS_FIELD_RE = re.compile(r"^([A-Za-z_][A-Za-z0-9_]*)\s*=\s*([A-Za-z_][A-Za-z0-9_]*)\.([A-Za-z_][A-Za-z0-9_]*)$")


def _call_callee(call_text: str) -> str:
    head = call_text.lstrip()
    if head.startswith("("):
        depth = 0
        for idx, ch in enumerate(head):
            if ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
                if depth == 0:
                    return _unwrap_parens(head[: idx + 1])
    match = _CALLEE_PREFIX_RE.match(head)
    if not match:
        return ""
    return re.sub(r"\s+", "", match.group(1))


def _yielding_api_name(callee: str) -> str | None:
    if callee in _BUILTIN_APPLY_YIELDING_CALLS:
        return callee
    if callee.endswith(":await"):
        return ":await()"
    return None


def _containing_fn(
    span: tuple[int, int],
    all_fns: list[tuple[int, int]],
) -> tuple[int, int] | None:
    """Return the innermost function span strictly containing `span`, or None if top-level."""
    s_start, s_end = span
    enclosing = [fn for fn in all_fns if fn != span and fn[0] <= s_start and s_end <= fn[1]]
    if not enclosing:
        return None
    return min(enclosing, key=lambda fn: fn[1] - fn[0])


def _extract_mod_name(m: re.Match[str], start_group: int = 2) -> str:
    for idx in range(start_group, start_group + 5):
        if idx <= (m.re.groups) and m.group(idx):
            val = m.group(idx)
            if val not in ('"', "'"):
                return val
    return ""


def _discover_plugin_submodules(files: list[Path], root: Path) -> tuple[list[Path], dict[tuple[str, str], str]]:
    """Map (owner_plugin_rel, lua_module_name) -> submodule rel path for intra-plugin files."""
    resolved_root = root.resolve()
    all_files: list[Path] = list(files)
    seen = {p.resolve() for p in all_files}
    submods: dict[tuple[str, str], str] = {}
    for entry in files:
        entry_abs = entry.resolve() if entry.is_absolute() else (resolved_root / entry).resolve()
        plugin_name = entry_abs.stem
        lua_dir = entry_abs.parent / "lua"
        entry_rel = entry_abs.relative_to(resolved_root).as_posix()
        candidates: list[tuple[str, Path]] = []
        single = lua_dir / f"{plugin_name}.lua"
        if single.is_file():
            candidates.append((plugin_name, single))
        sub_dir = lua_dir / plugin_name
        if sub_dir.is_dir():
            for path in sorted(sub_dir.rglob("*.lua")):
                rel_parts = path.relative_to(sub_dir).with_suffix("").parts
                if rel_parts and rel_parts[-1] == "init":
                    rel_parts = rel_parts[:-1]
                mod_name = ".".join((plugin_name, *rel_parts)) if rel_parts else plugin_name
                candidates.append((mod_name, path))
        for mod_name, path in candidates:
            sub_abs = path.resolve()
            sub_rel = sub_abs.relative_to(resolved_root).as_posix()
            submods[(entry_rel, mod_name)] = sub_rel
            if sub_abs not in seen:
                seen.add(sub_abs)
                all_files.append(sub_abs)
    return all_files, submods


def builtin_apply_no_yield_violations(
    files: list[Path],
    root: Path = ROOT,
    exceptions: dict[tuple[str, str], int] | None = None,
) -> list[str]:
    """Forbid yielding calls (direct, via intra-file helpers, or via intra-plugin apply submodules)."""
    if not files:
        return []

    active_exceptions = _BUILTIN_APPLY_YIELD_EXCEPTIONS if exceptions is None else exceptions
    scan_files, plugin_submods = _discover_plugin_submodules(files, root)
    submod_to_owners: dict[str, set[str]] = {}
    for (owner_rel, _mod), sub_rel in plugin_submods.items():
        submod_to_owners.setdefault(sub_rel, set()).add(owner_rel)

    def run_pattern(pattern: str, selector: str | None = None, target_files: list[Path] | None = None) -> list[dict]:
        command = ["ast-grep", "run", "--lang", "lua", "--pattern", pattern, "--json=compact"]
        if selector:
            command += ["--selector", selector]
        result = subprocess.run(
            [*command, *map(str, target_files or scan_files)],
            cwd=root,
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        return ast_grep_matches(result.returncode, result.stdout, result.stderr, "builtin apply yield scanner")

    def scan_inline(rules_yaml: str, target_files: list[Path] | None = None) -> list[dict]:
        result = subprocess.run(
            ["ast-grep", "scan", "--inline-rules", rules_yaml, "--json=compact", *map(str, target_files or scan_files)],
            cwd=root,
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )
        return ast_grep_matches(result.returncode, result.stdout, result.stderr, "builtin apply AST scanner")

    def rel_key(raw_file: str) -> str:
        path = Path(raw_file)
        path = path if path.is_absolute() else root / path
        return path.relative_to(root).as_posix()

    entry_rels = [rel_key(str(path)) for path in files]
    scanned_rels = set(entry_rels)
    submod_rels = {sub_rel for sub_rel in plugin_submods.values()}
    errors: list[tuple[tuple[str, int, int], str]] = []
    seen_pos: set[tuple[str, int, int]] = set()
    exception_counts: Counter[tuple[str, str]] = Counter()

    # 1. `apply = cordis.async(...)` (or `cordis.future.AsyncFunction.spawn(...)`) is forbidden.
    for pattern in (
        "return { apply = cordis.async($$$ARGS) }",
        "return { apply = cordis.future.AsyncFunction.spawn($$$ARGS) }",
    ):
        for match in run_pattern(pattern, "field", target_files=files):
            rel = rel_key(match["file"])
            start = match["range"]["start"]
            key = (rel, start["line"], start["column"])
            if key in seen_pos:
                continue
            seen_pos.add(key)
            errors.append(
                (
                    key,
                    (
                        f"{rel}:{start['line'] + 1}:{start['column'] + 1}: builtin-apply-no-yield: "
                        f"built-in plugin `apply` must be synchronous (do not wrap with async)"
                    ),
                )
            )

    # 2. Collect `apply = function(...) ... end` byte spans on entry files.
    apply_field_spans: dict[str, list[tuple[int, int]]] = {}
    for match in run_pattern("return { apply = function($$$ARGS) $$$BODY end }", "field", target_files=files):
        rel = rel_key(match["file"])
        offset = match["range"]["byteOffset"]
        apply_field_spans.setdefault(rel, []).append((offset["start"], offset["end"]))

    relevant_rels = set(apply_field_spans.keys()) | submod_rels
    if apply_field_spans:
        # 3. Collect all function spans, local functions, table methods, return forms, and require bindings.
        fn_spans: dict[str, list[tuple[int, int]]] = {}
        named_fn_decls: dict[str, list[tuple[str, tuple[int, int]]]] = {}
        table_fn_decls: dict[str, list[tuple[str, str, tuple[int, int]]]] = {}
        for match in scan_inline(
            "id: fn-def\nlanguage: lua\nrule:\n  any:\n    - kind: function_definition\n    - kind: function_declaration\n"
        ):
            rel = rel_key(match["file"])
            if rel not in relevant_rels:
                continue
            offset = match["range"]["byteOffset"]
            span = (offset["start"], offset["end"])
            fn_spans.setdefault(rel, []).append(span)
            text_head = match.get("text", "").lstrip()
            m_name = _LOCAL_FN_NAME_RE.match(text_head)
            if m_name:
                name = m_name.group(1) or m_name.group(2)
                named_fn_decls.setdefault(rel, []).append((name, span))
            else:
                m_tbl = _TABLE_FN_DECL_RE.match(text_head)
                if m_tbl:
                    table_fn_decls.setdefault(rel, []).append((m_tbl.group(1), m_tbl.group(2), span))

        for match in run_pattern("local $NAME = function($$$ARGS) $$$BODY end"):
            rel = rel_key(match["file"])
            if rel not in relevant_rels:
                continue
            m_name = _LOCAL_FN_NAME_RE.match(match.get("text", "").lstrip())
            if not m_name:
                continue
            name = m_name.group(1) or m_name.group(2)
            offset = match["range"]["byteOffset"]
            decl_start, decl_end = offset["start"], offset["end"]
            inner_fns = [span for span in fn_spans.get(rel, ()) if decl_start <= span[0] and span[1] <= decl_end]
            if inner_fns:
                outer_fn = max(inner_fns, key=lambda s: s[1] - s[0])
                named_fn_decls.setdefault(rel, []).append((name, outer_fn))

        for match in run_pattern("$OBJ.$FIELD = function($$$ARGS) $$$BODY end"):
            rel = rel_key(match["file"])
            if rel not in relevant_rels:
                continue
            m_tbl = _TABLE_FIELD_FN_RE.match(match.get("text", "").lstrip())
            if not m_tbl:
                continue
            offset = match["range"]["byteOffset"]
            decl_start, decl_end = offset["start"], offset["end"]
            inner_fns = [span for span in fn_spans.get(rel, ()) if decl_start <= span[0] and span[1] <= decl_end]
            if inner_fns:
                outer_fn = max(inner_fns, key=lambda s: s[1] - s[0])
                table_fn_decls.setdefault(rel, []).append((m_tbl.group(1), m_tbl.group(2), outer_fn))

        # Resolve each `apply` field to its own `function_definition` span.
        apply_fn_spans: dict[str, list[tuple[int, int]]] = {}
        for rel, field_spans in apply_field_spans.items():
            all_fns = fn_spans.get(rel, [])
            resolved: list[tuple[int, int]] = []
            for a_start, a_end in field_spans:
                own = [span for span in all_fns if a_start <= span[0] and span[1] <= a_end]
                if own:
                    resolved.append(max(own, key=lambda s: s[1] - s[0]))
            if resolved:
                apply_fn_spans[rel] = resolved

        # Index local helpers, table fields (`obj.field`), and module return factories/exports.
        helpers_by_scope: dict[tuple[str, tuple[int, int] | None, str], tuple[int, int]] = {}
        table_methods_by_scope: dict[tuple[str, tuple[int, int] | None, str, str], tuple[int, int]] = {}
        all_nodes: set[tuple[str, tuple[int, int]]] = set()
        for rel, applies in apply_fn_spans.items():
            for a_span in applies:
                all_nodes.add((rel, a_span))
        for sub_rel in submod_rels:
            all_nodes.add((sub_rel, _TOP_LEVEL_SPAN))

        for rel, decls in named_fn_decls.items():
            all_fns = fn_spans.get(rel, [])
            for name, fn_span in decls:
                parent = _containing_fn(fn_span, all_fns)
                helpers_by_scope[(rel, parent, name)] = fn_span
                all_nodes.add((rel, fn_span))

        for rel, decls in table_fn_decls.items():
            all_fns = fn_spans.get(rel, [])
            for obj, field, fn_span in decls:
                parent = _containing_fn(fn_span, all_fns)
                table_methods_by_scope[(rel, parent, obj, field)] = fn_span
                all_nodes.add((rel, fn_span))

        for match in run_pattern("$OBJ.$FIELD = $RHS", "assignment_statement"):
            rel = rel_key(match["file"])
            if rel not in relevant_rels:
                continue
            m_id = _TABLE_FIELD_IDENT_RE.match(match.get("text", "").lstrip())
            if not m_id:
                continue
            obj, field, rhs = m_id.group(1), m_id.group(2), m_id.group(3)
            offset = match["range"]["byteOffset"]
            parent = _containing_fn((offset["start"], offset["end"]), fn_spans.get(rel, []))
            target = helpers_by_scope.get((rel, parent, rhs)) or helpers_by_scope.get((rel, None, rhs))
            if target is not None:
                table_methods_by_scope[(rel, parent, obj, field)] = target

        def resolve_in_lexical_chain(mapping, rel: str, scope: tuple[int, int] | None, *keys):
            all_fns = fn_spans.get(rel, [])
            cur = scope
            while True:
                hit = mapping.get((rel, cur, *keys))
                if hit is not None:
                    return hit
                if cur is None:
                    return None
                cur = _containing_fn(cur, all_fns)

        # Index `local D = { read_json = read_json }` and `local fn = D.read_json` aliases.
        shared_field_fns: dict[str, list[tuple[str, tuple[int, int]]]] = {}
        for match in run_pattern("local $TBL = { $$$FIELDS }"):
            rel = rel_key(match["file"])
            if rel not in relevant_rels:
                continue
            offset = match["range"]["byteOffset"]
            scope = _containing_fn((offset["start"], offset["end"]), fn_spans.get(rel, []))
            for m_kv in re.finditer(r"\b([A-Za-z_][A-Za-z0-9_]*)\s*=\s*([A-Za-z_][A-Za-z0-9_]*)\b", match.get("text", "")):
                field, ident = m_kv.group(1), m_kv.group(2)
                if ident in ("function", "true", "false", "nil"):
                    continue
                target = resolve_in_lexical_chain(helpers_by_scope, rel, scope, ident)
                if target is not None:
                    shared_field_fns.setdefault(field, []).append((rel, target))
        for (t_rel, _t_scope, _t_obj, t_field), fn_span in table_methods_by_scope.items():
            shared_field_fns.setdefault(t_field, []).append((t_rel, fn_span))

        local_field_aliases: dict[tuple[str, tuple[int, int] | None, str], list[tuple[str, tuple[int, int]]]] = {}
        for match in run_pattern("local $VARS = $EXPRS", "variable_declaration"):
            rel = rel_key(match["file"])
            if rel not in relevant_rels:
                continue
            offset = match["range"]["byteOffset"]
            scope = _containing_fn((offset["start"], offset["end"]), fn_spans.get(rel, []))
            txt = match.get("text", "").strip()
            if txt.startswith("local ") and "=" in txt:
                lhs_s, rhs_s = txt[6:].split("=", 1)
                lhs_parts = [p.strip() for p in lhs_s.split(",")]
                rhs_parts = [p.strip() for p in rhs_s.split(",")]
                for l_var, r_expr in zip(lhs_parts, rhs_parts):
                    m_mem = re.fullmatch(r"([A-Za-z_][A-Za-z0-9_]*)\.([A-Za-z_][A-Za-z0-9_]*)", r_expr)
                    if m_mem and l_var:
                        targets = shared_field_fns.get(m_mem.group(2))
                        if targets:
                            local_field_aliases[(rel, scope, l_var)] = targets

        # Submodule exports (`return function(...)`, `return helper`, `return M`, `return { a = ... }`).
        submod_factory: dict[str, tuple[int, int]] = {}
        submod_exports: dict[tuple[str, str], tuple[int, int]] = {}
        submod_paths = [p for p in scan_files if rel_key(str(p)) in submod_rels]
        if submod_paths:
            for match in scan_inline("id: ret-stmt\nlanguage: lua\nrule:\n  kind: return_statement\n", target_files=submod_paths):
                rel = rel_key(match["file"])
                offset = match["range"]["byteOffset"]
                r_span = (offset["start"], offset["end"])
                if _containing_fn(r_span, fn_spans.get(rel, [])) is not None:
                    continue
                txt = match.get("text", "").lstrip()
                if _RETURN_FN_RE.match(txt):
                    inner_fns = [s for s in fn_spans.get(rel, ()) if r_span[0] <= s[0] and s[1] <= r_span[1]]
                    if inner_fns:
                        submod_factory[rel] = max(inner_fns, key=lambda s: s[1] - s[0])
                else:
                    m_ret = _RETURN_IDENT_RE.match(txt)
                    if m_ret:
                        ret_name = m_ret.group(1)
                        fn_t = helpers_by_scope.get((rel, None, ret_name))
                        if fn_t is not None:
                            submod_factory[rel] = fn_t
                        for (t_rel, t_scope, t_obj, t_field), fn_span in table_methods_by_scope.items():
                            if t_rel == rel and t_scope is None and t_obj == ret_name:
                                submod_exports[(rel, t_field)] = fn_span
            for match in run_pattern("return { $$$FIELDS }", target_files=submod_paths):
                rel = rel_key(match["file"])
                offset = match["range"]["byteOffset"]
                r_span = (offset["start"], offset["end"])
                parent = _containing_fn(r_span, fn_spans.get(rel, []))
                # Capture both top-level module export tables and factory-returned service tables.
                is_factory_ret = parent is not None and submod_factory.get(rel) == parent
                if parent is not None and not is_factory_ret:
                    continue
                # Extract `key = ident` or inline `key = function(...) ... end` inside return table.
                for m_kv in re.finditer(r"\b([A-Za-z_][A-Za-z0-9_]*)\s*=\s*([A-Za-z_][A-Za-z0-9_]*)\b", match.get("text", "")):
                    k, v = m_kv.group(1), m_kv.group(2)
                    if v == "function":
                        continue
                    target = helpers_by_scope.get((rel, parent, v)) or helpers_by_scope.get((rel, None, v))
                    if target is not None:
                        submod_exports[(rel, k)] = target
            # Factory-assigned methods (`return function(...) ... function S.foo() end; return S end`).
            for (t_rel, t_scope, _t_obj, t_field), fn_span in table_methods_by_scope.items():
                if submod_factory.get(t_rel) == t_scope:
                    submod_exports.setdefault((t_rel, t_field), fn_span)

        for s_rel, s_span in submod_factory.items():
            all_nodes.add((s_rel, s_span))
        for (s_rel, _), s_span in submod_exports.items():
            all_nodes.add((s_rel, s_span))

        # Collect local `require(...)` variable bindings inside each node.
        req_var_bindings: dict[tuple[str, tuple[int, int] | None, str], str] = {}
        for match in run_pattern("local $VAR = $RHS"):
            rel = rel_key(match["file"])
            if rel not in relevant_rels:
                continue
            m_req = _LOCAL_REQUIRE_BIND_RE.match(match.get("text", ""))
            if not m_req:
                continue
            var_name = m_req.group(1)
            mod_name = _extract_mod_name(m_req, 3)
            if not mod_name:
                continue
            offset = match["range"]["byteOffset"]
            scope = _containing_fn((offset["start"], offset["end"]), fn_spans.get(rel, []))
            req_var_bindings[(rel, scope, var_name)] = mod_name

        # 4. Collect all direct calls inside every tracked scope + submodule top-level.
        direct_calls: dict[tuple[str, tuple[int, int]], list[dict]] = {}
        for match in scan_inline("id: fn-call\nlanguage: lua\nrule:\n  kind: function_call\n"):
            rel = rel_key(match["file"])
            if rel not in relevant_rels:
                continue
            offset = match["range"]["byteOffset"]
            c_span = (offset["start"], offset["end"])
            owner_fn = _containing_fn(c_span, fn_spans.get(rel, []))
            if owner_fn is None:
                if rel in submod_rels:
                    direct_calls.setdefault((rel, _TOP_LEVEL_SPAN), []).append(match)
                continue
            if (rel, owner_fn) in all_nodes:
                direct_calls.setdefault((rel, owner_fn), []).append(match)

        def owners_for_file(rel: str) -> list[str]:
            if rel in apply_fn_spans:
                return [rel]
            return sorted(submod_to_owners.get(rel, ()))

        def resolve_callee_edges(node_key: tuple[str, tuple[int, int]], call_text: str) -> list[tuple[tuple[str, tuple[int, int]], str | None]]:
            rel, fn_span = node_key
            scope = None if fn_span == _TOP_LEVEL_SPAN else fn_span
            callee = _call_callee(call_text)
            edges: list[tuple[tuple[str, tuple[int, int]], str | None]] = []

            def add_submod_call(mod_name: str, kind: str, meth: str | None = None) -> None:
                for owner_rel in owners_for_file(rel):
                    sub_rel = plugin_submods.get((owner_rel, mod_name))
                    if not sub_rel:
                        continue
                    edges.append(((sub_rel, _TOP_LEVEL_SPAN), mod_name))
                    if kind == "factory" and sub_rel in submod_factory:
                        edges.append(((sub_rel, submod_factory[sub_rel]), mod_name))
                    elif kind == "method" and meth and (sub_rel, meth) in submod_exports:
                        edges.append(((sub_rel, submod_exports[(sub_rel, meth)]), f"{mod_name}.{meth}"))

            m_pcall = _PCALL_ARG_RE.match(call_text.lstrip())
            if m_pcall:
                p_arg = m_pcall.group(1)
                if _SIMPLE_IDENT_RE.match(p_arg):
                    target = resolve_in_lexical_chain(helpers_by_scope, rel, scope, p_arg)
                    if target is not None and (rel, target) != node_key:
                        edges.append(((rel, target), None))
                    aliases = resolve_in_lexical_chain(local_field_aliases, rel, scope, p_arg)
                    for a_node in aliases or ():
                        if a_node != node_key:
                            edges.append((a_node, p_arg))
                elif "." in p_arg:
                    obj, meth = p_arg.split(".", 1)
                    t_fn = resolve_in_lexical_chain(table_methods_by_scope, rel, scope, obj, meth)
                    if t_fn is not None and (rel, t_fn) != node_key:
                        edges.append(((rel, t_fn), None))

            m_req_meth = _REQUIRE_METHOD_CALL_RE.match(call_text)
            if m_req_meth:
                mod = _extract_mod_name(m_req_meth, 2)
                meth = m_req_meth.group(7)
                add_submod_call(mod, "method", meth)
            else:
                m_req_immed = _REQUIRE_IMMED_CALL_RE.match(call_text)
                if m_req_immed:
                    add_submod_call(_extract_mod_name(m_req_immed, 2), "factory")
                else:
                    m_req = _REQUIRE_CALL_RE.match(call_text)
                    if m_req:
                        add_submod_call(_extract_mod_name(m_req, 2), "top")

            if _SIMPLE_IDENT_RE.match(callee):
                req_mod = resolve_in_lexical_chain(req_var_bindings, rel, scope, callee)
                if req_mod:
                    add_submod_call(req_mod, "factory")
                target = resolve_in_lexical_chain(helpers_by_scope, rel, scope, callee)
                if target is not None and (rel, target) != node_key:
                    edges.append(((rel, target), None))
                aliases = resolve_in_lexical_chain(local_field_aliases, rel, scope, callee)
                for a_node in aliases or ():
                    if a_node != node_key:
                        edges.append((a_node, callee))
            else:
                m_mem = _MEMBER_CALL_RE.match(call_text.lstrip())
                if m_mem:
                    obj, meth = m_mem.group(1), m_mem.group(2)
                    req_mod = resolve_in_lexical_chain(req_var_bindings, rel, scope, obj)
                    if req_mod:
                        add_submod_call(req_mod, "method", meth)
                    t_fn = resolve_in_lexical_chain(table_methods_by_scope, rel, scope, obj, meth)
                    if t_fn is not None and (rel, t_fn) != node_key:
                        edges.append(((rel, t_fn), None))
                    elif (rel, scope) != node_key and (meth in shared_field_fns):
                        for f_node in shared_field_fns[meth]:
                            if owners_for_file(f_node[0]) == owners_for_file(rel) and f_node != node_key:
                                edges.append((f_node, f"{obj}.{meth}"))
            return edges

        # 5. Propagate yielding reachability across intra-file helpers & intra-plugin submodules.
        node_yields: dict[tuple[str, tuple[int, int]], tuple[str, str | None]] = {}
        node_edges: dict[tuple[str, tuple[int, int]], list[tuple[tuple[str, tuple[int, int]], str | None]]] = {}
        apply_key_set = {(rel, a_span) for rel, applies in apply_fn_spans.items() for a_span in applies}
        for key in all_nodes:
            if key in apply_key_set:
                continue
            for call in direct_calls.get(key, ()):
                c_text = call.get("text", "")
                callee = _call_callee(c_text)
                api = _yielding_api_name(callee)
                if api is None:
                    m_pc = _PCALL_ARG_RE.match(c_text.lstrip())
                    if m_pc:
                        api = _yielding_api_name(m_pc.group(1))
                if api is not None:
                    node_yields.setdefault(key, (api, None))
                else:
                    for t_key, mod_label in resolve_callee_edges(key, c_text):
                        node_edges.setdefault(key, []).append((t_key, mod_label))

        changed = True
        while changed:
            changed = False
            for n_key, targets in node_edges.items():
                if n_key in node_yields:
                    continue
                for t_key, mod_label in targets:
                    if t_key in node_yields:
                        leaf_api, sub_detail = node_yields[t_key]
                        via = sub_detail or mod_label
                        if via is None and t_key[0] != n_key[0]:
                            via = t_key[0]
                        node_yields[n_key] = (leaf_api, via)
                        changed = True
                        break

        # 6. Flag yielding calls (direct, via helper, or via intra-plugin submodule) in each `apply`.
        for rel, applies in apply_fn_spans.items():
            for a_span in applies:
                a_key = (rel, a_span)
                for call in direct_calls.get(a_key, ()):
                    call_text = call.get("text", "")
                    callee = _call_callee(call_text)
                    matched_api = _yielding_api_name(callee)
                    via_label: str | None = None
                    if matched_api is None:
                        for t_key, mod_label in resolve_callee_edges(a_key, call_text):
                            if t_key in node_yields:
                                matched_api, sub_via = node_yields[t_key]
                                via_label = sub_via or mod_label or callee
                                break
                    if matched_api is None:
                        continue

                    exc_key = (rel, matched_api)
                    allowed = active_exceptions.get(exc_key, 0)
                    if allowed > 0:
                        exception_counts[exc_key] += 1
                        if exception_counts[exc_key] <= allowed:
                            continue

                    start = call["range"]["start"]
                    pos = (rel, start["line"], start["column"])
                    if pos in seen_pos:
                        continue
                    seen_pos.add(pos)
                    if via_label is not None:
                        reason = (
                            f"built-in plugin `apply` must not call yielding helper `{via_label}` "
                            f"(reaches `{matched_api}`); defer async work to `ctx:spawn` or an event handler"
                        )
                    else:
                        reason = (
                            f"built-in plugin `apply` must not call yielding API `{matched_api}` directly; "
                            f"defer async work to `ctx:spawn` or an event handler"
                        )
                    errors.append((pos, f"{rel}:{start['line'] + 1}:{start['column'] + 1}: builtin-apply-no-yield: {reason}"))

    # 7. Fail when any exception for a scanned file is stale (observed fewer times than allowed).
    for (exc_file, exc_api), allowed in sorted(active_exceptions.items()):
        if exc_file not in scanned_rels:
            continue
        observed = exception_counts.get((exc_file, exc_api), 0)
        if observed < allowed:
            errors.append(
                (
                    (exc_file, 0, 0),
                    (
                        f"{exc_file}:1:1: builtin-apply-no-yield: stale exception for `{exc_api}` "
                        f"(allowed {allowed}, observed {observed}); tighten or remove it from "
                        f"_BUILTIN_APPLY_YIELD_EXCEPTIONS"
                    ),
                )
            )

    return [message for _, message in sorted(errors)]


def self_test_builtin_apply_no_yield(base_dir: Path | None = None) -> None:
    """Built-in plugin apply functions must not call yielding APIs (directly or via helpers)."""
    with isolated_temp_dir("mare-builtin-apply-no-yield-test-", base_dir=base_dir) as directory:
        root = Path(directory)
        probe = root / "crates/mare-plugin/preset/plugins/probe.lua"
        async_probe = root / "crates/mare-plugin/preset/plugins/async_probe.lua"
        helper_probe = root / "crates/mare-plugin/preset/plugins/helper_probe.lua"
        clean_probe = root / "crates/mare-plugin/preset/plugins/clean_probe.lua"
        probe.parent.mkdir(parents=True, exist_ok=True)
        probe.write_text(
            "local function top_level_ok()\n"
            "  mare.task.sleep(1)\n"
            "end\n"
            "return {\n"
            '  name = "probe",\n'
            "  apply = function(ctx)\n"
            "    coroutine.yield()\n"  # 7: violation
            "    cordis.await(fut)\n"  # 8: violation
            "    cordis.tick(host)\n"  # 9: violation
            "    fut:await()\n"  # 10: violation
            "    mare.task.sleep(1)\n"  # 11: violation
            "    mare.task.yield()\n"  # 12: violation
            '    mare.fs.read("a.txt")\n'  # 13: violation
            '    mare.proc.run({ "echo" })\n'  # 14: violation
            "    mare.http.request({})\n"  # 15: violation
            "    ui.select({})\n"  # 16: violation
            "    mare.ui.confirm({})\n"  # 17: violation
            "    -- mare.task.sleep(1)\n"  # 18: comment ok
            '    local s = "mare.fs.read(x)"\n'  # 19: string ok
            '    ctx:on("ev", function()\n'
            '      mare.fs.read("inside-handler.txt")\n'  # 21: nested closure ok
            "      mare.task.sleep(1)\n"  # 22: nested closure ok
            "    end)\n"
            "    ctx:spawn(function()\n"
            '      mare.proc.run({ "git" })\n'  # 25: nested closure ok
            "      fut:await()\n"  # 26: nested closure ok
            "    end)\n"
            "    local function helper()\n"
            "      coroutine.yield()\n"  # 29: nested function ok when not called synchronously
            "    end\n"
            "    return helper, s, top_level_ok\n"
            "  end,\n"
            "}\n"
        )
        async_probe.write_text(
            "return {\n"
            '  name = "async-probe",\n'
            "  apply = cordis.async(function(ctx)\n"  # 3: violation
            "    return ctx\n"
            "  end),\n"
            "}\n"
        )
        helper_probe.write_text(
            "local function leaf_io()\n"
            '  return mare.fs.read("x")\n'
            "end\n"
            "local wrap_io = function()\n"
            "  return leaf_io()\n"
            "end\n"
            "return {\n"
            '  name = "helper-probe",\n'
            "  apply = function(ctx)\n"
            "    local function inner_wait()\n"
            "      mare.task.sleep(1)\n"
            "    end\n"
            "    wrap_io()\n"  # 13: violation via transitive top-level helper
            "    inner_wait()\n"  # 14: violation via local helper inside apply
            "    ctx:spawn(function()\n"
            "      wrap_io()\n"  # 16: ok inside spawned closure
            "      inner_wait()\n"  # 17: ok inside spawned closure
            "    end)\n"
            "  end,\n"
            "}\n"
        )
        clean_probe.write_text(
            "return {\n"
            '  name = "clean-probe",\n'
            "  apply = function() end,\n"
            "}\n"
        )
        violations = builtin_apply_no_yield_violations(
            [probe, async_probe, helper_probe, clean_probe], root=root, exceptions={}
        )
        actual = [f"{Path(err.split(':')[0]).name}:{err.split(':')[1]}" for err in violations]
        expected = [
            "async_probe.lua:3",
            "helper_probe.lua:13",
            "helper_probe.lua:14",
            *(f"probe.lua:{line}" for line in (7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17)),
        ]
        assert actual == expected, f"expected {expected}, got {actual} ({violations})"

        # Stale exception on a scanned file must fail so exceptions ratchet strictly downward.
        stale_violations = builtin_apply_no_yield_violations(
            [clean_probe],
            root=root,
            exceptions={("crates/mare-plugin/preset/plugins/clean_probe.lua", "mare.fs.read"): 1},
        )
        assert len(stale_violations) == 1 and "stale exception" in stale_violations[0], stale_violations

        # Intra-plugin submodules reachable synchronously from `apply` (top-level or factory/export) must fail,
        # while submodules only required inside `ctx:on` / `ctx:spawn` stay allowed.
        sub_probe = root / "crates/mare-plugin/preset/plugins/sub_probe.lua"
        sub_dir = root / "crates/mare-plugin/preset/plugins/lua/sub_probe"
        sub_dir.mkdir(parents=True, exist_ok=True)
        (sub_dir / "sync_factory.lua").write_text(
            "return function()\n"
            '  return mare.fs.read("sync.json")\n'
            "end\n"
        )
        (sub_dir / "top_io.lua").write_text(
            'local _ = mare.fs.list(".")\n'
            "return {}\n"
        )
        (sub_dir / "lazy_io.lua").write_text(
            "return function()\n"
            '  return mare.fs.read("lazy.json")\n'
            "end\n"
        )
        sub_probe.write_text(
            "return {\n"
            '  name = "sub-probe",\n'
            "  apply = function(ctx)\n"
            '    require("sub_probe.sync_factory")()\n'  # 4: violation via submodule factory
            '    require("sub_probe.top_io")\n'  # 5: violation via submodule top-level
            '    ctx:on("app/ready", function()\n'
            '      require("sub_probe.lazy_io")()\n'  # 7: allowed inside event handler
            "    end)\n"
            "  end,\n"
            "}\n"
        )
        sub_violations = builtin_apply_no_yield_violations([sub_probe], root=root, exceptions={})
        sub_actual = [f"{Path(err.split(':')[0]).name}:{err.split(':')[1]}" for err in sub_violations]
        assert sub_actual == ["sub_probe.lua:4", "sub_probe.lua:5"], f"got {sub_actual} ({sub_violations})"
