"""Closed-boundary excess-key literal and provable-type checker for public Lua APIs."""

from __future__ import annotations

import json
import re
import subprocess
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

_IDENT_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
_DOTTED_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_.]*$")
_INT_LITERAL_RE = re.compile(r"^-?\d+$")
_NUM_LITERAL_RE = re.compile(r"^-?(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?$")
_STRING_KEY_RE = re.compile(r'^\[(["\'])([A-Za-z_0-9.-]+)\1\]$')
_INT_KEY_RE = re.compile(r"^\[(?:\d+|integer|number)\]$")
_CLASS_LINE_RE = re.compile(
    r"^---@class\s+(?:(\(exact\))\s+)?([A-Za-z_][A-Za-z0-9_.]*)"
    r"(?:\s*:\s*([A-Za-z_][A-Za-z0-9_.,\s]*))?(?:\s+.*)?$"
)
_FIELD_LINE_RE = re.compile(r"^---@field\s+(?:public\s+|protected\s+|private\s+)?(\[[^\]]+\]|[A-Za-z_][A-Za-z0-9_]*)\??\s+(.+)$")
_ALIAS_LINE_RE = re.compile(r"^---@alias\s+([A-Za-z_][A-Za-z0-9_.]*)(?:\s+(.+))?$")
_PARAM_LINE_RE = re.compile(r"^---@param\s+(\.\.\.|[A-Za-z_][A-Za-z0-9_]*)\??\s+(.+)$")
_RETURN_LINE_RE = re.compile(r"^---@return\s+(.+)$")
_TYPE_LINE_RE = re.compile(r"^---@type\s+(.+)$")
_CAST_LINE_RE = re.compile(r"^---@cast\s+([A-Za-z_][A-Za-z0-9_.]*)\s+(.+)$")
_FUNC_DECL_RE = re.compile(r"^(?:local\s+)?function\s+([A-Za-z_][A-Za-z0-9_.]*(?::[A-Za-z_][A-Za-z0-9_]*)?)\s*\(")
_VAR_INIT_RE = re.compile(r"^(?:local\s+)?([A-Za-z_][A-Za-z0-9_.]*)\s*=\s*(.+)$")

_AST_KINDS = (
    "function_call",
    "arguments",
    "method_index_expression",
    "dot_index_expression",
    "table_constructor",
    "field",
    "variable_declaration",
    "assignment_statement",
    "function_declaration",
    "function_definition",
    "return_statement",
    "comment",
    "string",
    "parenthesized_expression",
    "bracket_index_expression",
    "binary_expression",
)

_SCAN_RULES = "\n---\n".join(f"id: {kind}\nlanguage: lua\nrule:\n  kind: {kind}" for kind in _AST_KINDS)


@dataclass
class ParamSpec:
    name: str
    type_expr: str
    optional: bool = False


@dataclass
class CallableSpec:
    params: list[ParamSpec] = field(default_factory=list)
    returns: list[str] = field(default_factory=list)
    is_method: bool = False


@dataclass
class ClassSpec:
    name: str
    exact: bool = False
    parents: list[str] = field(default_factory=list)
    fields: dict[str, str] = field(default_factory=dict)
    has_string_index: bool = False
    has_int_index: bool = False
    methods: dict[str, CallableSpec] = field(default_factory=dict)


@dataclass
class TypeModel:
    classes: dict[str, ClassSpec] = field(default_factory=dict)
    aliases: dict[str, str] = field(default_factory=dict)
    globals: dict[str, str] = field(default_factory=dict)
    functions: dict[str, CallableSpec] = field(default_factory=dict)
    service_types: dict[str, str] = field(default_factory=dict)


@dataclass
class RecordShape:
    fields: dict[str, str]
    allow_int_index: bool = False
    name: str = ""


@dataclass
class ClosedResolution:
    closed_records: list[RecordShape]
    opaque_handles: set[str] = field(default_factory=set)
    allows_nil: bool = False
    allowed_string_literals: set[str] = field(default_factory=set)
    allows_any_string: bool = False
    allows_number: bool = False
    allows_boolean: bool = False
    allows_function: bool = False
    is_closed: bool = False


def _scan_balanced_type(raw: str) -> tuple[str, int]:
    """Extract the leading LuaLS type expression from `raw`, stopping before trailing prose."""
    raw = raw.strip()
    if not raw:
        return "", 0
    depth_brace = 0
    depth_paren = 0
    depth_angle = 0
    in_quote: str | None = None
    i = 0
    n = len(raw)
    last_token_end = 0
    expect_continuation = False
    while i < n:
        ch = raw[i]
        if in_quote is not None:
            if ch == "\\" and i + 1 < n:
                i += 2
                continue
            if ch == in_quote:
                in_quote = None
            i += 1
            last_token_end = i
            expect_continuation = False
            continue
        if ch in ('"', "'"):
            in_quote = ch
            i += 1
            expect_continuation = False
            continue
        if ch == "{":
            depth_brace += 1
            i += 1
            expect_continuation = False
            continue
        if ch == "}":
            depth_brace = max(0, depth_brace - 1)
            i += 1
            last_token_end = i
            expect_continuation = False
            continue
        if ch == "(":
            depth_paren += 1
            i += 1
            expect_continuation = False
            continue
        if ch == ")":
            depth_paren = max(0, depth_paren - 1)
            i += 1
            last_token_end = i
            expect_continuation = False
            continue
        if ch == "<":
            depth_angle += 1
            i += 1
            expect_continuation = False
            continue
        if ch == ">":
            depth_angle = max(0, depth_angle - 1)
            i += 1
            last_token_end = i
            expect_continuation = False
            continue
        if depth_brace == 0 and depth_paren == 0 and depth_angle == 0:
            if ch in ("|", ",", ":"):
                i += 1
                last_token_end = i
                expect_continuation = True
                continue
            if ch in (" ", "\t"):
                j = i
                while j < n and raw[j] in (" ", "\t"):
                    j += 1
                if j >= n:
                    break
                nxt = raw[j]
                if expect_continuation or nxt in ("|", ":", "[", "{", "("):
                    i = j
                    continue
                if raw[j:].startswith("fun(") or raw[j:].startswith("async "):
                    i = j
                    continue
                break
        i += 1
        last_token_end = i
        expect_continuation = False
    expr = raw[:last_token_end].strip()
    return expr, last_token_end


def _split_top_level(expr: str, sep: str) -> list[str]:
    parts: list[str] = []
    depth_brace = 0
    depth_paren = 0
    depth_bracket = 0
    depth_angle = 0
    in_quote: str | None = None
    start = 0
    for i, ch in enumerate(expr):
        if in_quote is not None:
            if ch == "\\" and i > 0:
                continue
            if ch == in_quote and (i == 0 or expr[i - 1] != "\\"):
                in_quote = None
            continue
        if ch in ('"', "'"):
            in_quote = ch
        elif ch == "{":
            depth_brace += 1
        elif ch == "}":
            depth_brace = max(0, depth_brace - 1)
        elif ch == "(":
            depth_paren += 1
        elif ch == ")":
            depth_paren = max(0, depth_paren - 1)
        elif ch == "[":
            depth_bracket += 1
        elif ch == "]":
            depth_bracket = max(0, depth_bracket - 1)
        elif ch == "<":
            depth_angle += 1
        elif ch == ">":
            depth_angle = max(0, depth_angle - 1)
        elif ch == sep and depth_brace == 0 and depth_paren == 0 and depth_bracket == 0 and depth_angle == 0:
            part = expr[start:i].strip()
            if part:
                parts.append(part)
            start = i + 1
    tail = expr[start:].strip()
    if tail:
        parts.append(tail)
    return parts


def _parse_fun_signature(type_expr: str) -> CallableSpec | None:
    s = type_expr.strip()
    if s.startswith("async "):
        s = s[6:].strip()
    if not s.startswith("fun("):
        return None
    depth = 0
    in_quote: str | None = None
    close_idx = -1
    for i, ch in enumerate(s[3:], start=3):
        if in_quote is not None:
            if ch == in_quote and s[i - 1] != "\\":
                in_quote = None
            continue
        if ch in ('"', "'"):
            in_quote = ch
        elif ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
            if depth == 0:
                close_idx = i
                break
    if close_idx < 0:
        return None
    raw_params = s[4:close_idx].strip()
    params: list[ParamSpec] = []
    if raw_params:
        for item in _split_top_level(raw_params, ","):
            if item.strip() == "...":
                continue
            colon_parts = _split_top_level(item, ":")
            if len(colon_parts) >= 2:
                pname = colon_parts[0].strip()
                opt = pname.endswith("?")
                pname = pname.rstrip("?").strip()
                ptype = ":".join(colon_parts[1:]).strip()
                params.append(ParamSpec(name=pname, type_expr=ptype, optional=opt or ptype.endswith("?")))
    returns: list[str] = []
    rest = s[close_idx + 1 :].strip()
    if rest.startswith(":"):
        ret_str, _ = _scan_balanced_type(rest[1:].strip())
        returns = _split_top_level(ret_str, ",")
    is_method = bool(params and params[0].name == "self")
    if is_method:
        params = params[1:]
    return CallableSpec(params=params, returns=returns, is_method=is_method)


def _strip_outer_parens(expr: str) -> str:
    s = expr.strip()
    while len(s) >= 2 and s[0] == "(" and s[-1] == ")":
        depth = 0
        in_quote: str | None = None
        balanced = True
        for i, ch in enumerate(s):
            if in_quote is not None:
                if ch == in_quote and s[i - 1] != "\\":
                    in_quote = None
                continue
            if ch in ('"', "'"):
                in_quote = ch
            elif ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
                if depth == 0 and i < len(s) - 1:
                    balanced = False
                    break
        if not balanced:
            break
        s = s[1:-1].strip()
    return s


def _parse_inline_record(type_expr: str) -> RecordShape | None:
    s = _strip_outer_parens(type_expr)
    if not (s.startswith("{") and s.endswith("}")):
        return None
    inner = s[1:-1].strip()
    if not inner:
        return None
    fields: dict[str, str] = {}
    allow_int_index = False
    for entry in _split_top_level(inner, ","):
        colon_idx = -1
        depth_b = depth_p = depth_k = depth_a = 0
        in_q: str | None = None
        for i, ch in enumerate(entry):
            if in_q is not None:
                if ch == in_q and entry[i - 1] != "\\":
                    in_q = None
                continue
            if ch in ('"', "'"):
                in_q = ch
            elif ch == "{":
                depth_b += 1
            elif ch == "}":
                depth_b = max(0, depth_b - 1)
            elif ch == "(":
                depth_p += 1
            elif ch == ")":
                depth_p = max(0, depth_p - 1)
            elif ch == "[":
                depth_k += 1
            elif ch == "]":
                depth_k = max(0, depth_k - 1)
            elif ch == "<":
                depth_a += 1
            elif ch == ">":
                depth_a = max(0, depth_a - 1)
            elif ch == ":" and depth_b == 0 and depth_p == 0 and depth_k == 0 and depth_a == 0:
                colon_idx = i
                break
        if colon_idx < 0:
            allow_int_index = True
            continue
        key = entry[:colon_idx].strip().rstrip("?").strip()
        val_type = entry[colon_idx + 1 :].strip()
        if key.startswith("[") and key.endswith("]"):
            inner_k = key[1:-1].strip()
            if inner_k in ("string", "any"):
                return None
            if inner_k in ("integer", "number") or _INT_LITERAL_RE.match(inner_k):
                allow_int_index = True
                continue
            m_str = re.match(r'^["\'](.+)["\']$', inner_k)
            if m_str:
                fields[m_str.group(1)] = val_type
                continue
            return None
        if _IDENT_RE.match(key):
            fields[key] = val_type
        else:
            return None
    if not fields and not allow_int_index:
        return None
    return RecordShape(fields=fields, allow_int_index=allow_int_index, name=s)


def parse_type_model(types_dir: Path) -> TypeModel:
    """Parse classes, fields, aliases, and boundary callable signatures from `types_dir`."""
    model = TypeModel()
    if not types_dir.is_dir():
        return model
    local_var_class: dict[Path, dict[str, str]] = {}

    for path in sorted(types_dir.rglob("*.lua")):
        lines = path.read_text().splitlines()
        local_classes: dict[str, str] = {}
        local_var_class[path] = local_classes
        current_class: ClassSpec | None = None
        pending_params: list[ParamSpec] = []
        pending_returns: list[str] = []
        pending_type: str | None = None
        pending_alias: str | None = None
        alias_variants: list[str] = []

        def flush_alias() -> None:
            nonlocal pending_alias, alias_variants
            if pending_alias and alias_variants:
                model.aliases[pending_alias] = " | ".join(alias_variants)
            pending_alias = None
            alias_variants = []

        for raw_line in lines:
            line = raw_line.strip()
            if not line:
                flush_alias()
                pending_params = []
                pending_returns = []
                pending_type = None
                continue

            if line.startswith("---|"):
                if pending_alias:
                    variant, _ = _scan_balanced_type(line[4:])
                    if variant:
                        alias_variants.append(variant)
                continue
            if pending_alias and not line.startswith("---"):
                flush_alias()

            m_class = _CLASS_LINE_RE.match(line)
            if m_class:
                flush_alias()
                exact = m_class.group(1) == "(exact)"
                cname = m_class.group(2)
                raw_parents = m_class.group(3) or ""
                parents = [p.strip() for p in raw_parents.split(",") if p.strip()]
                spec = model.classes.get(cname)
                if spec is None:
                    spec = ClassSpec(name=cname, exact=exact, parents=parents)
                    model.classes[cname] = spec
                else:
                    spec.exact = spec.exact or exact
                    for parent in parents:
                        if parent not in spec.parents:
                            spec.parents.append(parent)
                current_class = spec
                pending_params = []
                pending_returns = []
                pending_type = None
                continue

            m_alias = _ALIAS_LINE_RE.match(line)
            if m_alias:
                flush_alias()
                current_class = None
                aname = m_alias.group(1)
                rhs = (m_alias.group(2) or "").strip()
                if rhs:
                    rhs_expr, _ = _scan_balanced_type(rhs)
                    model.aliases[aname] = rhs_expr
                else:
                    pending_alias = aname
                    alias_variants = []
                continue

            m_field = _FIELD_LINE_RE.match(line)
            if m_field and current_class is not None:
                fkey = m_field.group(1)
                ftype, _ = _scan_balanced_type(m_field.group(2))
                if fkey == "[string]":
                    current_class.has_string_index = True
                elif _INT_KEY_RE.match(fkey):
                    current_class.has_int_index = True
                else:
                    m_sk = _STRING_KEY_RE.match(fkey)
                    key_name = m_sk.group(2) if m_sk else fkey
                    current_class.fields[key_name] = ftype
                    fun_spec = _parse_fun_signature(ftype)
                    if fun_spec is not None:
                        current_class.methods[key_name] = fun_spec
                continue

            m_param = _PARAM_LINE_RE.match(line)
            if m_param:
                current_class = None
                pname_raw = m_param.group(1)
                opt = line[len("---@param ") :].lstrip().startswith(f"{pname_raw}?")
                ptype, _ = _scan_balanced_type(m_param.group(2))
                if pname_raw != "...":
                    pending_params.append(ParamSpec(name=pname_raw, type_expr=ptype, optional=opt or ptype.endswith("?")))
                continue

            m_ret = _RETURN_LINE_RE.match(line)
            if m_ret:
                current_class = None
                ret_expr, _ = _scan_balanced_type(m_ret.group(1))
                for part in _split_top_level(ret_expr, ","):
                    part_t, _ = _scan_balanced_type(part)
                    if part_t:
                        pending_returns.append(part_t)
                continue

            m_type = _TYPE_LINE_RE.match(line)
            if m_type:
                current_class = None
                pending_type, _ = _scan_balanced_type(m_type.group(1))
                continue

            if line.startswith("---"):
                continue

            m_func = _FUNC_DECL_RE.match(line)
            if m_func:
                full = m_func.group(1)
                sep = ":" if ":" in full else "."
                if sep in full:
                    base, meth = full.rsplit(sep, 1)
                else:
                    base, meth = "", full
                cspec = CallableSpec(params=pending_params, returns=pending_returns, is_method=(sep == ":"))
                if base in local_classes:
                    cls = model.classes.get(local_classes[base])
                    if cls is not None:
                        cls.methods[meth] = cspec
                elif base and base in model.classes:
                    model.classes[base].methods[meth] = cspec
                elif base and base in model.globals:
                    gcls = model.globals[base]
                    if gcls in model.classes:
                        model.classes[gcls].methods[meth] = cspec
                    model.functions[f"{gcls}.{meth}"] = cspec
                    model.functions[f"{base}.{meth}"] = cspec
                else:
                    model.functions[f"{base}.{meth}" if base else meth] = cspec
                if base == "ui":
                    model.functions[f"mare.ui.{meth}"] = cspec
                current_class = None
                pending_params = []
                pending_returns = []
                pending_type = None
                continue

            m_assign = _VAR_INIT_RE.match(line)
            if m_assign:
                lhs = m_assign.group(1)
                rhs = m_assign.group(2).strip()
                is_local = line.startswith("local ")
                if is_local and current_class is not None:
                    local_classes[lhs] = current_class.name
                elif is_local and rhs in model.globals:
                    local_classes[lhs] = model.globals[rhs]
                elif not is_local:
                    if current_class is not None:
                        model.globals[lhs] = current_class.name
                    elif pending_type is not None:
                        model.globals[lhs] = pending_type
                    elif rhs in local_classes:
                        model.globals[lhs] = local_classes[rhs]
                current_class = None
                pending_params = []
                pending_returns = []
                pending_type = None
                continue

            current_class = None
            pending_params = []
            pending_returns = []
            pending_type = None

    # Populate `ctx.<service>` and `ctx:get("<service>")` mappings from `mare.Ctx`.
    ctx_cls = model.classes.get("mare.Ctx")
    if ctx_cls is not None:
        for fname, ftype in ctx_cls.fields.items():
            if ftype in model.classes:
                model.service_types[fname] = ftype
    return model


def _class_effective_fields(model: TypeModel, cname: str, seen: set[str] | None = None) -> tuple[bool, bool, bool, dict[str, str]]:
    """Return `(is_exact, has_string_index, has_int_index, fields)` including inherited parents."""
    seen = seen or set()
    if cname in seen or cname not in model.classes:
        return False, False, False, {}
    seen.add(cname)
    cls = model.classes[cname]
    is_exact = cls.exact
    has_str = cls.has_string_index
    has_int = cls.has_int_index
    merged: dict[str, str] = {}
    for parent in cls.parents:
        p_exact, p_str, p_int, p_fields = _class_effective_fields(model, parent, seen)
        has_str = has_str or p_str
        has_int = has_int or p_int
        merged.update(p_fields)
        if not p_exact and parent in model.classes:
            # Exact subclasses remain closed unless parent declares `[string]`.
            pass
    merged.update(cls.fields)
    return is_exact, has_str, has_int, merged


def resolve_closed_shape(model: TypeModel, type_expr: str) -> ClosedResolution:
    """Resolve `type_expr` to its closed shape constraints, or `is_closed=False` if open."""
    res = ClosedResolution(closed_records=[])
    visited_aliases: set[str] = set()
    has_open = False

    def walk(expr: str) -> None:
        nonlocal has_open
        s = _strip_outer_parens(expr)
        if not s:
            has_open = True
            return
        if s.endswith("?"):
            res.allows_nil = True
            s = _strip_outer_parens(s[:-1])
        for part in _split_top_level(s, "|"):
            p = _strip_outer_parens(part)
            if not p:
                continue
            if p.endswith("?"):
                res.allows_nil = True
                p = _strip_outer_parens(p[:-1])
            if p == "nil":
                res.allows_nil = True
                continue
            if p in ("any", "table") or p.startswith("table<"):
                has_open = True
                return
            if p.endswith("[]"):
                has_open = True
                return
            if p == "string":
                res.allows_any_string = True
                continue
            if p in ("number", "integer"):
                res.allows_number = True
                continue
            if p == "boolean":
                res.allows_boolean = True
                continue
            if p == "function" or p.startswith("fun(") or p.startswith("async fun("):
                res.allows_function = True
                continue
            if len(p) >= 2 and p[0] in ('"', "'") and p[-1] == p[0]:
                res.allowed_string_literals.add(p[1:-1])
                continue
            if p in ("true", "false"):
                res.allows_boolean = True
                continue
            if p in model.aliases:
                if p in visited_aliases:
                    has_open = True
                    return
                visited_aliases.add(p)
                walk(model.aliases[p])
                visited_aliases.remove(p)
                if has_open:
                    return
                continue
            if p in model.classes:
                is_exact, has_str, has_int, fields = _class_effective_fields(model, p)
                if not is_exact or has_str:
                    has_open = True
                    return
                if not fields and not has_int:
                    # Opaque zero-field native handles (e.g. mare.Token, mare.SandboxSnapshot)
                    # are valid handle alternatives without exposing Lua table shapes.
                    res.opaque_handles.add(p)
                    continue
                res.closed_records.append(RecordShape(fields=fields, allow_int_index=has_int, name=p))
                continue
            if p.startswith("{") and p.endswith("}"):
                rec = _parse_inline_record(p)
                if rec is None:
                    has_open = True
                    return
                res.closed_records.append(rec)
                continue
            has_open = True
            return

    walk(type_expr)
    res.is_closed = (not has_open) and bool(res.closed_records)
    return res


@dataclass
class AstNode:
    kind: str
    start: int
    end: int
    line: int
    column: int
    text: str


@dataclass
class FileAst:
    path: Path
    source_bytes: bytes
    by_kind: dict[str, list[AstNode]]
    span_map: dict[str, dict[tuple[int, int], AstNode]] = field(default_factory=dict)
    args_by_end: dict[int, AstNode] = field(default_factory=dict)


def scan_workspace_ast(workspace: Path) -> dict[Path, FileAst]:
    """Scan all non-`types/` Lua files in `workspace` via one `ast-grep` invocation."""
    targets = [p for p in sorted(workspace.rglob("*.lua")) if "types" not in p.relative_to(workspace).parts]
    if not targets:
        return {}
    cmd = ["ast-grep", "scan", "--inline-rules", _SCAN_RULES, "--json"] + [str(p) for p in targets]
    proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
    if proc.returncode not in (0, 1):
        raise RuntimeError(f"ast-grep boundary scan failed: {proc.stderr.strip()}")
    raw = json.loads(proc.stdout) if proc.stdout.strip() else []
    files: dict[Path, FileAst] = {}
    for p in targets:
        resolved = p.resolve()
        files[resolved] = FileAst(path=p, source_bytes=p.read_bytes(), by_kind={k: [] for k in _AST_KINDS})
    for match in raw:
        fpath = Path(match["file"]).resolve()
        f_ast = files.get(fpath)
        if f_ast is None:
            continue
        rng = match["range"]
        boff = rng["byteOffset"]
        node = AstNode(
            kind=match["ruleId"],
            start=boff["start"],
            end=boff["end"],
            line=rng["start"]["line"] + 1,
            column=rng["start"]["column"] + 1,
            text=match["text"],
        )
        f_ast.by_kind[node.kind].append(node)
    for f_ast in files.values():
        for kind, lst in f_ast.by_kind.items():
            lst.sort(key=lambda n: (n.start, -(n.end - n.start)))
            f_ast.span_map[kind] = {(n.start, n.end): n for n in lst}
        f_ast.args_by_end = {a.end: a for a in f_ast.by_kind["arguments"]}
    return files


def _slice_text(f_ast: FileAst, start: int, end: int) -> str:
    return f_ast.source_bytes[start:end].decode("utf-8", errors="replace")


def _byte_line_col(source_bytes: bytes, offset: int) -> tuple[int, int]:
    prefix = source_bytes[:offset]
    line = prefix.count(b"\n") + 1
    last_nl = prefix.rfind(b"\n")
    col = offset - last_nl
    return line, col


def _split_top_level_span(f_ast: FileAst, start: int, end: int, opaq_nodes: list[AstNode]) -> list[tuple[int, int]]:
    """Split `[start, end)` on commas outside all AST sub-spans."""
    opaque: list[tuple[int, int]] = []
    for n in opaq_nodes:
        if n.start >= start and n.end <= end:
            opaque.append((n.start, n.end))
    opaque.sort()
    merged: list[tuple[int, int]] = []
    for s, e in opaque:
        if merged and s <= merged[-1][1]:
            merged[-1] = (merged[-1][0], max(merged[-1][1], e))
        else:
            merged.append((s, e))

    spans: list[tuple[int, int]] = []
    cur = start
    idx = 0
    raw = f_ast.source_bytes
    i = start
    while i < end:
        while idx < len(merged) and i >= merged[idx][1]:
            idx += 1
        if idx < len(merged) and merged[idx][0] <= i < merged[idx][1]:
            i = merged[idx][1]
            continue
        if raw[i : i + 1] == b",":
            seg = _trim_span(raw, cur, i)
            if seg is not None:
                spans.append(seg)
            cur = i + 1
        i += 1
    seg = _trim_span(raw, cur, end)
    if seg is not None:
        spans.append(seg)
    return spans


def _trim_span(raw: bytes, start: int, end: int) -> tuple[int, int] | None:
    while start < end and raw[start : start + 1] in b" \t\r\n":
        start += 1
    while end > start and raw[end - 1 : end] in b" \t\r\n":
        end -= 1
    if start >= end:
        return None
    return start, end


def _unwrap_parens_span(f_ast: FileAst, start: int, end: int, opaq_nodes: list[AstNode]) -> tuple[int, int]:
    """Unwrap redundant outer `( ... )` spans using exact `parenthesized_expression` nodes."""
    paren_map = {(n.start, n.end): n for n in f_ast.by_kind["parenthesized_expression"]}
    while (start, end) in paren_map:
        inner = _trim_span(f_ast.source_bytes, start + 1, end - 1)
        if inner is None:
            break
        start, end = inner
    return start, end


def _node_by_span(nodes: list[AstNode], start: int, end: int, span_dict: dict[tuple[int, int], AstNode] | None = None) -> AstNode | None:
    if span_dict is not None:
        return span_dict.get((start, end))
    for n in nodes:
        if n.start == start and n.end == end:
            return n
    return None


def _direct_fields_of_table(f_ast: FileAst, table_node: AstNode) -> list[AstNode]:
    """Return `field` AST nodes directly owned by `table_node` (not nested child tables)."""
    child_tables = [
        t for t in f_ast.by_kind["table_constructor"] if t.start > table_node.start and t.end < table_node.end
    ]
    out: list[AstNode] = []
    for fld in f_ast.by_kind["field"]:
        if fld.start < table_node.start or fld.end > table_node.end:
            continue
        if any(t.start <= fld.start and fld.end <= t.end for t in child_tables):
            continue
        out.append(fld)
    return out


def _parse_field_key_value(f_ast: FileAst, fld: AstNode, opaq: list[AstNode]) -> tuple[str, str | None, tuple[int, int]]:
    """Return `(key_kind, key_name, value_span)` where key_kind is `named`|`int`|`positional`|`dynamic`."""
    raw = f_ast.source_bytes
    opaque = [(n.start, n.end) for n in opaq if fld.start <= n.start and n.end <= fld.end]
    eq_pos = -1
    i = fld.start
    while i < fld.end:
        if any(s <= i < e for s, e in opaque):
            i += 1
            continue
        if raw[i : i + 1] == b"=" and raw[i : i + 2] != b"==":
            eq_pos = i
            break
        i += 1
    if eq_pos < 0:
        return "positional", None, (fld.start, fld.end)
    lhs = _slice_text(f_ast, fld.start, eq_pos).strip()
    rhs_span = _trim_span(raw, eq_pos + 1, fld.end) or (eq_pos + 1, fld.end)
    if _IDENT_RE.match(lhs):
        return "named", lhs, rhs_span
    m_sk = _STRING_KEY_RE.match(lhs)
    if m_sk:
        return "named", m_sk.group(2), rhs_span
    if lhs.startswith("[") and lhs.endswith("]") and _INT_LITERAL_RE.match(lhs[1:-1].strip()):
        return "int", lhs[1:-1].strip(), rhs_span
    return "dynamic", lhs, rhs_span


def _preceding_annotations(f_ast: FileAst, stmt_start: int) -> list[str]:
    """Collect contiguous LuaLS comment lines immediately preceding `stmt_start`."""
    stmt_line, _ = _byte_line_col(f_ast.source_bytes, stmt_start)
    comments_by_end_line: dict[int, list[str]] = {}
    for c in f_ast.by_kind["comment"]:
        end_line, _ = _byte_line_col(f_ast.source_bytes, max(c.start, c.end - 1))
        comments_by_end_line.setdefault(end_line, []).append(c.text.strip())
    out: list[str] = []
    cur_line = stmt_line - 1
    while cur_line in comments_by_end_line:
        for text in reversed(comments_by_end_line[cur_line]):
            out.append(text)
        cur_line -= 1
    out.reverse()
    return out


def _is_string_literal(text: str) -> str | None:
    s = text.strip()
    if len(s) >= 2 and s[0] in ('"', "'") and s[-1] == s[0]:
        return s[1:-1]
    if s.startswith("[[") and s.endswith("]]"):
        return s[2:-2]
    return None


@dataclass
class ScopeEnv:
    start: int
    end: int
    parent: ScopeEnv | None
    vars: dict[str, tuple[int, str]] = field(default_factory=dict)  # name -> (offset, type_expr)
    local_funcs: dict[str, CallableSpec] = field(default_factory=dict)
    casts: list[tuple[int, str, str]] = field(default_factory=list)  # (offset, var, type_expr)
    expected_returns: list[str] = field(default_factory=list)


def _lookup_var_type(scope: ScopeEnv, name: str, at_offset: int) -> str | None:
    cur: ScopeEnv | None = scope
    while cur is not None:
        latest_cast: str | None = None
        for c_off, c_var, c_type in cur.casts:
            if c_var == name and c_off <= at_offset:
                latest_cast = c_type
        if latest_cast is not None:
            return latest_cast
        entry = cur.vars.get(name)
        if entry is not None and entry[0] <= at_offset:
            return entry[1]
        cur = cur.parent
    return None


def _lookup_local_func(scope: ScopeEnv, name: str) -> CallableSpec | None:
    cur: ScopeEnv | None = scope
    while cur is not None:
        if name in cur.local_funcs:
            return cur.local_funcs[name]
        cur = cur.parent
    return None


def _type_compatible(model: TypeModel, actual_expr: str, expected_expr: str) -> bool:
    """Check whether provable `actual_expr` satisfies closed `expected_expr`."""
    expected = resolve_closed_shape(model, expected_expr)
    if not expected.is_closed:
        return True
    s = _strip_outer_parens(actual_expr)
    if s.endswith("?"):
        if not expected.allows_nil:
            return False
        s = _strip_outer_parens(s[:-1])
    parts = _split_top_level(s, "|")
    if not parts:
        return False
    for part in parts:
        p = _strip_outer_parens(part)
        if p.endswith("?"):
            if not expected.allows_nil:
                return False
            p = _strip_outer_parens(p[:-1])
        if p == "nil":
            if not expected.allows_nil:
                return False
            continue
        if p in ("any", "table") or p.startswith("table<"):
            return False
        if p in model.aliases:
            if not _type_compatible(model, model.aliases[p], expected_expr):
                return False
            continue
        if p == "string":
            if not expected.allows_any_string:
                return False
            continue
        if p in ("integer", "number"):
            if not expected.allows_number:
                return False
            continue
        if p in ("boolean", "true", "false"):
            if not expected.allows_boolean:
                return False
            continue
        if len(p) >= 2 and p[0] in ('"', "'") and p[-1] == p[0]:
            lit = p[1:-1]
            if expected.allows_any_string or lit in expected.allowed_string_literals:
                continue
            return False
        if p in model.classes:
            if p in expected.opaque_handles:
                continue
            _, _, _, actual_fields = _class_effective_fields(model, p)
            matched = False
            for rec in expected.closed_records:
                if rec.name == p or _is_subclass(model, p, rec.name):
                    matched = True
                    break
                if rec.name.startswith("{") and set(actual_fields.keys()).issubset(set(rec.fields.keys())):
                    matched = True
                    break
            if not matched:
                return False
            continue
        if p.startswith("{") and p.endswith("}"):
            rec_actual = _parse_inline_record(p)
            if rec_actual is None:
                return False
            matched = any(
                set(rec_actual.fields.keys()).issubset(set(rec.fields.keys()))
                and (not rec_actual.allow_int_index or rec.allow_int_index)
                for rec in expected.closed_records
            )
            if not matched:
                return False
            continue
        return False
    return True


def _is_subclass(model: TypeModel, sub: str, sup: str, seen: set[str] | None = None) -> bool:
    if sub == sup:
        return True
    seen = seen or set()
    if sub in seen or sub not in model.classes:
        return False
    seen.add(sub)
    return any(_is_subclass(model, p, sup, seen) for p in model.classes[sub].parents)


def boundary_violations(workspace: Path) -> list[dict[str, Any]]:
    """Return excess-key literal and untyped-closed-arg violations in `workspace`."""
    model = parse_type_model(workspace / "types")
    files = scan_workspace_ast(workspace)
    violations: list[dict[str, Any]] = []

    for f_ast in files.values():
        opaq = (
            f_ast.by_kind["comment"]
            + f_ast.by_kind["string"]
            + f_ast.by_kind["table_constructor"]
            + f_ast.by_kind["arguments"]
            + f_ast.by_kind["parenthesized_expression"]
            + f_ast.by_kind["function_definition"]
            + f_ast.by_kind["bracket_index_expression"]
        )
        root_scope = _build_scopes(model, f_ast, opaq)
        _check_file_annotations(model, f_ast, opaq, root_scope, violations)
        _check_file_calls(model, f_ast, opaq, root_scope, violations)

    violations.sort(key=lambda v: (str(v["file"]), v["line"], v["column"], v["code"], v["message"]))
    return violations


def _scope_for_offset(root: ScopeEnv, offset: int, children_map: dict[int, list[ScopeEnv]]) -> ScopeEnv:
    best = root
    for child in children_map.get(id(root), []):
        if child.start <= offset <= child.end:
            return _scope_for_offset(child, offset, children_map)
    return best


def _build_scopes(model: TypeModel, f_ast: FileAst, opaq: list[AstNode]) -> tuple[ScopeEnv, dict[int, list[ScopeEnv]]]:
    root = ScopeEnv(start=0, end=len(f_ast.source_bytes), parent=None)
    func_nodes = sorted(
        f_ast.by_kind["function_declaration"] + f_ast.by_kind["function_definition"],
        key=lambda n: (n.start, -(n.end - n.start)),
    )
    children_map: dict[int, list[ScopeEnv]] = {}
    all_scopes: list[ScopeEnv] = [root]

    for fn in func_nodes:
        parent = root
        for cand in all_scopes:
            if cand.start <= fn.start and fn.end <= cand.end and (cand.end - cand.start) <= (parent.end - parent.start):
                parent = cand
        scope = ScopeEnv(start=fn.start, end=fn.end, parent=parent)
        children_map.setdefault(id(parent), []).append(scope)
        all_scopes.append(scope)

        anns = _preceding_annotations(f_ast, fn.start)
        param_by_name: dict[str, ParamSpec] = {}
        ordered_ann_params: list[ParamSpec] = []
        returns: list[str] = []
        has_plugin_def = any(_TYPE_LINE_RE.match(a) and "mare.PluginDef" in a for a in anns)
        for a in anns:
            mp = _PARAM_LINE_RE.match(a)
            if mp:
                ptype, _ = _scan_balanced_type(mp.group(2))
                scope.vars[mp.group(1)] = (fn.start, ptype)
                ps = ParamSpec(name=mp.group(1), type_expr=ptype)
                param_by_name[mp.group(1)] = ps
                ordered_ann_params.append(ps)
            mr = _RETURN_LINE_RE.match(a)
            if mr:
                rexpr, _ = _scan_balanced_type(mr.group(1))
                for part in _split_top_level(rexpr, ","):
                    returns.append(part)
        m_sig = re.match(r"^(?:local\s+)?function(?:\s+[A-Za-z_][A-Za-z0-9_.:]*)?\s*\(([^)]*)\)", fn.text.strip())
        if m_sig:
            sig_names = [p.strip() for p in m_sig.group(1).split(",") if p.strip()]
            params = [param_by_name.get(pname, ParamSpec(name=pname, type_expr="any")) for pname in sig_names if pname != "..."]
        else:
            params = ordered_ann_params
        # Contextual `apply(ctx, cfg)` inside `---@type mare.PluginDef` table literals.
        m_apply = re.match(r"^function\s*\(\s*([A-Za-z_][A-Za-z0-9_]*)", fn.text.strip())
        if m_apply and m_apply.group(1) == "ctx":
            parent_tbl = next(
                (t for t in f_ast.by_kind["table_constructor"] if t.start < fn.start and fn.end < t.end),
                None,
            )
            if parent_tbl is not None:
                p_anns = _preceding_annotations(f_ast, parent_tbl.start)
                if has_plugin_def or any("mare.PluginDef" in a for a in p_anns):
                    scope.vars.setdefault("ctx", (fn.start, "mare.Ctx"))
        scope.expected_returns = returns
        mf = _FUNC_DECL_RE.match(fn.text.strip())
        if mf:
            parent.local_funcs[mf.group(1)] = CallableSpec(params=params, returns=returns)

    # Record `@cast` directives per enclosing scope.
    for c in f_ast.by_kind["comment"]:
        mc = _CAST_LINE_RE.match(c.text.strip())
        if mc:
            sc = _scope_for_offset(root, c.start, children_map)
            ctype, _ = _scan_balanced_type(mc.group(2))
            sc.casts.append((c.start, mc.group(1), ctype))

    # Pre-seed local declarations with explicit `---@type` annotations (and safe typed initializers).
    for decl in f_ast.by_kind["variable_declaration"]:
        sc = _scope_for_offset(root, decl.start, children_map)
        anns = _preceding_annotations(f_ast, decl.start)
        explicit_types: list[str] = []
        for a in anns:
            mt = _TYPE_LINE_RE.match(a)
            if mt:
                explicit_types = _split_top_level(mt.group(1), ",")
        m_loc = re.match(r"^local\s+([A-Za-z_][A-Za-z0-9_,\s]*?)(?:=([\s\S]+))?$", decl.text.strip())
        if not m_loc:
            continue
        names = [n.strip() for n in m_loc.group(1).split(",") if _IDENT_RE.match(n.strip())]
        rhs_text = (m_loc.group(2) or "").strip()
        if explicit_types:
            for idx, vname in enumerate(names):
                if idx < len(explicit_types):
                    t_expr, _ = _scan_balanced_type(explicit_types[idx])
                    sc.vars[vname] = (decl.start, t_expr)
            continue
        if rhs_text and "=" in decl.text:
            eq_idx = decl.text.find("=")
            rhs_abs_start = decl.start + eq_idx + 1
            rhs_spans = _split_top_level_span(f_ast, rhs_abs_start, decl.end, opaq)
            if len(rhs_spans) == 1 and len(names) > 1:
                call_node = f_ast.span_map["function_call"].get(
                    _unwrap_parens_span(f_ast, rhs_spans[0][0], rhs_spans[0][1], opaq)
                )
                if call_node is not None:
                    args_node = f_ast.args_by_end.get(call_node.end)
                    rets: list[str] = []
                    if args_node is not None and args_node.start > call_node.start:
                        ctext = _slice_text(f_ast, call_node.start, args_node.start).strip()
                        if ctext in ("pcall", "xpcall") and args_node.text.startswith("("):
                            a_spans = _split_top_level_span(f_ast, args_node.start + 1, args_node.end - 1, opaq)
                            if a_spans:
                                tgt_spec, _ = _resolve_target_from_expr(
                                    model, f_ast, opaq, root, children_map, sc, a_spans[0][0], a_spans[0][1]
                                )
                                if tgt_spec is not None:
                                    rets = ["boolean"] + list(tgt_spec.returns)
                        else:
                            tgt_spec, _ = _resolve_call_target(model, f_ast, opaq, root, children_map, sc, call_node)
                            if tgt_spec is not None:
                                rets = list(tgt_spec.returns)
                    for idx, vname in enumerate(names):
                        if idx < len(rets):
                            sc.vars[vname] = (decl.start, rets[idx])
                    continue
            for idx, vname in enumerate(names):
                if idx >= len(rhs_spans):
                    break
                r_s, r_e = rhs_spans[idx]
                inferred = _infer_expr_type(model, f_ast, opaq, root, children_map, sc, r_s, r_e)
                if inferred is not None:
                    sc.vars[vname] = (decl.start, inferred)
                elif f_ast.span_map["table_constructor"].get((r_s, r_e)) is not None:
                    sc.vars[vname] = (decl.start, "table")

    return root, children_map


def _check_file_annotations(
    model: TypeModel,
    f_ast: FileAst,
    opaq: list[AstNode],
    scope_info: tuple[ScopeEnv, dict[int, list[ScopeEnv]]],
    violations: list[dict[str, Any]],
) -> None:
    root, children_map = scope_info
    # Check `---@type Closed` table initializers in `variable_declaration`, `assignment_statement`, and `return_statement`.
    checked_tables: set[tuple[int, int]] = set()
    for stmt in f_ast.by_kind["variable_declaration"] + f_ast.by_kind["assignment_statement"]:
        anns = _preceding_annotations(f_ast, stmt.start)
        explicit_types: list[str] = []
        for a in anns:
            mt = _TYPE_LINE_RE.match(a)
            if mt:
                explicit_types = _split_top_level(mt.group(1), ",")
        if not explicit_types or "=" not in stmt.text:
            continue
        eq_idx = stmt.text.find("=")
        rhs_start = stmt.start + eq_idx + 1
        rhs_spans = _split_top_level_span(f_ast, rhs_start, stmt.end, opaq)
        for idx, (r_s, r_e) in enumerate(rhs_spans):
            if idx >= len(explicit_types):
                break
            t_expr, _ = _scan_balanced_type(explicit_types[idx])
            expected = resolve_closed_shape(model, t_expr)
            if not expected.is_closed:
                continue
            r_s, r_e = _unwrap_parens_span(f_ast, r_s, r_e, opaq)
            tbl = _node_by_span(f_ast.by_kind["table_constructor"], r_s, r_e)
            if tbl is not None and (tbl.start, tbl.end) not in checked_tables:
                checked_tables.add((tbl.start, tbl.end))
                _check_table_literal(model, f_ast, opaq, tbl, expected, f"`{t_expr}` initializer", violations)

    for ret in f_ast.by_kind["return_statement"]:
        anns = _preceding_annotations(f_ast, ret.start)
        explicit_types: list[str] = []
        for a in anns:
            mt = _TYPE_LINE_RE.match(a)
            if mt:
                explicit_types = _split_top_level(mt.group(1), ",")
        sc = _scope_for_offset(root, ret.start, children_map)
        ret_types = explicit_types or sc.expected_returns
        if not ret_types:
            continue
        body_start = ret.start + len("return")
        expr_spans = _split_top_level_span(f_ast, body_start, ret.end, opaq)
        for idx, (r_s, r_e) in enumerate(expr_spans):
            if idx >= len(ret_types):
                break
            t_expr, _ = _scan_balanced_type(ret_types[idx])
            expected = resolve_closed_shape(model, t_expr)
            if not expected.is_closed:
                continue
            r_s, r_e = _unwrap_parens_span(f_ast, r_s, r_e, opaq)
            tbl = _node_by_span(f_ast.by_kind["table_constructor"], r_s, r_e)
            if tbl is not None and (tbl.start, tbl.end) not in checked_tables:
                checked_tables.add((tbl.start, tbl.end))
                _check_table_literal(model, f_ast, opaq, tbl, expected, f"`{t_expr}` return value", violations)


def _infer_expr_type(
    model: TypeModel,
    f_ast: FileAst,
    opaq: list[AstNode],
    root: ScopeEnv,
    children_map: dict[int, list[ScopeEnv]],
    scope: ScopeEnv,
    start: int,
    end: int,
) -> str | None:
    start, end = _unwrap_parens_span(f_ast, start, end, opaq)
    text = _slice_text(f_ast, start, end).strip()
    if not text:
        return None
    if text == "nil":
        return "nil"
    if text in ("true", "false"):
        return text
    if _NUM_LITERAL_RE.match(text):
        return "integer" if _INT_LITERAL_RE.match(text) else "number"
    s_lit = _is_string_literal(text)
    if s_lit is not None:
        return f'"{s_lit}"'
    bin_node = f_ast.span_map["binary_expression"].get((start, end))
    if bin_node is not None:
        bin_split = _split_binary_or_and(f_ast, start, end, opaq)
        if bin_split is not None:
            op, left, right = bin_split
            r_type = _infer_expr_type(model, f_ast, opaq, root, children_map, scope, right[0], right[1])
            if op == "and":
                return r_type
            l_type = _infer_expr_type(model, f_ast, opaq, root, children_map, scope, left[0], left[1])
            if l_type is not None and r_type is not None:
                if r_type != "nil":
                    l_clean = " | ".join(
                        p.strip() for p in _split_top_level(l_type.rstrip("?"), "|") if p.strip() not in ("nil", "")
                    )
                    l_type = l_clean or l_type
                return f"{l_type} | {r_type}"
            return None
        if ".." in text:
            inner_opaq = [
                (n.start, n.end)
                for n in (opaq + f_ast.by_kind["binary_expression"])
                if n.start >= start and n.end <= end and (n.start > start or n.end < end)
            ]
            raw = f_ast.source_bytes
            i = start
            while i + 1 < end:
                hit = next((e for s, e in inner_opaq if s <= i < e), None)
                if hit is not None:
                    i = hit
                    continue
                if raw[i : i + 2] == b".." and raw[i : i + 3] != b"...":
                    return "string"
                i += 1
    if _IDENT_RE.match(text):
        if text in model.globals:
            return model.globals[text]
        vtype = _lookup_var_type(scope, text, start)
        if vtype is not None and (vtype.endswith("?") or "|nil" in vtype):
            pre = f_ast.source_bytes[scope.start : start].decode("utf-8", errors="replace")
            if re.search(rf"\b(?:if\s+not\s+{re.escape(text)}\b[^\n]*\bthen\b[^;]*?\breturn\b|assert\(\s*{re.escape(text)}\b)", pre):
                stripped = [p.strip() for p in _split_top_level(vtype.rstrip("?"), "|") if p.strip() not in ("nil", "")]
                if stripped:
                    return " | ".join(stripped)
        return vtype
    # Indexed access `tbl[key]`
    brk_node = f_ast.span_map["bracket_index_expression"].get((start, end))
    if brk_node is not None and "[" in text and text.endswith("]"):
        lbr = text.rfind("[")
        if lbr > 0:
            base_type = _infer_expr_type(model, f_ast, opaq, root, children_map, scope, start, start + lbr)
            if base_type:
                parts = [p.strip().rstrip("?") for p in _split_top_level(base_type.rstrip("?"), "|") if p.strip() != "nil"]
                if len(parts) == 1:
                    bt = _strip_outer_parens(parts[0])
                    if bt.endswith("[]"):
                        return f"{bt[:-2]}|nil"
                    m_tbl = re.match(r"^table<[^,]+,\s*(.+)>$", bt)
                    if m_tbl:
                        return f"{m_tbl.group(1).strip()}|nil"
    # Field access `obj.field`
    dot_node = f_ast.span_map["dot_index_expression"].get((start, end))
    if dot_node is not None and "." in text:
        if text in model.globals:
            return model.globals[text]
        obj_part, field_part = text.rsplit(".", 1)
        last_dot = text.rfind(".")
        obj_end = start + last_dot
        obj_type = _infer_expr_type(model, f_ast, opaq, root, children_map, scope, start, obj_end)
        if obj_type is not None:
            for alt in _split_top_level(obj_type, "|"):
                alt_c = alt.strip().rstrip("?")
                if alt_c in model.classes:
                    _, _, _, fields = _class_effective_fields(model, alt_c)
                    if field_part in fields:
                        return fields[field_part]
                full_global = f"{alt_c}.{field_part}"
                if full_global in model.globals:
                    return model.globals[full_global]
        return None
    # Function / method call return type
    call_node = f_ast.span_map["function_call"].get((start, end))
    if call_node is not None:
        args_node = f_ast.args_by_end.get(call_node.end)
        if args_node is not None and args_node.start > call_node.start:
            callee = _slice_text(f_ast, call_node.start, args_node.start).strip()
            if re.search(r":(?:format|upper|lower|sub|gsub|match|rep|reverse)$", callee) or re.match(r"^string\.(?:format|upper|lower|sub|gsub|match|rep|char)$", callee):
                return "string"
        spec, _ = _resolve_call_target(model, f_ast, opaq, root, children_map, scope, call_node)
        if spec is not None and spec.returns:
            return spec.returns[0]
        # Special case: `ctx:get("service_name")`
        if args_node is not None and args_node.start > call_node.start:
            callee = _slice_text(f_ast, call_node.start, args_node.start).strip()
            if callee.endswith(":get") and args_node.text.startswith("("):
                arg_spans = _split_top_level_span(f_ast, args_node.start + 1, args_node.end - 1, opaq)
                if len(arg_spans) == 1:
                    svc_name = _is_string_literal(_slice_text(f_ast, arg_spans[0][0], arg_spans[0][1]))
                    if svc_name and svc_name in model.service_types:
                        return f"{model.service_types[svc_name]}?"
        return None
    return None


def _resolve_call_target(
    model: TypeModel,
    f_ast: FileAst,
    opaq: list[AstNode],
    root: ScopeEnv,
    children_map: dict[int, list[ScopeEnv]],
    scope: ScopeEnv,
    call_node: AstNode,
) -> tuple[CallableSpec | None, int]:
    """Return `(CallableSpec, arg_offset)` for `call_node`. `arg_offset` skips `self` on dot-calls."""
    args_node = next(
        (a for a in f_ast.by_kind["arguments"] if a.end == call_node.end and a.start > call_node.start),
        None,
    )
    if args_node is None:
        return None, 0
    callee_start, callee_end = call_node.start, args_node.start
    callee_text = _slice_text(f_ast, callee_start, callee_end).strip()

    # `obj:method(...)`
    m_expr = _node_by_span(f_ast.by_kind["method_index_expression"], callee_start, callee_end)
    if m_expr is not None and ":" in callee_text:
        colon_pos = callee_text.rfind(":")
        obj_type = _infer_expr_type(model, f_ast, opaq, root, children_map, scope, callee_start, callee_start + colon_pos)
        meth = callee_text[colon_pos + 1 :].strip()
        if obj_type:
            for alt in _split_top_level(obj_type, "|"):
                cname = alt.strip().rstrip("?")
                if cname in model.classes and meth in model.classes[cname].methods:
                    return model.classes[cname].methods[meth], 0
        return None, 0

    # `a.b(...)`
    d_expr = _node_by_span(f_ast.by_kind["dot_index_expression"], callee_start, callee_end)
    if d_expr is not None and "." in callee_text:
        dot_pos = callee_text.rfind(".")
        fn_name = callee_text[dot_pos + 1 :].strip()
        if callee_text in model.functions:
            return model.functions[callee_text], 0
        obj_type = _infer_expr_type(model, f_ast, opaq, root, children_map, scope, callee_start, callee_start + dot_pos)
        if obj_type:
            for alt in _split_top_level(obj_type, "|"):
                cname = alt.strip().rstrip("?")
                full = f"{cname}.{fn_name}"
                if full in model.functions:
                    return model.functions[full], 0
                if cname in model.classes and fn_name in model.classes[cname].methods:
                    spec = model.classes[cname].methods[fn_name]
                    return spec, (1 if spec.is_method else 0)
        return None, 0

    if callee_text in model.functions:
        return model.functions[callee_text], 0
    lfn = _lookup_local_func(scope, callee_text)
    if lfn is not None:
        return lfn, 0
    return None, 0


def _resolve_target_from_expr(
    model: TypeModel,
    f_ast: FileAst,
    opaq: list[AstNode],
    root: ScopeEnv,
    children_map: dict[int, list[ScopeEnv]],
    scope: ScopeEnv,
    start: int,
    end: int,
) -> tuple[CallableSpec | None, int]:
    start, end = _unwrap_parens_span(f_ast, start, end, opaq)
    expr_text = _slice_text(f_ast, start, end).strip()
    if expr_text in model.functions:
        return model.functions[expr_text], 0
    d_expr = _node_by_span(f_ast.by_kind["dot_index_expression"], start, end)
    if d_expr is not None and "." in expr_text:
        dot_pos = expr_text.rfind(".")
        fn_name = expr_text[dot_pos + 1 :].strip()
        obj_type = _infer_expr_type(model, f_ast, opaq, root, children_map, scope, start, start + dot_pos)
        if obj_type:
            for alt in _split_top_level(obj_type, "|"):
                cname = alt.strip().rstrip("?")
                full = f"{cname}.{fn_name}"
                if full in model.functions:
                    return model.functions[full], 0
                if cname in model.classes and fn_name in model.classes[cname].methods:
                    spec = model.classes[cname].methods[fn_name]
                    return spec, (1 if spec.is_method else 0)
    return None, 0


def _check_table_literal(
    model: TypeModel,
    f_ast: FileAst,
    opaq: list[AstNode],
    table_node: AstNode,
    expected: ClosedResolution,
    context_label: str,
    violations: list[dict[str, Any]],
) -> None:
    """Validate every field key of `table_node` against `expected` closed record shape(s)."""
    fields = _direct_fields_of_table(f_ast, table_node)
    parsed = [_parse_field_key_value(f_ast, fld, opaq) + (fld,) for fld in fields]
    best_errors: list[dict[str, Any]] | None = None

    for rec in expected.closed_records:
        errs: list[dict[str, Any]] = []
        for key_kind, key_name, val_span, fld_node in parsed:
            if key_kind == "dynamic":
                errs.append(
                    {
                        "file": f_ast.path,
                        "line": fld_node.line,
                        "column": fld_node.column,
                        "code": "excess-field",
                        "message": f"dynamic key `{key_name}` is not allowed in closed {context_label}",
                    }
                )
            elif key_kind in ("positional", "int"):
                if not rec.allow_int_index:
                    errs.append(
                        {
                            "file": f_ast.path,
                            "line": fld_node.line,
                            "column": fld_node.column,
                            "code": "excess-field",
                            "message": f"positional/indexed entry is not allowed in closed {context_label}",
                        }
                    )
            elif key_kind == "named" and key_name is not None:
                if key_name not in rec.fields:
                    errs.append(
                        {
                            "file": f_ast.path,
                            "line": fld_node.line,
                            "column": fld_node.column,
                            "code": "excess-field",
                            "message": f"unknown field `{key_name}` on closed {context_label}",
                        }
                    )
                else:
                    sub_shape = resolve_closed_shape(model, rec.fields[key_name])
                    if sub_shape.is_closed:
                        v_s, v_e = _unwrap_parens_span(f_ast, val_span[0], val_span[1], opaq)
                        sub_tbl = _node_by_span(f_ast.by_kind["table_constructor"], v_s, v_e)
                        if sub_tbl is not None:
                            _check_table_literal(
                                model,
                                f_ast,
                                opaq,
                                sub_tbl,
                                sub_shape,
                                f"field `{key_name}` ({rec.fields[key_name]})",
                                errs,
                            )
        if not errs:
            return
        if best_errors is None or len(errs) < len(best_errors):
            best_errors = errs

    if best_errors:
        violations.extend(best_errors)


def _split_binary_or_and(
    f_ast: FileAst, start: int, end: int, opaq: list[AstNode]
) -> tuple[str, tuple[int, int], tuple[int, int]] | None:
    """Split a `binary_expression` `[start, end)` on its top-level `or` / `and` operator."""
    bin_node = _node_by_span(f_ast.by_kind["binary_expression"], start, end)
    if bin_node is None:
        return None
    inner_opaq = [
        (n.start, n.end)
        for n in (opaq + f_ast.by_kind["binary_expression"])
        if n.start >= start and n.end <= end and (n.start > start or n.end < end)
    ]
    inner_opaq.sort()
    raw = f_ast.source_bytes
    i = start
    while i < end:
        containing = next((e for s, e in inner_opaq if s <= i < e), None)
        if containing is not None:
            i = containing
            continue
        for kw in (b"or", b"and"):
            klen = len(kw)
            if raw[i : i + klen] == kw:
                prev_ok = i == start or raw[i - 1 : i] in b" \t\r\n)"
                next_ok = i + klen <= end and raw[i + klen : i + klen + 1] in b" \t\r\n("
                if prev_ok and next_ok:
                    left = _trim_span(raw, start, i)
                    right = _trim_span(raw, i + klen, end)
                    if left is not None and right is not None:
                        return kw.decode("ascii"), left, right
        i += 1
    return None


def _check_arg_expr(
    model: TypeModel,
    f_ast: FileAst,
    opaq: list[AstNode],
    root: ScopeEnv,
    children_map: dict[int, list[ScopeEnv]],
    scope: ScopeEnv,
    arg_start: int,
    arg_end: int,
    param: ParamSpec,
    context_label: str,
    violations: list[dict[str, Any]],
) -> None:
    expected = resolve_closed_shape(model, param.type_expr)
    if not expected.is_closed:
        return
    a_s, a_e = _unwrap_parens_span(f_ast, arg_start, arg_end, opaq)
    bin_split = _split_binary_or_and(f_ast, a_s, a_e, opaq)
    if bin_split is not None:
        op, left, right = bin_split
        if op == "or":
            left_param = ParamSpec(name=param.name, type_expr=f"{param.type_expr}|nil", optional=True)
            _check_arg_expr(model, f_ast, opaq, root, children_map, scope, left[0], left[1], left_param, context_label, violations)
            _check_arg_expr(model, f_ast, opaq, root, children_map, scope, right[0], right[1], param, context_label, violations)
            return
        if op == "and":
            _check_arg_expr(model, f_ast, opaq, root, children_map, scope, right[0], right[1], param, context_label, violations)
            return
    tbl = _node_by_span(f_ast.by_kind["table_constructor"], a_s, a_e)
    if tbl is not None:
        _check_table_literal(model, f_ast, opaq, tbl, expected, f"parameter `{param.name}` ({param.type_expr}) of {context_label}", violations)
        return
    inferred = _infer_expr_type(model, f_ast, opaq, root, children_map, scope, a_s, a_e)
    if inferred is not None:
        if inferred == "nil" and (expected.allows_nil or param.optional):
            return
        check_expr = f"{param.type_expr}|nil" if (param.optional and not expected.allows_nil) else param.type_expr
        if _type_compatible(model, inferred, check_expr):
            return
    line, col = _byte_line_col(f_ast.source_bytes, a_s)
    snippet = _slice_text(f_ast, a_s, a_e).strip().replace("\n", " ")
    if len(snippet) > 60:
        snippet = snippet[:57] + "..."
    detail = f"inferred `{inferred}`" if inferred is not None else "no provable type"
    violations.append(
        {
            "file": f_ast.path,
            "line": line,
            "column": col,
            "code": "untyped-boundary-arg",
            "message": f"cannot prove `{snippet}` matches closed parameter `{param.name}` ({param.type_expr}) of {context_label} ({detail})",
        }
    )


def _check_file_calls(
    model: TypeModel,
    f_ast: FileAst,
    opaq: list[AstNode],
    scope_info: tuple[ScopeEnv, dict[int, list[ScopeEnv]]],
    violations: list[dict[str, Any]],
) -> None:
    root, children_map = scope_info
    for call_node in f_ast.by_kind["function_call"]:
        args_node = next(
            (a for a in f_ast.by_kind["arguments"] if a.end == call_node.end and a.start > call_node.start),
            None,
        )
        if args_node is None:
            continue
        scope = _scope_for_offset(root, call_node.start, children_map)
        callee_text = _slice_text(f_ast, call_node.start, args_node.start).strip()

        if args_node.text.startswith("{"):
            arg_spans = [(args_node.start, args_node.end)]
        elif args_node.text.startswith("("):
            arg_spans = _split_top_level_span(f_ast, args_node.start + 1, args_node.end - 1, opaq)
        else:
            continue

        # Handle `pcall(fn, ...)` / `xpcall(fn, errh, ...)` forwarding.
        if callee_text in ("pcall", "xpcall") and arg_spans:
            fn_offset = 1 if callee_text == "pcall" else 2
            spec, self_skip = _resolve_target_from_expr(
                model, f_ast, opaq, root, children_map, scope, arg_spans[0][0], arg_spans[0][1]
            )
            if spec is None:
                continue
            fn_label = _slice_text(f_ast, arg_spans[0][0], arg_spans[0][1]).strip()
            forwarded = arg_spans[fn_offset + self_skip :]
            for idx, param in enumerate(spec.params):
                if idx < len(forwarded):
                    _check_arg_expr(
                        model, f_ast, opaq, root, children_map, scope, forwarded[idx][0], forwarded[idx][1], param, fn_label, violations
                    )
            continue

        spec, self_skip = _resolve_call_target(model, f_ast, opaq, root, children_map, scope, call_node)
        if spec is None:
            continue
        actual_args = arg_spans[self_skip:]
        for idx, param in enumerate(spec.params):
            if idx < len(actual_args):
                _check_arg_expr(
                    model, f_ast, opaq, root, children_map, scope, actual_args[idx][0], actual_args[idx][1], param, callee_text, violations
                )
