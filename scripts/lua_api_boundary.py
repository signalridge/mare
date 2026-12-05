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
_GENERIC_LINE_RE = re.compile(r"^---@generic\s+(.+)$")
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
    "block",
    "if_statement",
    "elseif_statement",
    "else_statement",
    "while_statement",
    "repeat_statement",
    "do_statement",
    "for_statement",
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
    overloads: list[CallableSpec] = field(default_factory=list)
    has_vararg: bool = False
    generics: list[str] = field(default_factory=list)


@dataclass
class ClassSpec:
    name: str
    exact: bool = False
    parents: list[str] = field(default_factory=list)
    fields: dict[str, str] = field(default_factory=dict)
    optional_fields: set[str] = field(default_factory=set)
    has_string_index: bool = False
    has_int_index: bool = False
    int_index_type: str | None = None
    methods: dict[str, CallableSpec] = field(default_factory=dict)


@dataclass
class TypeModel:
    classes: dict[str, ClassSpec] = field(default_factory=dict)
    aliases: dict[str, str] = field(default_factory=dict)
    globals: dict[str, str] = field(default_factory=dict)
    functions: dict[str, CallableSpec] = field(default_factory=dict)
    service_types: dict[str, str] = field(default_factory=dict)
    modules: dict[str, str] = field(default_factory=dict)
    callable_modules: set[str] = field(default_factory=set)
    workspace_modules: dict[str, dict[str, CallableSpec]] = field(default_factory=dict)
    workspace_factories: dict[str, CallableSpec] = field(default_factory=dict)


@dataclass
class RecordShape:
    fields: dict[str, str]
    allow_int_index: bool = False
    int_index_type: str | None = None
    optional_fields: set[str] = field(default_factory=set)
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


def _scan_balanced_type(raw: str, allow_comma: bool = False) -> tuple[str, int]:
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
            if ch in ("|", ":") or (allow_comma and ch == ","):
                i += 1
                last_token_end = i
                expect_continuation = True
                continue
            if ch == "," and not allow_comma:
                break
            if ch in (" ", "\t"):
                j = i
                while j < n and raw[j] in (" ", "\t"):
                    j += 1
                if j >= n:
                    break
                nxt = raw[j]
                prefix_tail = raw[:last_token_end].rstrip()
                if expect_continuation or nxt == "|" or (allow_comma and nxt == ","):
                    i = j
                    continue
                if nxt == ":" and prefix_tail.endswith(")"):
                    i = j
                    continue
                if nxt == "(" and prefix_tail.endswith("fun"):
                    i = j
                    continue
                if prefix_tail.endswith("async") and raw[j:].startswith("fun"):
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
    s = _strip_outer_parens(type_expr)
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
    has_vararg = False
    if raw_params:
        for item in _split_top_level(raw_params, ","):
            stripped = item.strip()
            if stripped == "..." or stripped.startswith("...:"):
                has_vararg = True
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
        ret_str, _ = _scan_balanced_type(rest[1:].strip(), allow_comma=True)
        returns = _split_top_level(_strip_outer_parens(ret_str), ",")
    is_method = bool(params and params[0].name == "self")
    if is_method:
        params = params[1:]
    return CallableSpec(params=params, returns=returns, is_method=is_method, has_vararg=has_vararg)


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


def _parse_inline_record(type_expr: str, *, allow_open: bool = False) -> RecordShape | None:
    s = _strip_outer_parens(type_expr)
    if not (s.startswith("{") and s.endswith("}")):
        return None
    inner = s[1:-1].strip()
    if not inner:
        return None
    fields: dict[str, str] = {}
    optional_fields: set[str] = set()
    allow_int_index = False
    int_index_type: str | None = None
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
            int_index_type = entry.strip()
            continue
        raw_key = entry[:colon_idx].strip()
        is_opt = raw_key.endswith("?")
        key = raw_key.rstrip("?").strip()
        val_type = entry[colon_idx + 1 :].strip()
        if is_opt or val_type.endswith("?") or any(p.strip() == "nil" for p in _split_top_level(val_type, "|")):
            is_opt = True
        if key.startswith("[") and key.endswith("]"):
            inner_k = key[1:-1].strip()
            if inner_k in ("string", "any"):
                if allow_open:
                    continue
                return None
            if inner_k in ("integer", "number") or _INT_LITERAL_RE.match(inner_k):
                allow_int_index = True
                if inner_k in ("integer", "number"):
                    int_index_type = val_type
                continue
            m_str = re.match(r'^["\'](.+)["\']$', inner_k)
            if m_str:
                fields[m_str.group(1)] = val_type
                if is_opt:
                    optional_fields.add(m_str.group(1))
                continue
            return None
        if _IDENT_RE.match(key):
            fields[key] = val_type
            if is_opt:
                optional_fields.add(key)
        else:
            return None
    if not fields and not allow_int_index:
        return None
    return RecordShape(
        fields=fields,
        allow_int_index=allow_int_index,
        int_index_type=int_index_type,
        optional_fields=optional_fields,
        name=s,
    )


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
        meta_module: str | None = None
        pending_params: list[ParamSpec] = []
        pending_returns: list[str] = []
        pending_overloads: list[CallableSpec] = []
        pending_generics: list[str] = []
        pending_has_vararg = False
        pending_type: str | None = None
        pending_alias: str | None = None
        alias_variants: list[str] = []

        def reset_callable() -> None:
            nonlocal pending_params, pending_returns, pending_overloads, pending_generics, pending_has_vararg, pending_type
            pending_params = []
            pending_returns = []
            pending_overloads = []
            pending_generics = []
            pending_has_vararg = False
            pending_type = None

        def flush_alias() -> None:
            nonlocal pending_alias, alias_variants
            if pending_alias and alias_variants:
                model.aliases[pending_alias] = " | ".join(alias_variants)
            pending_alias = None
            alias_variants = []

        for raw_line in lines:
            line = raw_line.strip()
            if line.startswith("---@meta "):
                mod_name = line[len("---@meta ") :].strip()
                if mod_name and mod_name != "_":
                    meta_module = mod_name
                    if mod_name not in model.modules:
                        model.modules[mod_name] = mod_name
                continue
            if not line:
                flush_alias()
                reset_callable()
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
                reset_callable()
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
                    current_class.int_index_type = ftype
                else:
                    m_sk = _STRING_KEY_RE.match(fkey)
                    key_name = m_sk.group(2) if m_sk else fkey
                    header_part = line[: len(line) - len(m_field.group(2))]
                    is_opt = (
                        f"{fkey}?" in header_part
                        or ftype.endswith("?")
                        or any(p.strip() == "nil" for p in _split_top_level(ftype, "|"))
                    )
                    current_class.fields[key_name] = ftype
                    if is_opt:
                        current_class.optional_fields.add(key_name)
                    fun_spec = _parse_fun_signature(ftype)
                    if fun_spec is not None:
                        current_class.methods[key_name] = fun_spec
                continue

            if line.startswith("---@overload "):
                current_class = None
                ov = _parse_fun_signature(line[len("---@overload ") :].strip())
                if ov is not None:
                    pending_overloads.append(ov)
                continue

            m_gen = _GENERIC_LINE_RE.match(line)
            if m_gen:
                current_class = None
                for g in m_gen.group(1).split(","):
                    gname = g.split(":", 1)[0].strip()
                    if _IDENT_RE.match(gname):
                        pending_generics.append(gname)
                continue

            m_param = _PARAM_LINE_RE.match(line)
            if m_param:
                current_class = None
                pname_raw = m_param.group(1)
                opt = line[len("---@param ") :].lstrip().startswith(f"{pname_raw}?")
                ptype, _ = _scan_balanced_type(m_param.group(2))
                if pname_raw == "...":
                    pending_has_vararg = True
                else:
                    pending_params.append(ParamSpec(name=pname_raw, type_expr=ptype, optional=opt or ptype.endswith("?")))
                continue

            m_ret = _RETURN_LINE_RE.match(line)
            if m_ret:
                current_class = None
                ret_expr, _ = _scan_balanced_type(m_ret.group(1), allow_comma=True)
                for part in _split_top_level(ret_expr, ","):
                    part_t, _ = _scan_balanced_type(part)
                    if part_t:
                        pending_returns.append(part_t)
                continue

            m_type = _TYPE_LINE_RE.match(line)
            if m_type:
                current_class = None
                pending_type, _ = _scan_balanced_type(m_type.group(1), allow_comma=True)
                continue

            if line.startswith("---"):
                continue

            m_ret_fn = re.match(r"^return\s+function\s*\(([^)]*)\)", line)
            if m_ret_fn and meta_module and not model.functions.get(meta_module):
                sig_vararg = "..." in m_ret_fn.group(1)
                model.callable_modules.add(meta_module)
                model.functions[meta_module] = CallableSpec(
                    params=pending_params,
                    returns=pending_returns,
                    is_method=False,
                    overloads=pending_overloads,
                    has_vararg=pending_has_vararg or sig_vararg,
                    generics=pending_generics,
                )
                current_class = None
                reset_callable()
                continue

            m_func = _FUNC_DECL_RE.match(line)
            if m_func:
                full = m_func.group(1)
                sep = ":" if ":" in full else "."
                if sep in full:
                    base, meth = full.rsplit(sep, 1)
                else:
                    base, meth = "", full
                m_sig_p = re.search(r"\(([^)]*)\)", line[m_func.start() :])
                sig_vararg = bool(m_sig_p and "..." in m_sig_p.group(1))
                cspec = CallableSpec(
                    params=pending_params,
                    returns=pending_returns,
                    is_method=(sep == ":"),
                    overloads=pending_overloads,
                    has_vararg=pending_has_vararg or sig_vararg,
                    generics=pending_generics,
                )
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
                reset_callable()
                continue

            m_assign = _VAR_INIT_RE.match(line)
            if m_assign:
                lhs = m_assign.group(1)
                rhs = m_assign.group(2).strip()
                is_local = line.startswith("local ")
                if is_local and current_class is not None:
                    local_classes[lhs] = current_class.name
                    if meta_module:
                        model.modules[meta_module] = current_class.name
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
                reset_callable()
                continue

            current_class = None
            reset_callable()

    # Populate `ctx.<service>` and `ctx:get("<service>")` mappings from `mare.Ctx`.
    ctx_cls = model.classes.get("mare.Ctx")
    if ctx_cls is not None:
        for fname, ftype in ctx_cls.fields.items():
            if ftype in model.classes:
                model.service_types[fname] = ftype
    model.functions.setdefault(
        "setmetatable",
        CallableSpec(
            params=[ParamSpec("table", "T"), ParamSpec("metatable", "table|nil")],
            returns=["T"],
            generics=["T"],
        ),
    )
    return model


def _class_effective_fields(
    model: TypeModel, cname: str, seen: set[str] | None = None
) -> tuple[bool, bool, bool, str | None, dict[str, str], set[str]]:
    """Return `(is_exact, has_string_index, has_int_index, int_index_type, fields, optional_fields)` including parents."""
    seen = seen or set()
    if cname in seen or cname not in model.classes:
        return False, False, False, None, {}, set()
    seen.add(cname)
    cls = model.classes[cname]
    is_exact = cls.exact
    has_str = cls.has_string_index
    has_int = cls.has_int_index
    int_type = cls.int_index_type
    merged: dict[str, str] = {}
    opt_fields: set[str] = set()
    for parent in cls.parents:
        p_exact, p_str, p_int, p_int_t, p_fields, p_opts = _class_effective_fields(model, parent, seen)
        has_str = has_str or p_str
        has_int = has_int or p_int
        if int_type is None:
            int_type = p_int_t
        merged.update(p_fields)
        opt_fields.update(p_opts)
        if not p_exact and parent in model.classes:
            pass
    merged.update(cls.fields)
    opt_fields.update(cls.optional_fields)
    return is_exact, has_str, has_int, int_type, merged, opt_fields


def _extract_array_elem_type(expr: str) -> str | None:
    s = _strip_outer_parens(expr)
    if s.endswith("?"):
        s = _strip_outer_parens(s[:-1])
    if s.endswith("[]"):
        return _strip_outer_parens(s[:-2])
    return None


def _extract_map_kv_types(expr: str) -> tuple[str, str] | None:
    s = _strip_outer_parens(expr)
    if s.endswith("?"):
        s = _strip_outer_parens(s[:-1])
    if s.startswith("table<") and s.endswith(">"):
        inner = s[6:-1]
        parts = _split_top_level(inner, ",")
        if len(parts) == 2:
            return parts[0].strip(), parts[1].strip()
    return None


def _flatten_union_parts(expr: str) -> list[str]:
    """Flatten nested parenthesized union branches `(A | B) | C` into `[A, B, C]`."""
    out: list[str] = []
    for part in _split_top_level(_strip_outer_parens(expr), "|"):
        p = _strip_outer_parens(part)
        if not p:
            continue
        sub = _split_top_level(p, "|")
        if len(sub) > 1:
            out.extend(_flatten_union_parts(p))
        else:
            out.append(p)
    return out


def _strip_nil_alternatives(expr: str) -> tuple[str, bool]:
    s = _strip_outer_parens(expr)
    allows_nil = False
    if s.endswith("?"):
        allows_nil = True
        s = _strip_outer_parens(s[:-1])
    parts: list[str] = []
    for p in _flatten_union_parts(s):
        if p.endswith("?"):
            allows_nil = True
            p = _strip_outer_parens(p[:-1])
        if p == "nil":
            allows_nil = True
            continue
        if len(_split_top_level(p, "|")) > 1:
            sub_non_nil, sub_nil = _strip_nil_alternatives(p)
            allows_nil = allows_nil or sub_nil
            if sub_non_nil:
                parts.extend(_flatten_union_parts(sub_non_nil))
            continue
        parts.append(p)
    return " | ".join(parts), allows_nil


def _type_requires_check(model: TypeModel, type_expr: str, seen: set[str] | None = None) -> bool:
    """Return True if `type_expr` is closed or is an array/map/union constrained by closed boundary types."""
    if resolve_closed_shape(model, type_expr).is_closed:
        return True
    seen = seen or set()
    non_nil, _ = _strip_nil_alternatives(type_expr)
    if not non_nil:
        return False
    parts = _split_top_level(non_nil, "|")
    has_closed_part = False
    for part in parts:
        p = _strip_outer_parens(part)
        if p in ("any", "table"):
            return False
        if p in model.aliases:
            if p in seen:
                return False
            seen.add(p)
            ok = _type_requires_check(model, model.aliases[p], seen)
            seen.remove(p)
            if ok:
                has_closed_part = True
            continue
        arr = _extract_array_elem_type(p)
        if arr is not None:
            if _type_requires_check(model, arr, seen):
                has_closed_part = True
            continue
        kv = _extract_map_kv_types(p)
        if kv is not None:
            if _type_requires_check(model, kv[1], seen):
                has_closed_part = True
            continue
        if resolve_closed_shape(model, p).is_closed:
            has_closed_part = True
            continue
        if p in model.classes:
            # Open class alternative means the union allows open tables/classes.
            return False
    return has_closed_part


def _empty_table_satisfies_type(model: TypeModel, type_expr: str) -> bool:
    """Return True iff `{}` is a valid inhabitant of at least one non-nil alternative in `type_expr`."""
    non_nil, _ = _strip_nil_alternatives(type_expr)
    if not non_nil:
        return False
    seen: set[str] = set()
    queue = list(_flatten_union_parts(non_nil))
    while queue:
        alt = _strip_outer_parens(queue.pop(0)).rstrip("?")
        if not alt:
            continue
        if alt in model.aliases:
            if alt in seen:
                continue
            seen.add(alt)
            queue.extend(_flatten_union_parts(model.aliases[alt]))
            continue
        if alt in ("table", "any"):
            return True
        if _extract_array_elem_type(alt) is not None or _extract_map_kv_types(alt) is not None:
            return True
        if alt in model.classes:
            is_exact, _, has_int, _, fields, opt_fields = _class_effective_fields(model, alt)
            if not fields and not has_int:
                if is_exact:
                    # Zero-field exact native handle (e.g. mare.Token) is opaque, not `{}`.
                    return False
                return True
            if set(fields.keys()).issubset(opt_fields):
                return True
            continue
        if alt.startswith("{") and alt.endswith("}"):
            rec = _parse_inline_record(alt, allow_open=True)
            if rec is not None and set(rec.fields.keys()).issubset(rec.optional_fields):
                return True
            if rec is None and ("[string]:" in alt or "[any]:" in alt):
                return True
            continue
    return False


def _strip_falsy_alternatives(type_expr: str) -> str:
    """Remove `nil` and `false` literals from a union expression."""
    parts: list[str] = []
    for raw in _split_top_level(type_expr, "|"):
        p = _strip_outer_parens(raw)
        if not p or p in ("nil", "false"):
            continue
        if p.endswith("?"):
            p = _strip_outer_parens(p[:-1])
        if p and p not in ("nil", "false"):
            parts.append(p)
    return " | ".join(parts)


def _strip_outer_parens_balanced(expr: str) -> str:
    s = expr.strip()
    while len(s) >= 2 and s[0] == "(" and s[-1] == ")":
        depth = 0
        in_sq: str | None = None
        escaped = False
        matched_end = -1
        for idx, ch in enumerate(s):
            if in_sq is not None:
                if escaped:
                    escaped = False
                elif ch == "\\":
                    escaped = True
                elif ch == in_sq:
                    in_sq = None
                continue
            if ch in ('"', "'"):
                in_sq = ch
            elif ch == "(":
                depth += 1
            elif ch == ")":
                depth -= 1
                if depth == 0:
                    matched_end = idx
                    break
        if matched_end == len(s) - 1:
            s = s[1:-1].strip()
        else:
            break
    return s


def _split_cond_top_level(expr: str, kw: str) -> list[str]:
    """Split a Lua condition string on top-level keyword `kw` (`or` or `and`)."""
    s = _strip_outer_parens_balanced(expr)
    parts: list[str] = []
    depth_p = 0
    depth_b = 0
    depth_c = 0
    in_sq: str | None = None
    in_lstr = False
    in_comment = False
    escaped = False
    last = 0
    n = len(s)
    klen = len(kw)
    i = 0
    while i < n:
        ch = s[i]
        if in_comment:
            if ch == "\n":
                in_comment = False
            i += 1
            continue
        if in_lstr:
            if s.startswith("]]", i):
                in_lstr = False
                i += 2
                continue
            i += 1
            continue
        if in_sq is not None:
            if escaped:
                escaped = False
            elif ch == "\\":
                escaped = True
            elif ch == in_sq:
                in_sq = None
            i += 1
            continue
        if s.startswith("--", i):
            in_comment = True
            i += 2
            continue
        if s.startswith("[[", i):
            in_lstr = True
            i += 2
            continue
        if ch in ('"', "'"):
            in_sq = ch
            i += 1
            continue
        if ch == "(":
            depth_p += 1
        elif ch == ")" and depth_p > 0:
            depth_p -= 1
        elif ch == "[":
            depth_b += 1
        elif ch == "]" and depth_b > 0:
            depth_b -= 1
        elif ch == "{":
            depth_c += 1
        elif ch == "}" and depth_c > 0:
            depth_c -= 1
        elif depth_p == 0 and depth_b == 0 and depth_c == 0 and s.startswith(kw, i):
            prev_ok = i == 0 or (not s[i - 1].isalnum() and s[i - 1] not in ("_", "."))
            next_ok = i + klen == n or (not s[i + klen].isalnum() and s[i + klen] != "_")
            if prev_ok and next_ok:
                parts.append(s[last:i].strip())
                i += klen
                last = i
                continue
        i += 1
    parts.append(s[last:].strip())
    return parts


def _cond_implies_non_nil(expr: str, var_name: str) -> bool:
    """Return True iff truthiness of `expr` guarantees `var_name` is non-nil."""
    s = _strip_outer_parens_balanced(expr)
    if not s:
        return False
    or_parts = _split_cond_top_level(s, "or")
    if len(or_parts) > 1:
        return all(_cond_implies_non_nil(p, var_name) for p in or_parts)
    and_parts = _split_cond_top_level(s, "and")
    if len(and_parts) > 1:
        return any(_cond_implies_non_nil(p, var_name) for p in and_parts)
    atom = s.strip()
    if atom == var_name:
        return True
    esc = re.escape(var_name)
    if re.fullmatch(rf"{esc}\s*~=\s*nil|nil\s*~=\s*{esc}", atom):
        return True
    if re.fullmatch(rf"type\(\s*{esc}\s*\)\s*~=\s*['\"]nil['\"]|['\"]nil['\"]\s*~=\s*type\(\s*{esc}\s*\)", atom):
        return True
    m_eq = re.fullmatch(
        rf"type\(\s*{esc}\s*\)\s*==\s*(['\"])([A-Za-z_]+)\1|(['\"])([A-Za-z_]+)\3\s*==\s*type\(\s*{esc}\s*\)",
        atom,
    )
    if m_eq:
        lit = m_eq.group(2) or m_eq.group(4)
        return lit != "nil"
    return False


def _cond_handles_nil_by_exiting(expr: str, var_name: str) -> bool:
    """Return True iff `var_name == nil` guarantees `expr` evaluates truthy."""
    s = _strip_outer_parens_balanced(expr)
    if not s:
        return False
    or_parts = _split_cond_top_level(s, "or")
    if len(or_parts) > 1:
        return any(_cond_handles_nil_by_exiting(p, var_name) for p in or_parts)
    and_parts = _split_cond_top_level(s, "and")
    if len(and_parts) > 1:
        return all(_cond_handles_nil_by_exiting(p, var_name) for p in and_parts)
    atom = s.strip()
    esc = re.escape(var_name)
    if re.fullmatch(rf"not\s+{esc}", atom):
        return True
    if re.fullmatch(rf"{esc}\s*==\s*nil|nil\s*==\s*{esc}", atom):
        return True
    if re.fullmatch(rf"type\(\s*{esc}\s*\)\s*==\s*['\"]nil['\"]|['\"]nil['\"]\s*==\s*type\(\s*{esc}\s*\)", atom):
        return True
    m_neq = re.fullmatch(
        rf"type\(\s*{esc}\s*\)\s*~=\s*(['\"])([A-Za-z_]+)\1|(['\"])([A-Za-z_]+)\3\s*~=\s*type\(\s*{esc}\s*\)",
        atom,
    )
    if m_neq:
        lit = m_neq.group(2) or m_neq.group(4)
        return lit != "nil"
    return False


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
            if len(_split_top_level(p, "|")) > 1:
                walk(p)
                if has_open:
                    return
                continue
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
                is_exact, has_str, has_int, int_type, fields, opt_fields = _class_effective_fields(model, p)
                if not is_exact or has_str:
                    has_open = True
                    return
                if not fields and not has_int:
                    # Opaque zero-field native handles (e.g. mare.Token, mare.SandboxSnapshot)
                    # are valid handle alternatives without exposing Lua table shapes.
                    res.opaque_handles.add(p)
                    continue
                res.closed_records.append(
                    RecordShape(
                        fields=fields,
                        allow_int_index=has_int,
                        int_index_type=int_type,
                        optional_fields=opt_fields,
                        name=p,
                    )
                )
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
    res.is_closed = (not has_open) and bool(res.closed_records or res.opaque_handles)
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
        if fld.start <= table_node.start or fld.end >= table_node.end:
            continue
        if any(
            t.start <= fld.start and fld.end <= t.end and (t.start < fld.start or fld.end < t.end)
            for t in child_tables
        ):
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
    is_func: bool = True
    var_timeline: dict[str, list[tuple[int, str | None]]] = field(default_factory=dict)  # name -> [(offset, type_expr|None)]
    var_declared: dict[str, str] = field(default_factory=dict)  # uninitialized `---@type T; local x`
    for_vars: list[tuple[int, int, str, str]] = field(default_factory=list)  # (blk_start, blk_end, name, type_expr)
    local_funcs: dict[str, CallableSpec] = field(default_factory=dict)
    expected_returns: list[str] = field(default_factory=list)
    outer_writes: dict[tuple[int, str], tuple[ScopeEnv, str | None]] = field(default_factory=dict)


def _lookup_var_entry(scope: ScopeEnv, name: str, at_offset: int) -> tuple[ScopeEnv, int, str | None] | None:
    cur: ScopeEnv | None = scope
    while cur is not None:
        inner_for: tuple[int, int, str] | None = None
        for bs, be, vname, vtype in cur.for_vars:
            if vname == name and bs <= at_offset <= be:
                if inner_for is None or (be - bs) <= (inner_for[1] - inner_for[0]):
                    inner_for = (bs, be, vtype)
        if inner_for is not None:
            return cur, inner_for[0], inner_for[2]
        events = cur.var_timeline.get(name)
        if events:
            latest: tuple[int, str | None] | None = None
            for ev_off, ev_type in events:
                if ev_off <= at_offset:
                    latest = (ev_off, ev_type)
                else:
                    break
            if latest is not None:
                return cur, latest[0], latest[1]
        cur = cur.parent
    return None


def _lookup_var_type(scope: ScopeEnv, name: str, at_offset: int) -> str | None:
    hit = _lookup_var_entry(scope, name, at_offset)
    return hit[2] if hit is not None else None


def _lookup_declared_var_scope(scope: ScopeEnv, name: str) -> ScopeEnv:
    cur: ScopeEnv | None = scope
    while cur is not None:
        if name in cur.var_timeline or name in cur.var_declared:
            return cur
        cur = cur.parent
    return scope


def _lookup_local_func(scope: ScopeEnv, name: str) -> CallableSpec | None:
    cur: ScopeEnv | None = scope
    while cur is not None:
        if name in cur.local_funcs:
            return cur.local_funcs[name]
        cur = cur.parent
    return None


def _is_zero_field_opaque_handle(model: TypeModel, cname: str) -> bool:
    is_exact, has_str, has_int, _, fields, _ = _class_effective_fields(model, cname)
    return is_exact and not has_str and not has_int and not fields


def _record_fields_compatible(
    model: TypeModel,
    act_fields: dict[str, str],
    act_opts: set[str],
    act_has_int: bool,
    act_int_t: str | None,
    exp_fields: dict[str, str],
    exp_opts: set[str],
    exp_has_int: bool,
    exp_int_t: str | None,
    seen: set[tuple[str, str]],
) -> bool:
    if not set(act_fields.keys()).issubset(set(exp_fields.keys())):
        return False
    if act_has_int and not exp_has_int:
        return False
    if act_has_int and act_int_t and exp_int_t:
        if not _type_compatible(model, act_int_t, exp_int_t, seen):
            return False
    for k, act_vt in act_fields.items():
        _, act_nil = _strip_nil_alternatives(act_vt)
        eff_act = f"{act_vt}|nil" if (k in act_opts and not act_nil) else act_vt
        exp_vt = exp_fields[k]
        _, exp_nil = _strip_nil_alternatives(exp_vt)
        eff_exp = f"{exp_vt}|nil" if (k in exp_opts and not exp_nil) else exp_vt
        if not _type_compatible(model, eff_act, eff_exp, seen):
            return False
    return True


def _single_type_compatible(
    model: TypeModel, a: str, e: str, seen: set[tuple[str, str]]
) -> bool:
    a = _strip_outer_parens(a)
    e = _strip_outer_parens(e)
    if e == "any":
        return True
    if a in model.aliases:
        return _type_compatible(model, model.aliases[a], e, seen)
    if e in model.aliases:
        return _type_compatible(model, a, model.aliases[e], seen)
    if a == "any":
        return False
    if a == e:
        return True
    if e == "table":
        if a == "table" or a.startswith("table<") or a.endswith("[]") or (a.startswith("{") and a.endswith("}")):
            return True
        return a in model.classes and not _is_zero_field_opaque_handle(model, a)
    if e == "string":
        return a == "string" or (len(a) >= 2 and a[0] in ('"', "'") and a[-1] == a[0])
    if len(e) >= 2 and e[0] in ('"', "'") and e[-1] == e[0]:
        return len(a) >= 2 and a[0] in ('"', "'") and a[-1] == a[0] and a[1:-1] == e[1:-1]
    if e == "number":
        return a in ("number", "integer")
    if e == "integer":
        return a == "integer"
    if e == "boolean":
        return a in ("boolean", "true", "false")
    if e in ("true", "false"):
        return a == e
    if e == "function" or e.startswith("fun(") or e.startswith("async fun("):
        return a == "function" or a.startswith("fun(") or a.startswith("async fun(")

    e_arr = _extract_array_elem_type(e)
    if e_arr is not None:
        a_arr = _extract_array_elem_type(a)
        if a_arr is not None:
            return _type_compatible(model, a_arr, e_arr, seen)
        if a.startswith("{") and a.endswith("}"):
            rec_a = _parse_inline_record(a)
            if rec_a is not None and not rec_a.fields and rec_a.allow_int_index:
                return _type_compatible(model, rec_a.int_index_type or "any", e_arr, seen)
        return False

    e_kv = _extract_map_kv_types(e)
    if e_kv is not None:
        a_kv = _extract_map_kv_types(a)
        if a_kv is not None:
            return _type_compatible(model, a_kv[0], e_kv[0], seen) and _type_compatible(model, a_kv[1], e_kv[1], seen)
        if a.startswith("{") and a.endswith("}"):
            rec_a = _parse_inline_record(a)
            if rec_a is not None and not rec_a.allow_int_index:
                return all(_type_compatible(model, vt, e_kv[1], seen) for vt in rec_a.fields.values())
        return False

    if e in model.classes:
        if a in model.classes and (a == e or _is_subclass(model, a, e)):
            return True
        if a.startswith("{") and a.endswith("}"):
            e_exact, e_str, e_int, e_int_t, e_fields, e_opts = _class_effective_fields(model, e)
            if not e_exact or e_str or _is_zero_field_opaque_handle(model, e):
                return False
            rec_a = _parse_inline_record(a)
            if rec_a is None:
                return False
            return _record_fields_compatible(
                model,
                rec_a.fields,
                rec_a.optional_fields,
                rec_a.allow_int_index,
                rec_a.int_index_type,
                e_fields,
                e_opts,
                e_int,
                e_int_t,
                seen,
            )
        return False

    if e.startswith("{") and e.endswith("}"):
        rec_e = _parse_inline_record(e)
        if rec_e is None:
            return False
        if a in model.classes:
            _, a_str, a_int, a_int_t, a_fields, a_opts = _class_effective_fields(model, a)
            if a_str or _is_zero_field_opaque_handle(model, a):
                return False
            return _record_fields_compatible(
                model,
                a_fields,
                a_opts,
                a_int,
                a_int_t,
                rec_e.fields,
                rec_e.optional_fields,
                rec_e.allow_int_index,
                rec_e.int_index_type,
                seen,
            )
        if a.startswith("{") and a.endswith("}"):
            rec_a = _parse_inline_record(a)
            if rec_a is None:
                return False
            return _record_fields_compatible(
                model,
                rec_a.fields,
                rec_a.optional_fields,
                rec_a.allow_int_index,
                rec_a.int_index_type,
                rec_e.fields,
                rec_e.optional_fields,
                rec_e.allow_int_index,
                rec_e.int_index_type,
                seen,
            )
        return False

    return False


def _type_compatible(
    model: TypeModel, actual_expr: str, expected_expr: str, _seen: set[tuple[str, str]] | None = None
) -> bool:
    """Check whether provable `actual_expr` satisfies `expected_expr`."""
    pair = (actual_expr.strip(), expected_expr.strip())
    seen = _seen or set()
    if pair in seen:
        return True
    seen = seen | {pair}

    exp_clean = _strip_outer_parens(expected_expr)
    if exp_clean == "any":
        return True
    exp_non_nil, exp_allows_nil = _strip_nil_alternatives(exp_clean)
    act_non_nil, act_allows_nil = _strip_nil_alternatives(actual_expr)
    if act_allows_nil and not exp_allows_nil:
        return False
    if not act_non_nil:
        return exp_allows_nil
    if not exp_non_nil:
        return False

    exp_parts = [_strip_outer_parens(p) for p in _split_top_level(exp_non_nil, "|") if _strip_outer_parens(p)]
    act_parts = [_strip_outer_parens(p) for p in _split_top_level(act_non_nil, "|") if _strip_outer_parens(p)]
    if not act_parts or not exp_parts:
        return False
    for a in act_parts:
        if a in model.aliases:
            if not _type_compatible(model, model.aliases[a], expected_expr, seen):
                return False
            continue
        if not any(_single_type_compatible(model, a, e, seen) for e in exp_parts):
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


def _extract_workspace_module_exports(
    model: TypeModel, f_ast: FileAst, opaq: list[AstNode]
) -> tuple[str, dict[str, CallableSpec]] | None:
    """Extract exported `M.fn` / `M:fn` signatures from a `lua/<mod>.lua` file ending with `return M`."""
    parts = f_ast.path.parts
    if "lua" not in parts:
        return None
    lua_idx = len(parts) - 1 - parts[::-1].index("lua")
    rel_parts = list(parts[lua_idx + 1 :])
    if not rel_parts or not rel_parts[-1].endswith(".lua"):
        return None
    rel_parts[-1] = rel_parts[-1][:-4]
    if rel_parts[-1] == "init":
        rel_parts.pop()
    if not rel_parts:
        return None
    mod_name = ".".join(rel_parts)
    if mod_name in model.modules:
        return None

    dummy_violations: list[dict[str, Any]] = []
    root_scope, children_map = _build_scopes(model, f_ast, opaq, dummy_violations, set())
    top_rets = [
        r
        for r in f_ast.by_kind["return_statement"]
        if not any(b.start <= r.start and r.end <= b.end for b in f_ast.by_kind["block"])
    ]
    if not top_rets:
        return None
    last_ret = max(top_rets, key=lambda r: r.start)
    ret_span = _trim_span(f_ast.source_bytes, last_ret.start + len("return"), last_ret.end)
    if ret_span is None:
        return None
    rs0, re0 = _unwrap_parens_span(f_ast, ret_span[0], ret_span[1], opaq)
    fn_def = f_ast.span_map["function_definition"].get((rs0, re0))
    if fn_def is not None:
        fn_sc = next(
            (sc for sc in children_map.get(id(root_scope), []) if sc.start == fn_def.start and sc.end == fn_def.end),
            None,
        )
        if fn_sc is None or fn_sc.expected_returns:
            return None
        inner_children = [(c.start, c.end) for c in children_map.get(id(fn_sc), []) if c.is_func]
        fn_rets = [
            r
            for r in f_ast.by_kind["return_statement"]
            if fn_sc.start <= r.start
            and r.end <= fn_sc.end
            and not any(s <= r.start and r.end <= e for s, e in inner_children)
        ]
        if not fn_rets:
            return None
        last_fn_ret = max(fn_rets, key=lambda r: r.start)
        fn_ret_span = _trim_span(f_ast.source_bytes, last_fn_ret.start + len("return"), last_fn_ret.end)
        if fn_ret_span is None:
            return None
        frs, fre = _unwrap_parens_span(f_ast, fn_ret_span[0], fn_ret_span[1], opaq)
        tbl = f_ast.span_map["table_constructor"].get((frs, fre))
        if tbl is None:
            return None
        exports: dict[str, CallableSpec] = {}
        for fld in _direct_fields_of_table(f_ast, tbl):
            kkind, kname, vspan = _parse_field_key_value(f_ast, fld, opaq)
            if kkind == "named" and kname:
                vtxt = _slice_text(f_ast, vspan[0], vspan[1]).strip()
                if vtxt in fn_sc.local_funcs:
                    exports[kname] = fn_sc.local_funcs[vtxt]
        if not exports:
            return None
        model.workspace_factories[mod_name] = CallableSpec(returns=[f"__wsmod:{mod_name}"])
        return mod_name, exports

    ret_expr = _slice_text(f_ast, last_ret.start + len("return"), last_ret.end).strip()
    if not _IDENT_RE.match(ret_expr):
        return None
    prefix_dot = f"{ret_expr}."
    prefix_colon = f"{ret_expr}:"
    exports = {}
    for fname, spec in root_scope.local_funcs.items():
        if fname.startswith(prefix_dot):
            exports[fname[len(prefix_dot) :]] = spec
        elif fname.startswith(prefix_colon):
            exports[fname[len(prefix_colon) :]] = spec
    if not exports:
        return None
    return mod_name, exports


def _register_file_local_aliases(model: TypeModel, f_ast: FileAst) -> None:
    """Register `---@alias Name Expr` declarations present in `f_ast` when not already globally defined."""
    for cmt in f_ast.by_kind["comment"]:
        for raw_line in cmt.text.splitlines():
            m_alias = _ALIAS_LINE_RE.match(raw_line.strip())
            if m_alias:
                aname = m_alias.group(1)
                rhs = (m_alias.group(2) or "").strip()
                if aname not in model.aliases and rhs:
                    rhs_expr, _ = _scan_balanced_type(rhs)
                    if rhs_expr:
                        model.aliases[aname] = rhs_expr


def boundary_violations(workspace: Path) -> list[dict[str, Any]]:
    """Return excess-key literal and untyped-closed-arg violations in `workspace`."""
    model = parse_type_model(workspace / "types")
    files = scan_workspace_ast(workspace)
    violations: list[dict[str, Any]] = []
    opaq_by_path: dict[Path, list[AstNode]] = {}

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
        opaq_by_path[f_ast.path] = opaq
        exported = _extract_workspace_module_exports(model, f_ast, opaq)
        if exported is not None:
            mname, exports = exported
            model.workspace_modules[mname] = exports

    base_aliases = dict(model.aliases)
    for f_ast in files.values():
        model.aliases = dict(base_aliases)
        _register_file_local_aliases(model, f_ast)
        opaq = opaq_by_path[f_ast.path]
        checked_tables: set[tuple[int, int]] = set()
        root_scope = _build_scopes(model, f_ast, opaq, violations, checked_tables)
        _check_file_annotations(model, f_ast, opaq, root_scope, violations, checked_tables)
        _check_file_calls(model, f_ast, opaq, root_scope, violations, checked_tables)
    model.aliases = base_aliases

    violations.sort(key=lambda v: (str(v["file"]), v["line"], v["column"], v["code"], v["message"]))
    return violations


def _scope_for_offset(root: ScopeEnv, offset: int, children_map: dict[int, list[ScopeEnv]]) -> ScopeEnv:
    best = root
    for child in children_map.get(id(root), []):
        if child.start <= offset <= child.end:
            return _scope_for_offset(child, offset, children_map)
    return best


def _find_top_level_assign_eq(f_ast: FileAst, stmt: AstNode, opaq: list[AstNode]) -> int:
    raw = f_ast.source_bytes
    inner_opaq = sorted(
        (n.start, n.end)
        for n in opaq
        if stmt.start <= n.start and n.end <= stmt.end and (n.start > stmt.start or n.end < stmt.end)
    )
    i = stmt.start
    while i < stmt.end:
        hit = next((e for s, e in inner_opaq if s <= i < e), None)
        if hit is not None:
            i = hit
            continue
        if raw[i : i + 1] == b"=" and raw[i : i + 2] != b"==" and (i == stmt.start or raw[i - 1 : i] not in b"<>~="):
            return i
        i += 1
    return -1


def _instantiate_generics(
    model: TypeModel,
    f_ast: FileAst,
    opaq: list[AstNode],
    root: ScopeEnv,
    children_map: dict[int, list[ScopeEnv]],
    scope: ScopeEnv,
    cand: CallableSpec,
    arg_spans: list[tuple[int, int]],
    is_dot_call: bool,
    generics: list[str],
) -> list[str]:
    if not generics:
        return list(cand.returns)
    self_skip = 1 if (is_dot_call and cand.is_method) else 0
    actual_args = arg_spans[self_skip:]
    gset = set(generics)
    bindings: dict[str, str] = {}
    for idx, param in enumerate(cand.params):
        if idx >= len(actual_args):
            break
        ptype_nn, _ = _strip_nil_alternatives(param.type_expr)
        gname = ptype_nn if ptype_nn in gset else None
        is_arr = False
        if gname is None:
            elem = _extract_array_elem_type(ptype_nn)
            if elem and elem in gset:
                gname = elem
                is_arr = True
        if gname is None:
            continue
        inferred = _infer_expr_type(model, f_ast, opaq, root, children_map, scope, actual_args[idx][0], actual_args[idx][1])
        if inferred is None:
            continue
        if is_arr:
            inf_nn, _ = _strip_nil_alternatives(inferred)
            inf_elem = _extract_array_elem_type(inf_nn)
            if inf_elem:
                bindings[gname] = inf_elem
        else:
            bindings[gname] = inferred
    out: list[str] = []
    for ret in cand.returns:
        ret_stripped, ret_nil = _strip_nil_alternatives(ret)
        if ret_stripped in gset:
            if ret_stripped in bindings:
                b = bindings[ret_stripped]
                out.append(f"{b}|nil" if (ret_nil and not _strip_nil_alternatives(b)[1]) else b)
            else:
                out.append("any")
            continue
        elem = _extract_array_elem_type(ret_stripped)
        if elem and elem in gset:
            if elem in bindings:
                b = f"({bindings[elem]})[]"
                out.append(f"{b}|nil" if ret_nil else b)
            else:
                out.append("any")
            continue
        out.append(ret)
    return out


def _call_return_types(
    model: TypeModel,
    f_ast: FileAst,
    opaq: list[AstNode],
    root: ScopeEnv,
    children_map: dict[int, list[ScopeEnv]],
    scope: ScopeEnv,
    call_node: AstNode,
) -> list[str]:
    args_node = f_ast.args_by_end.get(call_node.end)
    if args_node is None or args_node.start <= call_node.start:
        return []
    callee = _slice_text(f_ast, call_node.start, args_node.start).strip()
    if callee in ("pcall", "xpcall") and args_node.text.startswith("("):
        a_spans = _split_top_level_span(f_ast, args_node.start + 1, args_node.end - 1, opaq)
        if a_spans:
            tgt_spec, is_dot = _resolve_target_from_expr(
                model, f_ast, opaq, root, children_map, scope, a_spans[0][0], a_spans[0][1]
            )
            if tgt_spec is not None:
                fn_off = 1 if callee == "pcall" else 2
                fwd = a_spans[fn_off:]
                matched = _select_matching_overload(model, f_ast, opaq, root, children_map, scope, fwd, tgt_spec, is_dot) or tgt_spec
                rets = _instantiate_generics(
                    model, f_ast, opaq, root, children_map, scope, matched, fwd, is_dot, tgt_spec.generics
                )
                return ["boolean"] + rets
        return []
    spec, is_dot_call = _resolve_call_target(model, f_ast, opaq, root, children_map, scope, call_node)
    if spec is None:
        # Fallback for `ctx:get("service_name")`
        if callee.endswith(":get") and args_node.text.startswith("("):
            arg_spans = _split_top_level_span(f_ast, args_node.start + 1, args_node.end - 1, opaq)
            if len(arg_spans) == 1:
                svc_name = _is_string_literal(_slice_text(f_ast, arg_spans[0][0], arg_spans[0][1]))
                if svc_name and svc_name in model.service_types:
                    return [f"{model.service_types[svc_name]}?"]
        return []
    arg_spans = _extract_call_arg_spans(f_ast, args_node, opaq)
    if arg_spans is None:
        return list(spec.returns)
    matched = _select_matching_overload(model, f_ast, opaq, root, children_map, scope, arg_spans, spec, is_dot_call) or spec
    return _instantiate_generics(model, f_ast, opaq, root, children_map, scope, matched, arg_spans, is_dot_call, spec.generics)


def _extract_call_arg_spans(
    f_ast: FileAst, args_node: AstNode, opaq: list[AstNode]
) -> list[tuple[int, int]] | None:
    if args_node.text.startswith("{") or args_node.text.startswith(('"', "'", "[[")):
        return [(args_node.start, args_node.end)]
    if args_node.text.startswith("("):
        return _split_top_level_span(f_ast, args_node.start + 1, args_node.end - 1, opaq)
    return None


def _extract_fun_specs_from_type(model: TypeModel, type_expr: str) -> list[CallableSpec]:
    non_nil, _ = _strip_nil_alternatives(type_expr)
    out: list[CallableSpec] = []
    seen: set[str] = set()
    for alt in _flatten_union_parts(non_nil):
        a = _strip_outer_parens(alt)
        if a in model.aliases and a not in seen:
            seen.add(a)
            out.extend(_extract_fun_specs_from_type(model, model.aliases[a]))
            continue
        fspec = _parse_fun_signature(a)
        if fspec is not None:
            out.append(fspec)
    return out


def _collect_record_fields_for_seeding(model: TypeModel, type_expr: str) -> dict[str, str]:
    non_nil, _ = _strip_nil_alternatives(type_expr)
    fields: dict[str, str] = {}
    seen: set[str] = set()
    for alt in _flatten_union_parts(non_nil):
        a = _strip_outer_parens(alt)
        if a in model.aliases and a not in seen:
            seen.add(a)
            fields.update(_collect_record_fields_for_seeding(model, model.aliases[a]))
            continue
        if a in model.classes:
            _, _, _, _, cfields, _ = _class_effective_fields(model, a)
            fields.update(cfields)
        elif a.startswith("{") and a.endswith("}"):
            rec = _parse_inline_record(a)
            if rec is not None:
                fields.update(rec.fields)
    return fields


def _seed_callback_expr(
    model: TypeModel,
    f_ast: FileAst,
    opaq: list[AstNode],
    scope_by_span: dict[tuple[int, int], ScopeEnv],
    fn_param_names: dict[int, list[str]],
    fn_explicit_params: dict[int, set[str]],
    arg_start: int,
    arg_end: int,
    expected_expr: str,
) -> None:
    a_s, a_e = _unwrap_parens_span(f_ast, arg_start, arg_end, opaq)
    fn_sc = scope_by_span.get((a_s, a_e))
    if fn_sc is not None:
        fun_specs = _extract_fun_specs_from_type(model, expected_expr)
        if len(fun_specs) == 1:
            fspec = fun_specs[0]
            explicit = fn_explicit_params.get(id(fn_sc), set())
            for idx, pname in enumerate(fn_param_names.get(id(fn_sc), [])):
                if idx < len(fspec.params) and pname not in explicit and pname not in fn_sc.var_timeline:
                    ptype = fspec.params[idx].type_expr
                    _, has_nil = _strip_nil_alternatives(ptype)
                    var_t = f"{ptype}|nil" if (fspec.params[idx].optional and not has_nil) else ptype
                    fn_sc.var_timeline.setdefault(pname, []).append((fn_sc.start, var_t))
        return
    tbl = _node_by_span(f_ast.by_kind["table_constructor"], a_s, a_e)
    if tbl is not None:
        fields_map = _collect_record_fields_for_seeding(model, expected_expr)
        if not fields_map:
            return
        for fld in _direct_fields_of_table(f_ast, tbl):
            key_kind, key_name, val_span = _parse_field_key_value(f_ast, fld, opaq)
            if key_kind == "named" and key_name in fields_map:
                _seed_callback_expr(
                    model,
                    f_ast,
                    opaq,
                    scope_by_span,
                    fn_param_names,
                    fn_explicit_params,
                    val_span[0],
                    val_span[1],
                    fields_map[key_name],
                )


def _record_var_write(cur_sc: ScopeEnv, target_sc: ScopeEnv, vname: str, offset: int, val_type: str | None) -> None:
    cur_sc.var_timeline.setdefault(vname, []).append((offset, val_type))
    if target_sc is not cur_sc:
        cur_sc.outer_writes[(id(target_sc), vname)] = (target_sc, val_type)


def _join_branch_types(types: list[str | None]) -> str | None:
    if not types or any(t is None for t in types):
        return None
    parts: list[str] = []
    seen: set[str] = set()
    for t in types:
        assert t is not None
        for p in _flatten_union_parts(t):
            p = _strip_outer_parens(p)
            if p and p not in seen:
                seen.add(p)
                parts.append(p)
    return " | ".join(parts) if parts else None


def _block_always_exits(
    f_ast: FileAst, blk_start: int, blk_end: int, *, allow_break: bool = False
) -> bool:
    """Return True iff `[blk_start, blk_end)` directly executes an unconditional exit (`return`/`error`/`fail` or `break`)."""
    inner_spans = sorted(
        (n.start, n.end)
        for n in (
            f_ast.by_kind["block"]
            + f_ast.by_kind["function_definition"]
            + f_ast.by_kind["function_declaration"]
            + f_ast.by_kind["comment"]
            + f_ast.by_kind["string"]
        )
        if blk_start < n.start and n.end <= blk_end
    )

    def in_inner(s: int, e: int) -> bool:
        return any(is_s <= s and e <= ie_e for is_s, ie_e in inner_spans)

    for ret in f_ast.by_kind["return_statement"]:
        if blk_start <= ret.start and ret.end <= blk_end and not in_inner(ret.start, ret.end):
            return True

    expr_wrappers = [
        w
        for w in (
            f_ast.by_kind["binary_expression"]
            + f_ast.by_kind["variable_declaration"]
            + f_ast.by_kind["assignment_statement"]
            + f_ast.by_kind["arguments"]
            + f_ast.by_kind["table_constructor"]
        )
        if blk_start <= w.start and w.end <= blk_end
    ]
    for call in f_ast.by_kind["function_call"]:
        if not (blk_start <= call.start and call.end <= blk_end) or in_inner(call.start, call.end):
            continue
        if any(w.start <= call.start and call.end <= w.end for w in expr_wrappers):
            continue
        args_node = f_ast.args_by_end.get(call.end)
        if args_node is None or args_node.start <= call.start:
            continue
        callee = _slice_text(f_ast, call.start, args_node.start).strip()
        if callee == "error" or re.fullmatch(r"(?:[A-Za-z_][A-Za-z0-9_]*[.:])?fail", callee):
            return True

    if allow_break:
        parts: list[str] = []
        pos = blk_start
        for s, e in inner_spans:
            if e <= blk_start:
                continue
            if s >= blk_end:
                break
            if pos < s:
                parts.append(f_ast.source_bytes[pos:s].decode("utf-8", errors="replace"))
            pos = max(pos, e)
        if pos < blk_end:
            parts.append(f_ast.source_bytes[pos:blk_end].decode("utf-8", errors="replace"))
        if re.search(r"\bbreak\b", "\n".join(parts)):
            return True

    return False


def _direct_if_branch_flags(f_ast: FileAst, if_node: AstNode) -> tuple[bool, bool]:
    """Return `(has_direct_else, has_direct_elseif)` owned immediately by `if_node`."""
    has_else = False
    has_elseif = False
    for alt in f_ast.by_kind["else_statement"] + f_ast.by_kind["elseif_statement"]:
        if not (if_node.start < alt.start and alt.end <= if_node.end):
            continue
        parent_if = max(
            (ifs for ifs in f_ast.by_kind["if_statement"] if ifs.start < alt.start and alt.end <= ifs.end),
            key=lambda ifs: ifs.start,
            default=None,
        )
        if parent_if is not None and parent_if.start == if_node.start and parent_if.end == if_node.end:
            if alt.kind == "else_statement":
                has_else = True
            else:
                has_elseif = True
    return has_else, has_elseif


def _type_allows_table_literal(model: TypeModel, type_expr: str) -> bool:
    non_nil, _ = _strip_nil_alternatives(type_expr)
    if not non_nil:
        return False
    seen: set[str] = set()
    queue = list(_flatten_union_parts(non_nil))
    while queue:
        alt = _strip_outer_parens(queue.pop(0)).rstrip("?")
        if not alt:
            continue
        if alt in model.aliases:
            if alt in seen:
                continue
            seen.add(alt)
            queue.extend(_flatten_union_parts(model.aliases[alt]))
            continue
        if alt in ("table", "any"):
            return True
        if _extract_array_elem_type(alt) is not None or _extract_map_kv_types(alt) is not None:
            return True
        if alt in model.classes and not _is_zero_field_opaque_handle(model, alt):
            return True
        if alt.startswith("{") and alt.endswith("}"):
            return True
    return False


def _check_member_mutation(
    model: TypeModel,
    f_ast: FileAst,
    opaq: list[AstNode],
    root: ScopeEnv,
    children_map: dict[int, list[ScopeEnv]],
    sc: ScopeEnv,
    base_span: tuple[int, int] | None,
    key_kind: str,
    key_name: str,
    key_type: str | None,
    rhs_span: tuple[int, int] | None,
    rhs_inferred: str | None,
    err_node: AstNode,
    violations: list[dict[str, Any]],
    checked_tables: set[tuple[int, int]],
) -> None:
    if base_span is None:
        return
    base_type = _infer_expr_type(model, f_ast, opaq, root, children_map, sc, base_span[0], base_span[1])
    if not base_type or not _type_requires_check(model, base_type):
        return
    non_nil, _ = _strip_nil_alternatives(base_type)
    if not non_nil:
        return
    shape = resolve_closed_shape(model, non_nil)

    arr_elems: list[str] = []
    map_kvs: list[tuple[str, str]] = []
    seen_al: set[str] = set()
    queue = list(_flatten_union_parts(non_nil))
    while queue:
        alt = _strip_outer_parens(queue.pop(0)).rstrip("?")
        if not alt:
            continue
        if alt in model.aliases:
            if alt in seen_al:
                continue
            seen_al.add(alt)
            queue.extend(_flatten_union_parts(model.aliases[alt]))
            continue
        arr_e = _extract_array_elem_type(alt)
        if arr_e is not None:
            arr_elems.append(arr_e)
            continue
        kv = _extract_map_kv_types(alt)
        if kv is not None:
            map_kvs.append(kv)

    def is_nil_rhs() -> bool:
        if rhs_span is not None:
            rs, re_off = _unwrap_parens_span(f_ast, rhs_span[0], rhs_span[1], opaq)
            return _slice_text(f_ast, rs, re_off).strip() == "nil"
        return rhs_inferred == "nil"

    def check_rhs_against(expected_t: str, ctx_label: str) -> None:
        if _type_requires_check(model, expected_t):
            if rhs_span is not None:
                _check_value_against_type(
                    model, f_ast, opaq, root, children_map, sc, rhs_span[0], rhs_span[1], expected_t, ctx_label, violations, checked_tables
                )
            elif rhs_inferred is None or not _type_compatible(model, rhs_inferred, expected_t):
                detail = f"inferred `{rhs_inferred}`" if rhs_inferred is not None else "no provable type"
                violations.append(
                    {
                        "file": f_ast.path,
                        "line": err_node.line,
                        "column": err_node.column,
                        "code": "untyped-boundary-arg",
                        "message": f"cannot prove assignment matches {ctx_label} ({detail})",
                    }
                )
            return
        if _strip_outer_parens(expected_t) == "any":
            return
        if rhs_span is not None:
            rs, re_off = _unwrap_parens_span(f_ast, rhs_span[0], rhs_span[1], opaq)
            tbl = f_ast.span_map["table_constructor"].get((rs, re_off))
            if tbl is not None and not _type_allows_table_literal(model, expected_t):
                violations.append(
                    {
                        "file": f_ast.path,
                        "line": tbl.line,
                        "column": tbl.column,
                        "code": "untyped-boundary-arg",
                        "message": f"cannot assign table literal to `{expected_t}` {ctx_label}",
                    }
                )
                return
            inf = _infer_expr_type(model, f_ast, opaq, root, children_map, sc, rs, re_off)
            if inf == "any" or (inf is not None and not _type_compatible(model, inf, expected_t)):
                violations.append(
                    {
                        "file": f_ast.path,
                        "line": err_node.line,
                        "column": err_node.column,
                        "code": "untyped-boundary-arg",
                        "message": f"cannot prove `{_slice_text(f_ast, rs, re_off).strip()}` matches {ctx_label} (inferred `{inf}`)",
                    }
                )
        elif rhs_inferred == "any" or (rhs_inferred is not None and not _type_compatible(model, rhs_inferred, expected_t)):
            violations.append(
                {
                    "file": f_ast.path,
                    "line": err_node.line,
                    "column": err_node.column,
                    "code": "untyped-boundary-arg",
                    "message": f"cannot prove assignment matches {ctx_label} (inferred `{rhs_inferred}`)",
                }
            )

    if shape.opaque_handles and not shape.closed_records and not arr_elems and not map_kvs:
        handles = "|".join(sorted(shape.opaque_handles))
        violations.append(
            {
                "file": f_ast.path,
                "line": err_node.line,
                "column": err_node.column,
                "code": "excess-field",
                "message": f"cannot mutate `{key_name}` on opaque handle `{handles}`",
            }
        )
        return

    if key_kind == "named":
        if shape.is_closed and shape.closed_records:
            eff_opts: list[str] = []
            for rec in shape.closed_records:
                if key_name in rec.fields:
                    ftype = rec.fields[key_name]
                    eff = (
                        f"{ftype}|nil"
                        if (key_name in rec.optional_fields and not _strip_nil_alternatives(ftype)[1])
                        else ftype
                    )
                    eff_opts.append(eff)
            if not eff_opts:
                violations.append(
                    {
                        "file": f_ast.path,
                        "line": err_node.line,
                        "column": err_node.column,
                        "code": "excess-field",
                        "message": f"unknown field `{key_name}` on closed `{non_nil}`",
                    }
                )
                return
            combined = " | ".join(eff_opts)
            check_rhs_against(combined, f"field `{key_name}` ({combined}) of `{non_nil}`")
            return
        if map_kvs:
            val_types = [v for k, v in map_kvs if _type_compatible(model, "string", k)]
            if not val_types:
                violations.append(
                    {
                        "file": f_ast.path,
                        "line": err_node.line,
                        "column": err_node.column,
                        "code": "excess-field",
                        "message": f"string key `{key_name}` is not allowed on `{non_nil}`",
                    }
                )
                return
            combined = " | ".join(val_types)
            if is_nil_rhs():
                return
            check_rhs_against(combined, f"map value ({combined}) of `{non_nil}`")
            return
        if arr_elems and not map_kvs and not shape.closed_records:
            violations.append(
                {
                    "file": f_ast.path,
                    "line": err_node.line,
                    "column": err_node.column,
                    "code": "excess-field",
                    "message": f"named field `{key_name}` is not allowed on closed array `{non_nil}`",
                }
            )
            return
        return

    if key_kind == "int":
        exp_vals: list[str] = []
        if arr_elems:
            exp_vals.extend(arr_elems)
        if map_kvs:
            exp_vals.extend(v for k, v in map_kvs if _type_compatible(model, "integer", k))
        if shape.closed_records:
            int_recs = [r for r in shape.closed_records if r.allow_int_index]
            if not int_recs and not arr_elems and not map_kvs:
                violations.append(
                    {
                        "file": f_ast.path,
                        "line": err_node.line,
                        "column": err_node.column,
                        "code": "excess-field",
                        "message": f"indexed key `[{key_name}]` is not allowed on closed `{non_nil}`",
                    }
                )
                return
            for r in int_recs:
                if r.int_index_type:
                    exp_vals.append(r.int_index_type)
        if exp_vals:
            if is_nil_rhs() and not shape.closed_records:
                return
            combined = " | ".join(exp_vals)
            check_rhs_against(combined, f"indexed element ({combined}) of `{non_nil}`")
        return

    # `key_kind == "dynamic"`
    if shape.is_closed and shape.closed_records and not arr_elems and not map_kvs:
        int_recs = [r for r in shape.closed_records if r.allow_int_index]
        if int_recs and key_type is not None and _type_compatible(model, key_type, "integer"):
            int_vals = [r.int_index_type for r in int_recs if r.int_index_type]
            if int_vals:
                combined = " | ".join(int_vals)
                check_rhs_against(combined, f"indexed element ({combined}) of `{non_nil}`")
            return
        violations.append(
            {
                "file": f_ast.path,
                "line": err_node.line,
                "column": err_node.column,
                "code": "excess-field",
                "message": f"dynamic key write `[{key_name}]` is not allowed on closed `{non_nil}`",
            }
        )
        return
    if arr_elems and not map_kvs:
        if key_type is None or not _type_compatible(model, key_type, "integer"):
            violations.append(
                {
                    "file": f_ast.path,
                    "line": err_node.line,
                    "column": err_node.column,
                    "code": "excess-field",
                    "message": f"dynamic key `[{key_name}]` is not provably `integer` on `{non_nil}`",
                }
            )
            return
        combined = " | ".join(arr_elems)
        if is_nil_rhs():
            return
        check_rhs_against(combined, f"array element ({combined}) of `{non_nil}`")
        return
    if map_kvs:
        matching_vals: list[str] = []
        for k_t, v_t in map_kvs:
            if key_type is not None and _type_compatible(model, key_type, k_t):
                matching_vals.append(v_t)
        if not matching_vals:
            detail = f"inferred `{key_type}`" if key_type is not None else "no provable type"
            violations.append(
                {
                    "file": f_ast.path,
                    "line": err_node.line,
                    "column": err_node.column,
                    "code": "untyped-boundary-arg",
                    "message": f"cannot prove dynamic key `{key_name}` matches `{non_nil}` ({detail})",
                }
            )
            return
        combined = " | ".join(matching_vals)
        if is_nil_rhs():
            return
        check_rhs_against(combined, f"map value ({combined}) of `{non_nil}`")


def _check_lhs_mutation(
    model: TypeModel,
    f_ast: FileAst,
    opaq: list[AstNode],
    root: ScopeEnv,
    children_map: dict[int, list[ScopeEnv]],
    sc: ScopeEnv,
    lhs_start: int,
    lhs_end: int,
    rhs_span: tuple[int, int] | None,
    rhs_inferred: str | None,
    violations: list[dict[str, Any]],
    checked_tables: set[tuple[int, int]],
) -> None:
    l_s, l_e = _unwrap_parens_span(f_ast, lhs_start, lhs_end, opaq)
    dot_node = f_ast.span_map["dot_index_expression"].get((l_s, l_e))
    if dot_node is not None:
        l_txt = _slice_text(f_ast, l_s, l_e)
        last_dot = l_txt.rfind(".")
        if last_dot > 0:
            base_span = _trim_span(f_ast.source_bytes, l_s, l_s + last_dot)
            fld_name = l_txt[last_dot + 1 :].strip()
            if _IDENT_RE.match(fld_name):
                _check_member_mutation(
                    model, f_ast, opaq, root, children_map, sc, base_span, "named", fld_name, None, rhs_span, rhs_inferred, dot_node, violations, checked_tables
                )
        return

    brk_node = f_ast.span_map["bracket_index_expression"].get((l_s, l_e))
    if brk_node is not None and f_ast.source_bytes[l_e - 1 : l_e] == b"]":
        raw = f_ast.source_bytes
        str_opaq = [(n.start, n.end) for n in f_ast.by_kind["string"] if l_s <= n.start and n.end <= l_e]
        depth = 0
        open_br = -1
        pos = l_e - 1
        while pos >= l_s:
            hit_s = next((s for s, e in str_opaq if s <= pos < e), None)
            if hit_s is not None:
                pos = hit_s - 1
                continue
            ch = raw[pos : pos + 1]
            if ch == b"]":
                depth += 1
            elif ch == b"[":
                depth -= 1
                if depth == 0:
                    open_br = pos
                    break
            pos -= 1
        if open_br > l_s:
            base_span = _trim_span(raw, l_s, open_br)
            key_span = _trim_span(raw, open_br + 1, l_e - 1)
            if key_span is not None:
                key_txt = _slice_text(f_ast, key_span[0], key_span[1]).strip()
                str_lit = _is_string_literal(key_txt)
                if str_lit is not None:
                    _check_member_mutation(
                        model, f_ast, opaq, root, children_map, sc, base_span, "named", str_lit, "string", rhs_span, rhs_inferred, brk_node, violations, checked_tables
                    )
                elif _INT_LITERAL_RE.match(key_txt):
                    _check_member_mutation(
                        model, f_ast, opaq, root, children_map, sc, base_span, "int", key_txt, "integer", rhs_span, rhs_inferred, brk_node, violations, checked_tables
                    )
                else:
                    kt = _infer_expr_type(model, f_ast, opaq, root, children_map, sc, key_span[0], key_span[1])
                    _check_member_mutation(
                        model, f_ast, opaq, root, children_map, sc, base_span, "dynamic", key_txt, kt, rhs_span, rhs_inferred, brk_node, violations, checked_tables
                    )


def _build_scopes(
    model: TypeModel,
    f_ast: FileAst,
    opaq: list[AstNode],
    violations: list[dict[str, Any]],
    checked_tables: set[tuple[int, int]],
) -> tuple[ScopeEnv, dict[int, list[ScopeEnv]]]:
    root = ScopeEnv(start=0, end=len(f_ast.source_bytes), parent=None)
    func_nodes = sorted(
        f_ast.by_kind["function_declaration"] + f_ast.by_kind["function_definition"],
        key=lambda n: (n.start, -(n.end - n.start)),
    )
    children_map: dict[int, list[ScopeEnv]] = {}
    all_scopes: list[ScopeEnv] = [root]
    scope_by_span: dict[tuple[int, int], ScopeEnv] = {}
    fn_param_names: dict[int, list[str]] = {}
    fn_explicit_params: dict[int, set[str]] = {}

    # Map function_definition spans to enclosing `local f = function(...)` / `M.f = function(...)` statements.
    assign_by_fn_span: dict[tuple[int, int], tuple[AstNode, str]] = {}
    for stmt in f_ast.by_kind["variable_declaration"] + f_ast.by_kind["assignment_statement"]:
        eq_idx = _find_top_level_assign_eq(f_ast, stmt, opaq)
        if eq_idx < 0:
            continue
        lhs_raw = _slice_text(f_ast, stmt.start, eq_idx).strip()
        if lhs_raw.startswith("local "):
            lhs_raw = lhs_raw[len("local ") :].strip()
        if not _DOTTED_RE.match(lhs_raw):
            continue
        rhs_spans = _split_top_level_span(f_ast, eq_idx + 1, stmt.end, opaq)
        if len(rhs_spans) == 1:
            r_s, r_e = _unwrap_parens_span(f_ast, rhs_spans[0][0], rhs_spans[0][1], opaq)
            fn_def = f_ast.span_map["function_definition"].get((r_s, r_e))
            if fn_def is not None:
                assign_by_fn_span[(fn_def.start, fn_def.end)] = (stmt, lhs_raw)

    # Create block scopes for control-flow constructs (`do`, `while`, `for`, `repeat`, `if`/`elseif`/`else`)
    # so `local` shadows, conditional `@cast`, and assignments do not leak past `end`.
    ctrl_containers = (
        func_nodes
        + f_ast.by_kind["do_statement"]
        + f_ast.by_kind["while_statement"]
        + f_ast.by_kind["for_statement"]
        + f_ast.by_kind["repeat_statement"]
        + f_ast.by_kind["if_statement"]
        + f_ast.by_kind["elseif_statement"]
        + f_ast.by_kind["else_statement"]
    )
    stmt_branches: dict[int, list[ScopeEnv]] = {}
    pending_scopes: list[tuple[int, int, bool, AstNode | None, ScopeEnv]] = []
    fn_scopes_list: list[tuple[AstNode, ScopeEnv]] = []

    for fn in func_nodes:
        sc = ScopeEnv(start=fn.start, end=fn.end, parent=None, is_func=True)
        pending_scopes.append((fn.start, fn.end, True, fn, sc))
        fn_scopes_list.append((fn, sc))
        scope_by_span[(fn.start, fn.end)] = sc

    for b in f_ast.by_kind["block"]:
        owner = max(
            (c for c in ctrl_containers if c.start < b.start and b.end <= c.end),
            key=lambda c: (c.start, -(c.end - c.start)),
            default=None,
        )
        if owner is None or owner.kind in ("function_declaration", "function_definition"):
            continue
        blk_end = owner.end if owner.kind == "repeat_statement" else b.end
        blk_sc = ScopeEnv(start=b.start, end=blk_end, parent=None, is_func=False)
        pending_scopes.append((blk_sc.start, blk_sc.end, False, None, blk_sc))
        if owner.kind in ("elseif_statement", "else_statement"):
            parent_if = max(
                (ifs for ifs in f_ast.by_kind["if_statement"] if ifs.start < owner.start and owner.end <= ifs.end),
                key=lambda ifs: ifs.start,
                default=None,
            )
            if parent_if is not None:
                stmt_branches.setdefault(id(parent_if), []).append(blk_sc)
        else:
            stmt_branches.setdefault(id(owner), []).append(blk_sc)

    for b_list in stmt_branches.values():
        b_list.sort(key=lambda s: s.start)

    pending_scopes.sort(key=lambda item: (item[0], -(item[1] - item[0]), 0 if item[2] else 1))
    for sc_start, sc_end, _, _, sc in pending_scopes:
        parent = root
        for cand in all_scopes:
            if cand.start <= sc_start and sc_end <= cand.end and (cand.end - cand.start) <= (parent.end - parent.start):
                parent = cand
        sc.parent = parent
        if not sc.is_func:
            sc.expected_returns = list(parent.expected_returns)
        children_map.setdefault(id(parent), []).append(sc)
        all_scopes.append(sc)

    for fn, scope in fn_scopes_list:
        parent = scope.parent or root
        stmt_bind = assign_by_fn_span.get((fn.start, fn.end))
        anns = _preceding_annotations(f_ast, fn.start)
        if stmt_bind is not None:
            stmt_anns = _preceding_annotations(f_ast, stmt_bind[0].start)
            if stmt_anns:
                anns = stmt_anns + anns

        param_by_name: dict[str, ParamSpec] = {}
        ordered_ann_params: list[ParamSpec] = []
        returns: list[str] = []
        overloads: list[CallableSpec] = []
        generics: list[str] = []
        ann_vararg = False
        has_plugin_def = any(_TYPE_LINE_RE.match(a) and "mare.PluginDef" in a for a in anns)
        explicit_pnames: set[str] = set()
        for a in anns:
            if a.startswith("---@overload "):
                ov = _parse_fun_signature(a[len("---@overload ") :].strip())
                if ov is not None:
                    overloads.append(ov)
                continue
            m_gen = _GENERIC_LINE_RE.match(a)
            if m_gen:
                for g in m_gen.group(1).split(","):
                    gname = g.split(":", 1)[0].strip()
                    if _IDENT_RE.match(gname):
                        generics.append(gname)
                continue
            mp = _PARAM_LINE_RE.match(a)
            if mp:
                pname = mp.group(1)
                if pname == "...":
                    ann_vararg = True
                    continue
                explicit_pnames.add(pname)
                opt = a[len("---@param ") :].lstrip().startswith(f"{pname}?")
                ptype, _ = _scan_balanced_type(mp.group(2))
                _, ptype_nil = _strip_nil_alternatives(ptype)
                is_opt = opt or ptype_nil
                var_t = f"{ptype}|nil" if (opt and not ptype_nil) else ptype
                scope.var_timeline.setdefault(pname, []).append((fn.start, var_t))
                ps = ParamSpec(name=pname, type_expr=ptype, optional=is_opt)
                param_by_name[pname] = ps
                ordered_ann_params.append(ps)
            mr = _RETURN_LINE_RE.match(a)
            if mr:
                rexpr, _ = _scan_balanced_type(mr.group(1), allow_comma=True)
                for part in _split_top_level(rexpr, ","):
                    returns.append(part)

        m_sig = re.match(r"^(?:local\s+)?function(?:\s+[A-Za-z_][A-Za-z0-9_.:]*)?\s*\(([^)]*)\)", fn.text.strip())
        sig_vararg = False
        if m_sig:
            sig_names = [p.strip() for p in m_sig.group(1).split(",") if p.strip()]
            sig_vararg = "..." in sig_names
            clean_sig = [pname for pname in sig_names if pname != "..."]
            params = [param_by_name.get(pname, ParamSpec(name=pname, type_expr="any")) for pname in clean_sig]
            fn_param_names[id(scope)] = clean_sig
        else:
            params = ordered_ann_params
            fn_param_names[id(scope)] = [p.name for p in ordered_ann_params]
        fn_explicit_params[id(scope)] = explicit_pnames

        # Contextual `apply(ctx, cfg)` ONLY when `fn` is directly the `apply` field of a `PluginDef` table literal.
        m_apply = re.match(r"^function\s*\(\s*([A-Za-z_][A-Za-z0-9_]*)", fn.text.strip())
        if m_apply and m_apply.group(1) == "ctx":
            parent_tbls = [t for t in f_ast.by_kind["table_constructor"] if t.start < fn.start and fn.end < t.end]
            parent_tbl = max(parent_tbls, key=lambda t: t.start) if parent_tbls else None
            if parent_tbl is not None:
                is_apply_field = False
                tbl_fields: set[str] = set()
                for fld in _direct_fields_of_table(f_ast, parent_tbl):
                    k_kind, k_name, v_span = _parse_field_key_value(f_ast, fld, opaq)
                    if k_kind == "named" and k_name:
                        tbl_fields.add(k_name)
                        if k_name == "apply":
                            uv_s, uv_e = _unwrap_parens_span(f_ast, v_span[0], v_span[1], opaq)
                            if (uv_s, uv_e) == (fn.start, fn.end):
                                is_apply_field = True
                if is_apply_field:
                    p_anns = _preceding_annotations(f_ast, parent_tbl.start)
                    is_plugin_tbl = (
                        has_plugin_def
                        or any("mare.PluginDef" in a for a in p_anns)
                        or ("name" in tbl_fields and "apply" in tbl_fields)
                    )
                    if is_plugin_tbl:
                        scope.var_timeline.setdefault("ctx", []).append((fn.start, "mare.Ctx"))
        scope.expected_returns = returns
        # Propagate `expected_returns` to nested block scopes under this function.
        blk_queue = [c for c in children_map.get(id(scope), []) if not c.is_func]
        while blk_queue:
            bsc = blk_queue.pop(0)
            bsc.expected_returns = list(returns)
            blk_queue.extend(c for c in children_map.get(id(bsc), []) if not c.is_func)

        fn_spec = CallableSpec(
            params=params,
            returns=returns,
            is_method=False,
            overloads=overloads,
            has_vararg=ann_vararg or sig_vararg,
            generics=generics,
        )
        mf = _FUNC_DECL_RE.match(fn.text.strip())
        if mf:
            fname = mf.group(1)
            fn_spec.is_method = ":" in fname
            host = parent
            if "." in fname or ":" in fname:
                while host.parent is not None and not host.is_func:
                    host = host.parent
            host.local_funcs[fname] = fn_spec
        elif stmt_bind is not None:
            _, lhs_fn_name = stmt_bind
            host = parent
            if "." in lhs_fn_name or ":" in lhs_fn_name:
                while host.parent is not None and not host.is_func:
                    host = host.parent
            host.local_funcs[lhs_fn_name] = fn_spec

    # Index chronological events per lexical scope (statements + control blocks + child closures).
    events_by_scope: dict[int, list[tuple[int, int, str, Any]]] = {}
    for stmt in f_ast.by_kind["variable_declaration"]:
        sc = _scope_for_offset(root, stmt.start, children_map)
        events_by_scope.setdefault(id(sc), []).append((stmt.start, 0, "stmt", stmt))
    for stmt in f_ast.by_kind["assignment_statement"]:
        sc = _scope_for_offset(root, stmt.start, children_map)
        events_by_scope.setdefault(id(sc), []).append((stmt.start, 1, "stmt", stmt))
    for c in f_ast.by_kind["comment"]:
        if _CAST_LINE_RE.match(c.text.strip()):
            sc = _scope_for_offset(root, c.start, children_map)
            events_by_scope.setdefault(id(sc), []).append((c.start, 2, "cast", c))
    for call_node in f_ast.by_kind["function_call"]:
        sc = _scope_for_offset(root, call_node.start, children_map)
        events_by_scope.setdefault(id(sc), []).append((call_node.start, 3, "call", call_node))
    for ctrl in (
        f_ast.by_kind["do_statement"]
        + f_ast.by_kind["if_statement"]
        + f_ast.by_kind["while_statement"]
        + f_ast.by_kind["for_statement"]
        + f_ast.by_kind["repeat_statement"]
    ):
        sc = _scope_for_offset(root, ctrl.start, children_map)
        events_by_scope.setdefault(id(sc), []).append((ctrl.start, 4, "ctrl", ctrl))
    for sc in all_scopes:
        for child_sc in children_map.get(id(sc), []):
            if child_sc.is_func:
                events_by_scope.setdefault(id(sc), []).append((child_sc.start, 5, "fn", child_sc))

    def _seed_for_loop(sc: ScopeEnv, for_node: AstNode, body_sc: ScopeEnv) -> None:
        hdr_bytes = f_ast.source_bytes[for_node.start : body_sc.start]
        m_num = re.match(rb"^for\s+([A-Za-z_][A-Za-z0-9_]*)\s*=", hdr_bytes)
        if m_num:
            vname = m_num.group(1).decode("ascii", errors="replace")
            body_sc.var_timeline.setdefault(vname, []).append((body_sc.start, "integer"))
            return
        m_for = re.match(
            rb"^for\s+([A-Za-z_][A-Za-z0-9_,\s]*?)\s+in\s+(ipairs|pairs)\s*\(",
            hdr_bytes,
        )
        if not m_for:
            return
        vnames = [
            v.strip()
            for v in m_for.group(1).decode("ascii", errors="replace").split(",")
            if _IDENT_RE.match(v.strip())
        ]
        iter_fn = m_for.group(2).decode("ascii")
        if iter_fn == "ipairs" and vnames:
            body_sc.var_timeline.setdefault(vnames[0], []).append((body_sc.start, "integer"))
        lp = m_for.end() - 1
        depth = 0
        rp = -1
        for pos in range(lp, len(hdr_bytes)):
            bch = hdr_bytes[pos : pos + 1]
            if bch == b"(":
                depth += 1
            elif bch == b")":
                depth -= 1
                if depth == 0:
                    rp = pos
                    break
        if rp <= lp:
            return
        expr_span = _trim_span(f_ast.source_bytes, for_node.start + lp + 1, for_node.start + rp)
        if expr_span is None:
            return
        expr_t = _infer_expr_type(model, f_ast, opaq, root, children_map, sc, expr_span[0], expr_span[1])
        if not expr_t:
            return
        nn_t, _ = _strip_nil_alternatives(expr_t)
        if iter_fn == "ipairs" and len(vnames) >= 2:
            elem_t = _extract_array_elem_type(nn_t)
            if elem_t:
                body_sc.var_timeline.setdefault(vnames[1], []).append((body_sc.start, elem_t))
        elif iter_fn == "pairs" and len(vnames) >= 2:
            kv_t = _extract_map_kv_types(nn_t)
            if kv_t is not None:
                body_sc.var_timeline.setdefault(vnames[0], []).append((body_sc.start, kv_t[0]))
                body_sc.var_timeline.setdefault(vnames[1], []).append((body_sc.start, kv_t[1]))

    def _process_scope(sc: ScopeEnv) -> None:
        sc_events = events_by_scope.get(id(sc), [])
        sc_events.sort(key=lambda item: (item[0], item[1]))
        for _, _, ev_kind, payload in sc_events:
            if ev_kind == "fn":
                child_fn: ScopeEnv = payload
                _process_scope(child_fn)
                for (_, vname), (target_sc, final_t) in child_fn.outer_writes.items():
                    if target_sc is child_fn:
                        continue
                    pre_t = _lookup_var_type(sc, vname, child_fn.start)
                    joined = _join_branch_types([pre_t, final_t])
                    _record_var_write(sc, target_sc, vname, child_fn.end, joined)
                continue

            if ev_kind == "ctrl":
                ctrl: AstNode = payload
                branches = stmt_branches.get(id(ctrl), [])
                if ctrl.kind == "for_statement" and branches:
                    _seed_for_loop(sc, ctrl, branches[0])
                for b_sc in branches:
                    _process_scope(b_sc)
                if not branches:
                    continue
                if ctrl.kind == "do_statement":
                    for (_, vname), (target_sc, final_t) in branches[0].outer_writes.items():
                        _record_var_write(sc, target_sc, vname, ctrl.end, final_t)
                elif ctrl.kind == "if_statement":
                    all_keys: dict[tuple[int, str], ScopeEnv] = {}
                    for b_sc in branches:
                        for key, (target_sc, _) in b_sc.outer_writes.items():
                            all_keys[key] = target_sc
                    has_else, has_elseif = _direct_if_branch_flags(f_ast, ctrl)
                    if_cond: str | None = None
                    if not has_else and not has_elseif:
                        hdr = f_ast.source_bytes[ctrl.start : branches[0].start].decode("utf-8", errors="replace").strip()
                        mc_if = re.match(r"^if\b(.*)\bthen$", hdr, re.S)
                        if mc_if:
                            if_cond = mc_if.group(1)
                    for key, target_sc in all_keys.items():
                        _, vname = key
                        pre_t = _lookup_var_type(sc, vname, ctrl.start)
                        b_types: list[str | None] = []
                        for b_sc in branches:
                            if _block_always_exits(f_ast, b_sc.start, b_sc.end):
                                continue
                            if key in b_sc.outer_writes:
                                b_types.append(b_sc.outer_writes[key][1])
                            else:
                                b_types.append(pre_t)
                        if not has_else:
                            fall_t = pre_t
                            if fall_t is not None and if_cond and _cond_handles_nil_by_exiting(if_cond, vname):
                                nn, has_nil = _strip_nil_alternatives(fall_t)
                                if has_nil and nn:
                                    fall_t = nn
                            b_types.append(fall_t)
                        if b_types:
                            joined = _join_branch_types(b_types)
                            _record_var_write(sc, target_sc, vname, ctrl.end, joined)
                elif ctrl.kind in ("while_statement", "for_statement"):
                    for key, (target_sc, final_t) in branches[0].outer_writes.items():
                        _, vname = key
                        pre_t = _lookup_var_type(sc, vname, ctrl.start)
                        joined = _join_branch_types([pre_t, final_t])
                        _record_var_write(sc, target_sc, vname, ctrl.end, joined)
                elif ctrl.kind == "repeat_statement":
                    body_txt = f_ast.source_bytes[branches[0].start : ctrl.end].decode("utf-8", errors="replace")
                    has_break = bool(re.search(r"\bbreak\b", body_txt))
                    for key, (target_sc, final_t) in branches[0].outer_writes.items():
                        _, vname = key
                        if has_break:
                            pre_t = _lookup_var_type(sc, vname, ctrl.start)
                            joined = _join_branch_types([pre_t, final_t])
                        else:
                            joined = final_t
                        _record_var_write(sc, target_sc, vname, ctrl.end, joined)
                continue

            if ev_kind == "call":
                call_node: AstNode = payload
                args_node = f_ast.args_by_end.get(call_node.end)
                if args_node is None or args_node.start <= call_node.start:
                    continue
                spec, is_dot_call = _resolve_call_target(model, f_ast, opaq, root, children_map, sc, call_node)
                if spec is None:
                    continue
                arg_spans = _extract_call_arg_spans(f_ast, args_node, opaq)
                if arg_spans is None:
                    continue
                matched = _select_matching_overload(model, f_ast, opaq, root, children_map, sc, arg_spans, spec, is_dot_call) or spec
                self_skip = 1 if (is_dot_call and matched.is_method) else 0
                actual_args = arg_spans[self_skip:]
                for idx, param in enumerate(matched.params):
                    if idx < len(actual_args):
                        _seed_callback_expr(
                            model,
                            f_ast,
                            opaq,
                            scope_by_span,
                            fn_param_names,
                            fn_explicit_params,
                            actual_args[idx][0],
                            actual_args[idx][1],
                            param.type_expr,
                        )
                continue

            if ev_kind == "cast":
                c_node: AstNode = payload
                mc = _CAST_LINE_RE.match(c_node.text.strip())
                if not mc:
                    continue
                vname, raw_cast = mc.group(1), mc.group(2).strip()
                if not _IDENT_RE.match(vname):
                    continue
                target_sc = _lookup_declared_var_scope(sc, vname)
                cur_t = _lookup_var_type(sc, vname, c_node.start)
                if raw_cast in ("-?", "-nil"):
                    if cur_t is not None:
                        non_nil, _ = _strip_nil_alternatives(cur_t)
                        if non_nil:
                            _record_var_write(sc, target_sc, vname, c_node.end, non_nil)
                    continue
                if raw_cast in ("+?", "+nil"):
                    if cur_t is not None and not _strip_nil_alternatives(cur_t)[1]:
                        _record_var_write(sc, target_sc, vname, c_node.end, f"{cur_t}|nil")
                    continue
                ctype, _ = _scan_balanced_type(raw_cast)
                if not ctype:
                    continue
                if _type_requires_check(model, ctype):
                    if cur_t is None:
                        continue
                    cur_non_nil, _ = _strip_nil_alternatives(cur_t)
                    cur_alts = [_strip_outer_parens(p) for p in _flatten_union_parts(cur_non_nil)]
                    if not (_type_compatible(model, cur_t, ctype) or any(_type_compatible(model, alt, ctype) for alt in cur_alts)):
                        continue
                _record_var_write(sc, target_sc, vname, c_node.end, ctype)
                continue

            # `variable_declaration` or `assignment_statement`
            stmt: AstNode = payload
            anns = _preceding_annotations(f_ast, stmt.start)
            explicit_types: list[str] = []
            for a in anns:
                mt = _TYPE_LINE_RE.match(a)
                if mt:
                    explicit_types = _split_top_level(mt.group(1), ",")

            eq_idx = _find_top_level_assign_eq(f_ast, stmt, opaq)
            if eq_idx < 0:
                if stmt.kind != "variable_declaration":
                    continue
                lhs_text = stmt.text.strip()
                if lhs_text.startswith("local "):
                    lhs_text = lhs_text[len("local ") :].strip()
                names = [n.strip() for n in lhs_text.split(",") if _IDENT_RE.match(n.strip())]
                for idx, vname in enumerate(names):
                    if idx < len(explicit_types):
                        t_expr, _ = _scan_balanced_type(explicit_types[idx], allow_comma=True)
                        if t_expr:
                            sc.var_declared[vname] = t_expr
                    sc.var_timeline.setdefault(vname, []).append((stmt.end, "nil"))
                continue

            lhs_start = stmt.start
            if stmt.kind == "variable_declaration":
                raw_prefix = _slice_text(f_ast, stmt.start, eq_idx)
                m_loc = re.match(r"^\s*local\b", raw_prefix)
                if m_loc:
                    lhs_start += m_loc.end()
            lhs_spans = _split_top_level_span(f_ast, lhs_start, eq_idx, opaq)
            rhs_spans = _split_top_level_span(f_ast, eq_idx + 1, stmt.end, opaq)

            if len(rhs_spans) == 1 and len(lhs_spans) == 1:
                l0_txt = _slice_text(f_ast, lhs_spans[0][0], lhs_spans[0][1]).strip()
                r0_s, r0_e = _unwrap_parens_span(f_ast, rhs_spans[0][0], rhs_spans[0][1], opaq)
                if _IDENT_RE.match(l0_txt) and f_ast.span_map["function_definition"].get((r0_s, r0_e)) is not None:
                    continue

            if len(rhs_spans) == 1 and len(lhs_spans) > 1:
                r0_s, r0_e = _unwrap_parens_span(f_ast, rhs_spans[0][0], rhs_spans[0][1], opaq)
                call_node = f_ast.span_map["function_call"].get((r0_s, r0_e))
                if call_node is not None:
                    rets = _call_return_types(model, f_ast, opaq, root, children_map, sc, call_node)
                    for idx, (ls, le) in enumerate(lhs_spans):
                        raw_lhs = _slice_text(f_ast, ls, le).strip()
                        inferred = rets[idx] if idx < len(rets) else None
                        if not _IDENT_RE.match(raw_lhs):
                            if stmt.kind == "assignment_statement":
                                _check_lhs_mutation(
                                    model, f_ast, opaq, root, children_map, sc, ls, le, None, inferred, violations, checked_tables
                                )
                            continue
                        target_sc = sc if stmt.kind == "variable_declaration" else _lookup_declared_var_scope(sc, raw_lhs)
                        decl_t: str | None = None
                        if idx < len(explicit_types):
                            decl_t, _ = _scan_balanced_type(explicit_types[idx], allow_comma=True)
                            if stmt.kind == "variable_declaration" and decl_t:
                                target_sc.var_declared[raw_lhs] = decl_t
                        elif stmt.kind == "assignment_statement" and raw_lhs in target_sc.var_declared:
                            decl_t = target_sc.var_declared[raw_lhs]
                        if decl_t:
                            if _type_requires_check(model, decl_t):
                                val_t = decl_t if (inferred is not None and _type_compatible(model, inferred, decl_t)) else inferred
                            else:
                                val_t = decl_t
                        else:
                            val_t = inferred
                        _record_var_write(sc, target_sc, raw_lhs, stmt.end, val_t)
                    continue

            for idx, (ls, le) in enumerate(lhs_spans):
                raw_lhs = _slice_text(f_ast, ls, le).strip()
                if not _IDENT_RE.match(raw_lhs):
                    if stmt.kind == "assignment_statement":
                        rhs_sp = rhs_spans[idx] if idx < len(rhs_spans) else None
                        rhs_inf = "nil" if rhs_sp is None else None
                        _check_lhs_mutation(
                            model, f_ast, opaq, root, children_map, sc, ls, le, rhs_sp, rhs_inf, violations, checked_tables
                        )
                    continue
                target_sc = sc if stmt.kind == "variable_declaration" else _lookup_declared_var_scope(sc, raw_lhs)
                decl_t = None
                if idx < len(explicit_types):
                    decl_t, _ = _scan_balanced_type(explicit_types[idx], allow_comma=True)
                    if stmt.kind == "variable_declaration" and decl_t:
                        target_sc.var_declared[raw_lhs] = decl_t
                elif stmt.kind == "assignment_statement" and raw_lhs in target_sc.var_declared:
                    decl_t = target_sc.var_declared[raw_lhs]

                if idx >= len(rhs_spans):
                    _record_var_write(sc, target_sc, raw_lhs, stmt.end, "nil")
                    continue

                r_s, r_e = _unwrap_parens_span(f_ast, rhs_spans[idx][0], rhs_spans[idx][1], opaq)
                tbl_node = f_ast.span_map["table_constructor"].get((r_s, r_e))
                if tbl_node is not None:
                    if decl_t and _type_requires_check(model, decl_t):
                        if (tbl_node.start, tbl_node.end) not in checked_tables:
                            checked_tables.add((tbl_node.start, tbl_node.end))
                            _check_value_against_type(
                                model,
                                f_ast,
                                opaq,
                                root,
                                children_map,
                                sc,
                                tbl_node.start,
                                tbl_node.end,
                                decl_t,
                                f"`{decl_t}` initializer",
                                violations,
                                checked_tables,
                            )
                        non_nil_decl, _ = _strip_nil_alternatives(decl_t)
                        _record_var_write(sc, target_sc, raw_lhs, stmt.end, non_nil_decl or decl_t)
                    elif decl_t:
                        non_nil_decl, _ = _strip_nil_alternatives(decl_t)
                        _record_var_write(sc, target_sc, raw_lhs, stmt.end, non_nil_decl or decl_t)
                    else:
                        _record_var_write(sc, target_sc, raw_lhs, stmt.end, "table")
                    continue

                inferred = _infer_expr_type(model, f_ast, opaq, root, children_map, sc, r_s, r_e)
                # Allow `setmetatable({}, mt)` and `mare.json.array(...)` under `---@type T[]` / `---@type table<K, V>`.
                if inferred in ("table", "any") and decl_t and (
                    _extract_array_elem_type(decl_t) is not None or _extract_map_kv_types(decl_t) is not None
                ):
                    call_node = f_ast.span_map["function_call"].get((r_s, r_e))
                    if call_node is not None:
                        c_args = f_ast.args_by_end.get(call_node.end)
                        if c_args is not None:
                            callee_nm = _slice_text(f_ast, call_node.start, c_args.start).strip()
                            arg_spans = _extract_call_arg_spans(f_ast, c_args, opaq)
                            if callee_nm == "setmetatable" and arg_spans:
                                a0_s, a0_e = _unwrap_parens_span(f_ast, arg_spans[0][0], arg_spans[0][1], opaq)
                                a0_tbl = f_ast.span_map["table_constructor"].get((a0_s, a0_e))
                                if a0_tbl is not None and not _direct_fields_of_table(f_ast, a0_tbl):
                                    inferred = decl_t
                            elif callee_nm == "mare.json.array" and arg_spans is not None:
                                if not arg_spans:
                                    inferred = decl_t
                                elif len(arg_spans) == 1:
                                    a0_s, a0_e = _unwrap_parens_span(f_ast, arg_spans[0][0], arg_spans[0][1], opaq)
                                    a0_tbl = f_ast.span_map["table_constructor"].get((a0_s, a0_e))
                                    if a0_tbl is not None and not _direct_fields_of_table(f_ast, a0_tbl):
                                        inferred = decl_t
                                    else:
                                        a0_inf = _infer_expr_type(model, f_ast, opaq, root, children_map, sc, a0_s, a0_e)
                                        if a0_inf is not None and _type_compatible(model, a0_inf, decl_t):
                                            inferred = decl_t
                # Handle `opts = opts or {}` / `local tls = cond and { ... } or nil` when RHS contains a table literal and validates cleanly.
                if inferred is None:
                    bin_split = _split_binary_or_and(f_ast, r_s, r_e, opaq)
                    if bin_split is not None and any(
                        r_s <= t.start and t.end <= r_e for t in f_ast.by_kind["table_constructor"]
                    ):
                        if decl_t and _type_requires_check(model, decl_t):
                            tmp_errs: list[dict[str, Any]] = []
                            _check_value_against_type(
                                model, f_ast, opaq, root, children_map, sc, r_s, r_e, decl_t, f"`{decl_t}` initializer", tmp_errs, set()
                            )
                            if not tmp_errs:
                                _check_value_against_type(
                                    model, f_ast, opaq, root, children_map, sc, r_s, r_e, decl_t, f"`{decl_t}` initializer", violations, checked_tables
                                )
                                inferred = decl_t
                        elif bin_split[0] == "or":
                            _, b_left, b_right = bin_split
                            br_s, br_e = _unwrap_parens_span(f_ast, b_right[0], b_right[1], opaq)
                            br_tbl = f_ast.span_map["table_constructor"].get((br_s, br_e))
                            if br_tbl is not None and not _direct_fields_of_table(f_ast, br_tbl):
                                l_inf = _infer_expr_type(model, f_ast, opaq, root, children_map, sc, b_left[0], b_left[1])
                                cand_t = (
                                    _strip_nil_alternatives(l_inf)[0] if l_inf and _type_requires_check(model, l_inf) else None
                                )
                                if (
                                    cand_t
                                    and l_inf is not None
                                    and _type_requires_check(model, cand_t)
                                    and _empty_table_satisfies_type(model, cand_t)
                                    and _type_compatible(model, l_inf, f"{cand_t}|nil")
                                ):
                                    tmp_errs = []
                                    _check_table_literal_for_type(
                                        model, f_ast, opaq, root, children_map, sc, br_tbl, cand_t, "", tmp_errs, set()
                                    )
                                    if not tmp_errs:
                                        inferred = _strip_nil_alternatives(cand_t)[0] or cand_t
                if decl_t:
                    if _type_requires_check(model, decl_t):
                        if inferred is not None and _type_compatible(model, inferred, decl_t):
                            val_t = decl_t
                        else:
                            val_t = inferred
                    else:
                        val_t = decl_t
                else:
                    val_t = inferred
                _record_var_write(sc, target_sc, raw_lhs, stmt.end, val_t)

    _process_scope(root)
    return root, children_map


def _check_file_annotations(
    model: TypeModel,
    f_ast: FileAst,
    opaq: list[AstNode],
    scope_info: tuple[ScopeEnv, dict[int, list[ScopeEnv]]],
    violations: list[dict[str, Any]],
    checked_tables: set[tuple[int, int]],
) -> None:
    root, children_map = scope_info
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
        if len(expr_spans) == 1 and len(ret_types) > 1:
            r0_s, r0_e = _unwrap_parens_span(f_ast, expr_spans[0][0], expr_spans[0][1], opaq)
            call_node = f_ast.span_map["function_call"].get((r0_s, r0_e))
            if call_node is not None:
                call_rets = _call_return_types(model, f_ast, opaq, root, children_map, sc, call_node)
                for idx, ret_t in enumerate(ret_types):
                    t_expr, _ = _scan_balanced_type(ret_t, allow_comma=True)
                    if not _type_requires_check(model, t_expr):
                        continue
                    inferred = call_rets[idx] if idx < len(call_rets) else None
                    if inferred is not None and _type_compatible(model, inferred, t_expr):
                        continue
                    line, col = _byte_line_col(f_ast.source_bytes, r0_s)
                    snippet = _slice_text(f_ast, r0_s, r0_e).strip().replace("\n", " ")
                    detail = f"inferred `{inferred}`" if inferred is not None else "no provable type"
                    violations.append(
                        {
                            "file": f_ast.path,
                            "line": line,
                            "column": col,
                            "code": "untyped-boundary-arg",
                            "message": f"cannot prove `{snippet}` matches closed return `{t_expr}` ({detail})",
                        }
                    )
                continue
        for idx, (r_s, r_e) in enumerate(expr_spans):
            if idx >= len(ret_types):
                break
            t_expr, _ = _scan_balanced_type(ret_types[idx], allow_comma=True)
            if not _type_requires_check(model, t_expr):
                continue
            _check_value_against_type(
                model,
                f_ast,
                opaq,
                root,
                children_map,
                sc,
                r_s,
                r_e,
                t_expr,
                f"`{t_expr}` return value",
                violations,
                checked_tables,
            )


def _narrow_nullable_in_blocks(
    f_ast: FileAst, scope: ScopeEnv, var_name: str, vtype: str, at_offset: int, last_write_off: int
) -> str:
    esc = re.escape(var_name)
    blocks = sorted(
        (b for b in f_ast.by_kind["block"] if b.start <= at_offset <= b.end and b.start >= scope.start),
        key=lambda b: -(b.end - b.start),  # outermost -> innermost
    )
    cur_t = vtype
    # Inside `if type(x) == "function" then ... end`, keep only callable alternatives;
    # after an early-return `if type(x) == "function" then return ... end`, drop them.
    if "fun(" in cur_t or "function" in cur_t:
        for if_node in f_ast.by_kind["if_statement"]:
            if not (if_node.start <= at_offset <= if_node.end and if_node.start >= last_write_off):
                continue
            first_blk = next(
                (b for b in f_ast.by_kind["block"] if if_node.start < b.start <= if_node.end),
                None,
            )
            if first_blk is None or not (first_blk.start <= at_offset <= first_blk.end):
                continue
            hdr_txt = f_ast.source_bytes[if_node.start : first_blk.start].decode("utf-8", errors="replace")
            if re.search(rf"^\s*if\s+(?:\(\s*)?type\(\s*{esc}\s*\)\s*==\s*['\"]function['\"]\s*\)?", hdr_txt):
                parts = [
                    p
                    for p in _flatten_union_parts(cur_t)
                    if (p.startswith("fun(") or p.startswith("async fun(") or p == "function")
                ]
                if parts:
                    return " | ".join(parts)
        for blk in blocks:
            check_start = max(blk.start, last_write_off)
            if check_start >= at_offset:
                continue
            inner_blks = sorted(
                (b.start, b.end)
                for b in f_ast.by_kind["block"]
                if blk.start < b.start and b.end <= blk.end
            )
            for if_node in f_ast.by_kind["if_statement"]:
                if not (check_start <= if_node.start and if_node.end <= at_offset):
                    continue
                if any(s <= if_node.start and if_node.end <= e for s, e in inner_blks):
                    continue
                if_blk = next(
                    (b for b in f_ast.by_kind["block"] if if_node.start < b.start <= if_node.end),
                    None,
                )
                if if_blk is None:
                    continue
                hdr_txt = f_ast.source_bytes[if_node.start : if_blk.start].decode("utf-8", errors="replace")
                has_else, has_elseif = _direct_if_branch_flags(f_ast, if_node)
                if (
                    not has_else
                    and not has_elseif
                    and re.search(rf"^\s*if\s+(?:\(\s*)?type\(\s*{esc}\s*\)\s*==\s*['\"]function['\"]\s*\)?", hdr_txt)
                    and _block_always_exits(f_ast, if_blk.start, if_blk.end, allow_break=True)
                ):
                    parts = [
                        p
                        for p in _flatten_union_parts(cur_t)
                        if not (p.startswith("fun(") or p.startswith("async fun(") or p == "function")
                    ]
                    if parts:
                        cur_t = " | ".join(parts)

    non_nil, has_nil = _strip_nil_alternatives(cur_t)
    if not has_nil or not non_nil:
        return cur_t

    # 1. Check `if cond then ... end` / `elseif cond then ... end` headers enclosing `at_offset`.
    for stmt in f_ast.by_kind["if_statement"] + f_ast.by_kind["elseif_statement"]:
        if not (stmt.start <= at_offset <= stmt.end and stmt.start >= last_write_off):
            continue
        first_blk = next(
            (b for b in f_ast.by_kind["block"] if stmt.start < b.start <= stmt.end),
            None,
        )
        if first_blk is None or not (first_blk.start <= at_offset <= first_blk.end):
            continue
        # Ensure `at_offset` isn't inside an `elseif` or `else` sibling after `first_blk`.
        hdr_txt = f_ast.source_bytes[stmt.start : first_blk.start].decode("utf-8", errors="replace").strip()
        m_cond = re.match(r"^(?:elseif|if)\b(.*)\bthen$", hdr_txt, re.S)
        if m_cond and _cond_implies_non_nil(m_cond.group(1), var_name):
            return non_nil

    # 2. Check early-return `if not x then return ... end` / `assert(x)` directly in enclosing blocks.
    for blk in blocks:
        check_start = max(blk.start, last_write_off)
        if check_start >= at_offset:
            continue
        inner_blks = sorted(
            (b.start, b.end)
            for b in f_ast.by_kind["block"]
            if blk.start < b.start and b.end <= blk.end
        )
        # Inspect direct `if_statement` guards inside `blk` before `at_offset`.
        for if_node in f_ast.by_kind["if_statement"]:
            if not (check_start <= if_node.start and if_node.end <= at_offset):
                continue
            # Must belong directly to `blk` (not nested inside an inner block of `blk`).
            if any(s <= if_node.start and if_node.end <= e for s, e in inner_blks):
                continue
            has_else, has_elseif = _direct_if_branch_flags(f_ast, if_node)
            if has_else or has_elseif:
                continue
            if_blk = next(
                (b for b in f_ast.by_kind["block"] if if_node.start < b.start <= if_node.end),
                None,
            )
            if if_blk is None:
                continue
            hdr_txt = f_ast.source_bytes[if_node.start : if_blk.start].decode("utf-8", errors="replace").strip()
            m_cond = re.match(r"^if\b(.*)\bthen$", hdr_txt, re.S)
            if (
                m_cond
                and _cond_handles_nil_by_exiting(m_cond.group(1), var_name)
                and _block_always_exits(f_ast, if_blk.start, if_blk.end, allow_break=True)
            ):
                return non_nil
        # Inspect direct `assert(x)` before `at_offset` outside inner blocks.
        raw_seg_parts: list[str] = []
        pos = check_start
        for s, e in inner_blks:
            if e <= check_start:
                continue
            if s >= at_offset:
                break
            if pos < s:
                raw_seg_parts.append(f_ast.source_bytes[pos:s].decode("utf-8", errors="replace"))
            pos = max(pos, e)
        if pos < at_offset:
            raw_seg_parts.append(f_ast.source_bytes[pos:at_offset].decode("utf-8", errors="replace"))
        top_pre = "\n".join(raw_seg_parts)
        if re.search(rf"\bassert\(\s*{esc}\s*(?:,|\))", top_pre):
            return non_nil

    return cur_t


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
    # Honor inline non-closed `--[[@as T]]` casts (e.g. `(mare.o --[[@as table]])`), never closed targets.
    if end > start:
        tail_c = next(
            (c for c in f_ast.by_kind["comment"] if start < c.start and c.end <= end and not _slice_text(f_ast, c.end, end).strip()),
            None,
        )
        if tail_c is not None:
            m_as = re.match(r"^--\[\[\s*@as\s+(.+?)\s*\]\]$", tail_c.text.strip(), re.S)
            if m_as:
                as_t, _ = _scan_balanced_type(m_as.group(1))
                if as_t and not _type_requires_check(model, as_t):
                    return as_t
    text = _slice_text(f_ast, start, end).strip()
    if not text:
        return None
    if text == "nil":
        return "nil"
    if text in ("true", "false"):
        return text
    if f_ast.span_map["function_definition"].get((start, end)) is not None:
        return "function"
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
                if r_type is None:
                    return None
                l_type = _infer_expr_type(model, f_ast, opaq, root, children_map, scope, left[0], left[1])
                falsy = _falsy_types_of_expr(model, f_ast, opaq, left, l_type)
                extra: list[str] = []
                r_parts = [_strip_outer_parens(p) for p in _flatten_union_parts(r_type)]
                _, r_has_nil = _strip_nil_alternatives(r_type)
                for ft in falsy:
                    if ft == "nil" and not r_has_nil:
                        extra.append("nil")
                    elif ft == "false" and "false" not in r_parts and "boolean" not in r_parts:
                        extra.append("false")
                return " | ".join([r_type] + extra) if extra else r_type
            l_type = _infer_expr_type(model, f_ast, opaq, root, children_map, scope, left[0], left[1])
            if l_type is not None and r_type is not None:
                l_truthy = _strip_falsy_alternatives(l_type)
                if not l_truthy:
                    return r_type
                return f"{l_truthy} | {r_type}"
            if l_type is not None and r_type is None:
                br_s, br_e = _unwrap_parens_span(f_ast, right[0], right[1], opaq)
                br_tbl = f_ast.span_map["table_constructor"].get((br_s, br_e))
                if br_tbl is not None and not _direct_fields_of_table(f_ast, br_tbl):
                    l_clean = _strip_falsy_alternatives(l_type)
                    if l_clean and _empty_table_satisfies_type(model, l_clean):
                        return l_clean
            return None
        inner_opaq = sorted(
            (n.start, n.end)
            for n in (opaq + f_ast.by_kind["binary_expression"])
            if n.start >= start and n.end <= end and (n.start > start or n.end < end)
        )
        raw = f_ast.source_bytes
        i = start
        while i < end:
            hit = next((e for s, e in inner_opaq if s <= i < e), None)
            if hit is not None:
                i = hit
                continue
            if raw[i : i + 2] == b".." and raw[i : i + 3] != b"...":
                return "string"
            if raw[i : i + 2] in (b"==", b"~=", b"<=", b">="):
                return "boolean"
            if raw[i : i + 2] in (b"//", b"<<", b">>"):
                return "integer"
            b1 = raw[i : i + 1]
            if b1 in (b"<", b">") and raw[i : i + 2] not in (b"<<", b">>"):
                return "boolean"
            if b1 in (b"&", b"|", b"~"):
                return "integer"
            if b1 in (b"+", b"-", b"*", b"%", b"/", b"^"):
                # Avoid confusing unary `-` at the start of the RHS/LHS.
                ls = _trim_span(raw, start, i)
                rs = _trim_span(raw, i + 1, end)
                if ls is not None and rs is not None:
                    lt = _infer_expr_type(model, f_ast, opaq, root, children_map, scope, ls[0], ls[1])
                    rt = _infer_expr_type(model, f_ast, opaq, root, children_map, scope, rs[0], rs[1])
                    if b1 in (b"/", b"^"):
                        return "number"
                    if lt is not None and rt is not None:
                        la = lt.strip()
                        ra = rt.strip()
                        if la == "integer" and ra == "integer":
                            return "integer"
                        if la in ("integer", "number") and ra in ("integer", "number"):
                            return "number"
                    return None
            i += 1
    else:
        if text.startswith("#") and f_ast.span_map["function_call"].get((start, end)) is None:
            return "integer"
        if text.startswith("not ") or text.startswith("not("):
            return "boolean"
    if _IDENT_RE.match(text):
        if text in model.globals:
            return model.globals[text]
        hit = _lookup_var_entry(scope, text, start)
        if hit is None:
            return None
        owner_sc, last_write_off, vtype = hit
        if vtype is None:
            return None
        return _narrow_nullable_in_blocks(f_ast, owner_sc, text, vtype, start, last_write_off)
    # Indexed access `tbl[key]`
    brk_node = f_ast.span_map["bracket_index_expression"].get((start, end))
    if brk_node is not None and "[" in text and text.endswith("]"):
        lbr = text.rfind("[")
        if lbr > 0:
            base_span = _trim_span(f_ast.source_bytes, start, start + lbr)
            base_type = (
                _infer_expr_type(model, f_ast, opaq, root, children_map, scope, base_span[0], base_span[1])
                if base_span
                else None
            )
            if base_type:
                non_nil, _ = _strip_nil_alternatives(base_type)
                parts = [_strip_outer_parens(p) for p in _split_top_level(non_nil, "|") if _strip_outer_parens(p)]
                if len(parts) == 1:
                    bt = parts[0]
                    arr_elem = _extract_array_elem_type(bt)
                    if arr_elem is not None:
                        return f"{arr_elem}|nil"
                    kv = _extract_map_kv_types(bt)
                    if kv is not None:
                        return f"{kv[1]}|nil"
    # Field access `obj.field`
    dot_node = f_ast.span_map["dot_index_expression"].get((start, end))
    if dot_node is not None and "." in text:
        if text in model.globals:
            return model.globals[text]
        _, field_part = text.rsplit(".", 1)
        last_dot = text.rfind(".")
        obj_span = _trim_span(f_ast.source_bytes, start, start + last_dot)
        obj_type = (
            _infer_expr_type(model, f_ast, opaq, root, children_map, scope, obj_span[0], obj_span[1])
            if obj_span
            else None
        )
        if obj_type is not None:
            seen_obj: set[str] = set()
            queue = list(_flatten_union_parts(obj_type))
            while queue:
                alt_c = queue.pop(0).strip().rstrip("?")
                if alt_c in model.aliases and alt_c not in seen_obj:
                    seen_obj.add(alt_c)
                    queue.extend(_flatten_union_parts(model.aliases[alt_c]))
                    continue
                if alt_c.startswith("__wsmod:"):
                    ws_funcs = model.workspace_modules.get(alt_c[len("__wsmod:") :], {})
                    if field_part in ws_funcs:
                        return f"__wsmod_fn:{alt_c[len('__wsmod:') :]}:{field_part}"
                if alt_c in model.classes:
                    _, _, _, _, fields, opt_fields = _class_effective_fields(model, alt_c)
                    if field_part in fields:
                        ft = fields[field_part]
                        _, has_nil = _strip_nil_alternatives(ft)
                        if field_part in opt_fields and not has_nil:
                            return f"{ft}|nil"
                        return ft
                elif alt_c.startswith("{") and alt_c.endswith("}"):
                    rec = _parse_inline_record(alt_c, allow_open=True)
                    if rec is not None and field_part in rec.fields:
                        ft = rec.fields[field_part]
                        _, has_nil = _strip_nil_alternatives(ft)
                        if field_part in rec.optional_fields and not has_nil:
                            return f"{ft}|nil"
                        return ft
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
            if callee == "require":
                req_spans = _extract_call_arg_spans(f_ast, args_node, opaq)
                if req_spans and len(req_spans) == 1:
                    mod_name = _is_string_literal(_slice_text(f_ast, req_spans[0][0], req_spans[0][1]))
                    if mod_name and mod_name in model.callable_modules:
                        return f"__fnmod:{mod_name}"
                    if mod_name and mod_name in model.modules:
                        return model.modules[mod_name]
                    if mod_name and mod_name in model.workspace_factories:
                        return f"__wsfact:{mod_name}"
                    if mod_name and mod_name in model.workspace_modules:
                        return f"__wsmod:{mod_name}"
            if callee == "mare.json.array":
                arr_spans = _extract_call_arg_spans(f_ast, args_node, opaq)
                if arr_spans and len(arr_spans) == 1:
                    a0_t = _infer_expr_type(model, f_ast, opaq, root, children_map, scope, arr_spans[0][0], arr_spans[0][1])
                    if a0_t is not None and _extract_array_elem_type(a0_t) is not None:
                        return a0_t
            if re.search(r":(?:format|upper|lower|sub|gsub|match|rep|reverse)$", callee) or re.match(
                r"^string\.(?:format|upper|lower|sub|gsub|match|rep|char)$", callee
            ):
                return "string"
        rets = _call_return_types(model, f_ast, opaq, root, children_map, scope, call_node)
        if rets:
            return rets[0]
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
) -> tuple[CallableSpec | None, bool]:
    """Return `(CallableSpec, is_dot_call)`. `is_dot_call` indicates `obj.method(self, ...)` syntax."""
    args_node = next(
        (a for a in f_ast.by_kind["arguments"] if a.end == call_node.end and a.start > call_node.start),
        None,
    )
    if args_node is None:
        return None, False
    callee_span = _trim_span(f_ast.source_bytes, call_node.start, args_node.start)
    if callee_span is None:
        return None, False
    callee_start, callee_end = callee_span
    callee_text = _slice_text(f_ast, callee_start, callee_end).strip()

    # `obj:method(...)`
    m_expr = _node_by_span(f_ast.by_kind["method_index_expression"], callee_start, callee_end)
    if m_expr is not None and ":" in callee_text:
        colon_pos = callee_text.rfind(":")
        obj_span = _trim_span(f_ast.source_bytes, callee_start, callee_start + colon_pos)
        obj_text = _slice_text(f_ast, obj_span[0], obj_span[1]).strip() if obj_span else ""
        obj_type = (
            _infer_expr_type(model, f_ast, opaq, root, children_map, scope, obj_span[0], obj_span[1])
            if obj_span
            else None
        )
        meth = callee_text[colon_pos + 1 :].strip()
        if obj_type:
            seen_m_al: set[str] = set()
            m_queue = list(_flatten_union_parts(obj_type))
            while m_queue:
                cname = _strip_outer_parens(m_queue.pop(0)).rstrip("?")
                if not cname or cname == "nil":
                    continue
                if cname in model.aliases and cname not in seen_m_al:
                    seen_m_al.add(cname)
                    m_queue.extend(_flatten_union_parts(model.aliases[cname]))
                    continue
                if cname.startswith("__wsmod:"):
                    ws_funcs = model.workspace_modules.get(cname[len("__wsmod:") :], {})
                    if meth in ws_funcs:
                        return ws_funcs[meth], False
                if cname in model.classes:
                    if meth in model.classes[cname].methods:
                        return model.classes[cname].methods[meth], False
                    _, _, _, _, cfields, _ = _class_effective_fields(model, cname)
                    if meth in cfields:
                        fspecs = _extract_fun_specs_from_type(model, cfields[meth])
                        if fspecs:
                            return fspecs[0], False
                if cname.startswith("{") and cname.endswith("}"):
                    rec = _parse_inline_record(cname, allow_open=True)
                    if rec is not None and meth in rec.fields:
                        fspecs = _extract_fun_specs_from_type(model, rec.fields[meth])
                        if fspecs:
                            return fspecs[0], False
        lfn = _lookup_local_func(scope, f"{obj_text}:{meth}")
        if lfn is not None:
            return lfn, False
        return None, False

    # `a.b(...)`
    d_expr = _node_by_span(f_ast.by_kind["dot_index_expression"], callee_start, callee_end)
    if d_expr is not None and "." in callee_text:
        dot_pos = callee_text.rfind(".")
        fn_name = callee_text[dot_pos + 1 :].strip()
        if callee_text in model.functions:
            return model.functions[callee_text], False
        obj_span = _trim_span(f_ast.source_bytes, callee_start, callee_start + dot_pos)
        obj_text = _slice_text(f_ast, obj_span[0], obj_span[1]).strip() if obj_span else ""
        obj_type = (
            _infer_expr_type(model, f_ast, opaq, root, children_map, scope, obj_span[0], obj_span[1])
            if obj_span
            else None
        )
        if obj_type:
            seen_call_al: set[str] = set()
            call_queue = list(_flatten_union_parts(obj_type))
            while call_queue:
                cname = _strip_outer_parens(call_queue.pop(0)).rstrip("?")
                if not cname or cname == "nil":
                    continue
                if cname in model.aliases and cname not in seen_call_al:
                    seen_call_al.add(cname)
                    call_queue.extend(_flatten_union_parts(model.aliases[cname]))
                    continue
                if cname.startswith("__wsmod:"):
                    ws_funcs = model.workspace_modules.get(cname[len("__wsmod:") :], {})
                    if fn_name in ws_funcs:
                        spec = ws_funcs[fn_name]
                        return spec, spec.is_method
                full = f"{cname}.{fn_name}"
                if full in model.functions:
                    return model.functions[full], False
                if cname in model.classes:
                    if fn_name in model.classes[cname].methods:
                        spec = model.classes[cname].methods[fn_name]
                        return spec, True
                    _, _, _, _, cfields, _ = _class_effective_fields(model, cname)
                    if fn_name in cfields:
                        fspecs = _extract_fun_specs_from_type(model, cfields[fn_name])
                        if fspecs:
                            return fspecs[0], fspecs[0].is_method
                if cname.startswith("{") and cname.endswith("}"):
                    rec = _parse_inline_record(cname, allow_open=True)
                    if rec is not None and fn_name in rec.fields:
                        fspecs = _extract_fun_specs_from_type(model, rec.fields[fn_name])
                        if fspecs:
                            return fspecs[0], fspecs[0].is_method
        lfn = _lookup_local_func(scope, callee_text) or _lookup_local_func(scope, f"{obj_text}:{fn_name}")
        if lfn is not None:
            return lfn, lfn.is_method
        return None, False

    if callee_text in model.functions:
        return model.functions[callee_text], False
    lfn = _lookup_local_func(scope, callee_text)
    if lfn is not None:
        return lfn, False
    var_t = _lookup_var_type(scope, callee_text, call_node.start)
    if var_t is None:
        var_t = _infer_expr_type(model, f_ast, opaq, root, children_map, scope, callee_start, callee_end)
    if var_t:
        if var_t.startswith("__fnmod:"):
            fn_mod = model.functions.get(var_t[len("__fnmod:") :])
            if fn_mod is not None:
                return fn_mod, False
        if var_t.startswith("__wsfact:"):
            ws_fact = model.workspace_factories.get(var_t[len("__wsfact:") :])
            if ws_fact is not None:
                return ws_fact, False
        if var_t.startswith("__wsmod_fn:"):
            _, mod_k, fn_k = var_t.split(":", 2)
            ws_spec = model.workspace_modules.get(mod_k, {}).get(fn_k)
            if ws_spec is not None:
                return ws_spec, ws_spec.is_method
        fspecs = _extract_fun_specs_from_type(model, var_t)
        if fspecs:
            return fspecs[0], False
    return None, False


def _resolve_target_from_expr(
    model: TypeModel,
    f_ast: FileAst,
    opaq: list[AstNode],
    root: ScopeEnv,
    children_map: dict[int, list[ScopeEnv]],
    scope: ScopeEnv,
    start: int,
    end: int,
) -> tuple[CallableSpec | None, bool]:
    start, end = _unwrap_parens_span(f_ast, start, end, opaq)
    expr_text = _slice_text(f_ast, start, end).strip()
    if expr_text in model.functions:
        return model.functions[expr_text], False
    d_expr = _node_by_span(f_ast.by_kind["dot_index_expression"], start, end)
    if d_expr is not None and "." in expr_text:
        dot_pos = expr_text.rfind(".")
        fn_name = expr_text[dot_pos + 1 :].strip()
        obj_span = _trim_span(f_ast.source_bytes, start, start + dot_pos)
        obj_text = _slice_text(f_ast, obj_span[0], obj_span[1]).strip() if obj_span else ""
        obj_type = (
            _infer_expr_type(model, f_ast, opaq, root, children_map, scope, obj_span[0], obj_span[1])
            if obj_span
            else None
        )
        if obj_type:
            for alt in _split_top_level(obj_type, "|"):
                cname = alt.strip().rstrip("?")
                if cname.startswith("__wsmod:"):
                    ws_funcs = model.workspace_modules.get(cname[len("__wsmod:") :], {})
                    if fn_name in ws_funcs:
                        spec = ws_funcs[fn_name]
                        return spec, spec.is_method
                full = f"{cname}.{fn_name}"
                if full in model.functions:
                    return model.functions[full], False
                if cname in model.classes and fn_name in model.classes[cname].methods:
                    return model.classes[cname].methods[fn_name], True
                if cname.startswith("{") and cname.endswith("}"):
                    rec = _parse_inline_record(cname)
                    if rec is not None and fn_name in rec.fields:
                        fspec = _parse_fun_signature(rec.fields[fn_name])
                        if fspec is not None:
                            return fspec, fspec.is_method
        lfn = _lookup_local_func(scope, expr_text) or _lookup_local_func(scope, f"{obj_text}:{fn_name}")
        if lfn is not None:
            return lfn, lfn.is_method
    lfn = _lookup_local_func(scope, expr_text)
    if lfn is not None:
        return lfn, False
    var_t = _lookup_var_type(scope, expr_text, start)
    if var_t is None:
        var_t = _infer_expr_type(model, f_ast, opaq, root, children_map, scope, start, end)
    if var_t and var_t.startswith("__fnmod:"):
        fn_mod = model.functions.get(var_t[len("__fnmod:") :])
        if fn_mod is not None:
            return fn_mod, False
    if var_t and var_t.startswith("__wsfact:"):
        ws_fact = model.workspace_factories.get(var_t[len("__wsfact:") :])
        if ws_fact is not None:
            return ws_fact, False
    if var_t and var_t.startswith("__wsmod_fn:"):
        _, mod_k, fn_k = var_t.split(":", 2)
        ws_spec = model.workspace_modules.get(mod_k, {}).get(fn_k)
        if ws_spec is not None:
            return ws_spec, ws_spec.is_method
    return None, False


def _check_table_literal(
    model: TypeModel,
    f_ast: FileAst,
    opaq: list[AstNode],
    root: ScopeEnv,
    children_map: dict[int, list[ScopeEnv]],
    scope: ScopeEnv,
    table_node: AstNode,
    expected: ClosedResolution,
    context_label: str,
    violations: list[dict[str, Any]],
    checked_tables: set[tuple[int, int]],
) -> None:
    """Validate every field key and recursive boundary value of `table_node` against `expected`."""
    if not expected.closed_records:
        if expected.opaque_handles:
            handles = "|".join(sorted(expected.opaque_handles))
            violations.append(
                {
                    "file": f_ast.path,
                    "line": table_node.line,
                    "column": table_node.column,
                    "code": "untyped-boundary-arg",
                    "message": f"cannot pass table literal to opaque handle `{handles}` ({context_label})",
                }
            )
        return

    fields = _direct_fields_of_table(f_ast, table_node)
    parsed = [_parse_field_key_value(f_ast, fld, opaq) + (fld,) for fld in fields]
    best_errors: list[dict[str, Any]] | None = None

    for rec in expected.closed_records:
        errs: list[dict[str, Any]] = []
        present_named: set[str] = set()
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
                elif rec.int_index_type and _type_requires_check(model, rec.int_index_type):
                    _check_value_against_type(
                        model,
                        f_ast,
                        opaq,
                        root,
                        children_map,
                        scope,
                        val_span[0],
                        val_span[1],
                        rec.int_index_type,
                        f"indexed element ({rec.int_index_type}) of {context_label}",
                        errs,
                        checked_tables,
                    )
            elif key_kind == "named" and key_name is not None:
                present_named.add(key_name)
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
                    ftype = rec.fields[key_name]
                    if _type_requires_check(model, ftype):
                        eff_type = (
                            f"{ftype}|nil"
                            if (key_name in rec.optional_fields and not _strip_nil_alternatives(ftype)[1])
                            else ftype
                        )
                        _check_value_against_type(
                            model,
                            f_ast,
                            opaq,
                            root,
                            children_map,
                            scope,
                            val_span[0],
                            val_span[1],
                            eff_type,
                            f"field `{key_name}` ({ftype}) of {context_label}",
                            errs,
                            checked_tables,
                        )
        for req_field in sorted(rec.fields):
            if req_field not in rec.optional_fields and req_field not in present_named:
                errs.append(
                    {
                        "file": f_ast.path,
                        "line": table_node.line,
                        "column": table_node.column,
                        "code": "missing-fields",
                        "message": f"missing required field `{req_field}` on closed {context_label}",
                    }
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
    """Split a `binary_expression` `[start, end)` on its lowest-precedence top-level `or` / `and`."""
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
    for kw in (b"or", b"and"):
        klen = len(kw)
        last_match: tuple[int, int] | None = None
        i = start
        while i < end:
            containing = next((e for s, e in inner_opaq if s <= i < e), None)
            if containing is not None:
                i = containing
                continue
            if raw[i : i + klen] == kw:
                prev_ok = i == start or raw[i - 1 : i] in b" \t\r\n)"
                next_ok = i + klen <= end and raw[i + klen : i + klen + 1] in b" \t\r\n("
                if prev_ok and next_ok:
                    last_match = (i, i + klen)
            i += 1
        if last_match is not None:
            left = _trim_span(raw, start, last_match[0])
            right = _trim_span(raw, last_match[1], end)
            if left is not None and right is not None:
                return kw.decode("ascii"), left, right
    return None


def _falsy_types_of_expr(
    model: TypeModel,
    f_ast: FileAst,
    opaq: list[AstNode],
    span: tuple[int, int],
    inferred_type: str | None,
) -> list[str]:
    """Return falsy Lua types (`\"false\"`, `\"nil\"`) that `span` can evaluate to."""
    s, e = _unwrap_parens_span(f_ast, span[0], span[1], opaq)
    text = _slice_text(f_ast, s, e).strip()
    if text == "true" or _NUM_LITERAL_RE.match(text) or _is_string_literal(text) is not None:
        return []
    if (
        f_ast.span_map["table_constructor"].get((s, e)) is not None
        or f_ast.span_map["function_definition"].get((s, e)) is not None
    ):
        return []
    if inferred_type is not None:
        can_nil = False
        can_false = False
        seen: set[str] = set()
        queue = [_strip_outer_parens(p) for p in _split_top_level(inferred_type, "|")]
        while queue:
            alt = queue.pop(0)
            if not alt:
                continue
            if alt.endswith("?"):
                can_nil = True
                alt = _strip_outer_parens(alt[:-1])
                if not alt:
                    continue
            if alt in model.aliases:
                if alt in seen:
                    continue
                seen.add(alt)
                queue.extend(_strip_outer_parens(p) for p in _split_top_level(model.aliases[alt], "|"))
                continue
            if alt == "nil":
                can_nil = True
            elif alt in ("false", "boolean"):
                can_false = True
            elif alt == "any":
                can_nil = True
                can_false = True
        out: list[str] = []
        if can_false:
            out.append("false")
        if can_nil:
            out.append("nil")
        return out
    # Unknown/untyped expression: boolean unary/comparisons evaluate to `boolean`, others to `false | nil`.
    if text.startswith("not ") or text.startswith("not("):
        return ["false"]
    if f_ast.span_map["binary_expression"].get((s, e)) is not None and re.search(r"(?:==|~=|<=|>=|<|>)", text):
        return ["false"]
    return ["false", "nil"]


def _check_table_literal_for_type(
    model: TypeModel,
    f_ast: FileAst,
    opaq: list[AstNode],
    root: ScopeEnv,
    children_map: dict[int, list[ScopeEnv]],
    scope: ScopeEnv,
    tbl_node: AstNode,
    expected_expr: str,
    context_label: str,
    violations: list[dict[str, Any]],
    checked_tables: set[tuple[int, int]],
) -> bool:
    """Validate `tbl_node` against all closed-record and container alternatives in `expected_expr`."""
    non_nil, _ = _strip_nil_alternatives(expected_expr)
    alts = _flatten_union_parts(non_nil)
    record_alts: list[RecordShape] = []
    container_alts: list[tuple[str, Any]] = []
    opaque_handles: set[str] = set()
    visited: set[str] = set()

    def collect_alt(a: str) -> None:
        a = _strip_outer_parens(a)
        if not a:
            return
        if a in model.aliases:
            if a in visited:
                return
            visited.add(a)
            for sub in _flatten_union_parts(model.aliases[a]):
                collect_alt(sub)
            visited.remove(a)
            return
        arr_e = _extract_array_elem_type(a)
        if arr_e is not None:
            container_alts.append(("array", arr_e))
            return
        kv = _extract_map_kv_types(a)
        if kv is not None:
            container_alts.append(("map", kv))
            return
        sub_res = resolve_closed_shape(model, a)
        if sub_res.is_closed:
            record_alts.extend(sub_res.closed_records)
            opaque_handles.update(sub_res.opaque_handles)

    for a in alts:
        collect_alt(a)

    if not record_alts and not container_alts and not opaque_handles:
        return False
    if not record_alts and not container_alts and opaque_handles:
        handles = "|".join(sorted(opaque_handles))
        violations.append(
            {
                "file": f_ast.path,
                "line": tbl_node.line,
                "column": tbl_node.column,
                "code": "untyped-boundary-arg",
                "message": f"cannot pass table literal to opaque handle `{handles}` ({context_label})",
            }
        )
        return True

    fields = _direct_fields_of_table(f_ast, tbl_node)
    parsed = [_parse_field_key_value(f_ast, fld, opaq) + (fld,) for fld in fields]
    best_errs: list[dict[str, Any]] | None = None

    if record_alts:
        rec_errs: list[dict[str, Any]] = []
        _check_table_literal(
            model,
            f_ast,
            opaq,
            root,
            children_map,
            scope,
            tbl_node,
            ClosedResolution(closed_records=record_alts, opaque_handles=opaque_handles, is_closed=True),
            context_label,
            rec_errs,
            checked_tables,
        )
        if not rec_errs:
            return True
        best_errs = rec_errs

    for kind, spec in container_alts:
        errs: list[dict[str, Any]] = []
        if kind == "array":
            elem_t = spec
            for key_kind, key_name, val_span, fld_node in parsed:
                if key_kind in ("positional", "int"):
                    if _type_requires_check(model, elem_t):
                        _check_value_against_type(
                            model,
                            f_ast,
                            opaq,
                            root,
                            children_map,
                            scope,
                            val_span[0],
                            val_span[1],
                            elem_t,
                            f"array element ({elem_t}) of {context_label}",
                            errs,
                            checked_tables,
                        )
                else:
                    errs.append(
                        {
                            "file": f_ast.path,
                            "line": fld_node.line,
                            "column": fld_node.column,
                            "code": "excess-field",
                            "message": f"unexpected key `{key_name}` in array {context_label}",
                        }
                    )
        else:
            _, val_t = spec
            for key_kind, key_name, val_span, fld_node in parsed:
                if key_kind == "positional":
                    errs.append(
                        {
                            "file": f_ast.path,
                            "line": fld_node.line,
                            "column": fld_node.column,
                            "code": "excess-field",
                            "message": f"positional entry not allowed in map {context_label}",
                        }
                    )
                elif _type_requires_check(model, val_t):
                    _check_value_against_type(
                        model,
                        f_ast,
                        opaq,
                        root,
                        children_map,
                        scope,
                        val_span[0],
                        val_span[1],
                        val_t,
                        f"map entry `{key_name}` ({val_t}) of {context_label}",
                        errs,
                        checked_tables,
                    )
        if not errs:
            return True
        if best_errs is None or len(errs) < len(best_errs):
            best_errs = errs

    if best_errs:
        violations.extend(best_errs)
    return True


def _check_value_against_type(
    model: TypeModel,
    f_ast: FileAst,
    opaq: list[AstNode],
    root: ScopeEnv,
    children_map: dict[int, list[ScopeEnv]],
    scope: ScopeEnv,
    arg_start: int,
    arg_end: int,
    expected_expr: str,
    context_label: str,
    violations: list[dict[str, Any]],
    checked_tables: set[tuple[int, int]],
) -> None:
    if not _type_requires_check(model, expected_expr):
        return
    a_s, a_e = _unwrap_parens_span(f_ast, arg_start, arg_end, opaq)
    bin_split = _split_binary_or_and(f_ast, a_s, a_e, opaq)
    if bin_split is not None:
        op, left, right = bin_split
        if op == "or":
            _check_value_against_type(
                model,
                f_ast,
                opaq,
                root,
                children_map,
                scope,
                left[0],
                left[1],
                f"{expected_expr}|nil|false",
                context_label,
                violations,
                checked_tables,
            )
            _check_value_against_type(
                model, f_ast, opaq, root, children_map, scope, right[0], right[1], expected_expr, context_label, violations, checked_tables
            )
            return
        if op == "and":
            l_type = _infer_expr_type(model, f_ast, opaq, root, children_map, scope, left[0], left[1])
            falsy = _falsy_types_of_expr(model, f_ast, opaq, left, l_type)
            if all(_type_compatible(model, ft, expected_expr) for ft in falsy):
                _check_value_against_type(
                    model, f_ast, opaq, root, children_map, scope, right[0], right[1], expected_expr, context_label, violations, checked_tables
                )
                return

    tbl = _node_by_span(f_ast.by_kind["table_constructor"], a_s, a_e)
    if tbl is not None:
        if _check_table_literal_for_type(
            model, f_ast, opaq, root, children_map, scope, tbl, expected_expr, context_label, violations, checked_tables
        ):
            return

    call_node = f_ast.span_map["function_call"].get((a_s, a_e))
    if call_node is not None:
        c_args = f_ast.args_by_end.get(call_node.end)
        if c_args is not None and _slice_text(f_ast, call_node.start, c_args.start).strip() == "mare.json.array":
            arg_spans = _extract_call_arg_spans(f_ast, c_args, opaq)
            if arg_spans is not None:
                nn_exp, _ = _strip_nil_alternatives(expected_expr)
                has_arr_alt = any(
                    _extract_array_elem_type(_strip_outer_parens(p)) is not None for p in _flatten_union_parts(nn_exp)
                )
                if has_arr_alt:
                    if not arg_spans:
                        return
                    if len(arg_spans) == 1:
                        _check_value_against_type(
                            model,
                            f_ast,
                            opaq,
                            root,
                            children_map,
                            scope,
                            arg_spans[0][0],
                            arg_spans[0][1],
                            expected_expr,
                            context_label,
                            violations,
                            checked_tables,
                        )
                        return

    inferred = _infer_expr_type(model, f_ast, opaq, root, children_map, scope, a_s, a_e)
    if inferred is not None:
        if _type_compatible(model, inferred, expected_expr):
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
            "message": f"cannot prove `{snippet}` matches {context_label} ({detail})",
        }
    )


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
    checked_tables: set[tuple[int, int]],
) -> None:
    _, exp_allows_nil = _strip_nil_alternatives(param.type_expr)
    expected_t = f"{param.type_expr}|nil" if (param.optional and not exp_allows_nil) else param.type_expr
    _check_value_against_type(
        model,
        f_ast,
        opaq,
        root,
        children_map,
        scope,
        arg_start,
        arg_end,
        expected_t,
        f"parameter `{param.name}` ({param.type_expr}) of {context_label}",
        violations,
        checked_tables,
    )


def _select_matching_overload(
    model: TypeModel,
    f_ast: FileAst,
    opaq: list[AstNode],
    root: ScopeEnv,
    children_map: dict[int, list[ScopeEnv]],
    scope: ScopeEnv,
    arg_spans: list[tuple[int, int]],
    spec: CallableSpec,
    is_dot_call: bool,
) -> CallableSpec | None:
    cands = list(spec.overloads) + [spec]
    if len(cands) == 1:
        return spec
    for cand in cands:
        self_skip = 1 if (is_dot_call and cand.is_method) else 0
        actual_args = arg_spans[self_skip:]
        if not cand.has_vararg and len(actual_args) > len(cand.params):
            continue
        missing_req = any(not p.optional for p in cand.params[len(actual_args) :])
        if missing_req:
            continue
        ok = True
        for idx, param in enumerate(cand.params):
            if idx >= len(actual_args):
                break
            a_s, a_e = _unwrap_parens_span(f_ast, actual_args[idx][0], actual_args[idx][1], opaq)
            if f_ast.span_map["table_constructor"].get((a_s, a_e)) is not None:
                tmp_errs: list[dict[str, Any]] = []
                _check_arg_expr(model, f_ast, opaq, root, children_map, scope, a_s, a_e, param, "", tmp_errs, set())
                if tmp_errs:
                    ok = False
                    break
            else:
                inferred = _infer_expr_type(model, f_ast, opaq, root, children_map, scope, a_s, a_e)
                exp_t = f"{param.type_expr}|nil" if param.optional else param.type_expr
                if inferred is None or not _type_compatible(model, inferred, exp_t):
                    ok = False
                    break
        if ok:
            return cand
    return None


def _check_call_candidates(
    model: TypeModel,
    f_ast: FileAst,
    opaq: list[AstNode],
    root: ScopeEnv,
    children_map: dict[int, list[ScopeEnv]],
    scope: ScopeEnv,
    arg_spans: list[tuple[int, int]],
    spec: CallableSpec,
    is_dot_call: bool,
    callee_label: str,
    violations: list[dict[str, Any]],
    checked_tables: set[tuple[int, int]],
) -> None:
    cands = list(spec.overloads) + [spec]
    if len(cands) == 1:
        self_skip = 1 if (is_dot_call and spec.is_method) else 0
        actual_args = arg_spans[self_skip:]
        for idx, param in enumerate(spec.params):
            if idx < len(actual_args):
                _check_arg_expr(
                    model, f_ast, opaq, root, children_map, scope, actual_args[idx][0], actual_args[idx][1], param, callee_label, violations, checked_tables
                )
        return

    best_errs: list[dict[str, Any]] | None = None
    best_score: tuple[int, int] | None = None
    for cand in cands:
        self_skip = 1 if (is_dot_call and cand.is_method) else 0
        actual_args = arg_spans[self_skip:]
        arity_penalty = 1 if (not cand.has_vararg and len(actual_args) > len(cand.params)) else 0
        missing_penalty = sum(1 for p in cand.params[len(actual_args) :] if not p.optional)
        cand_errs: list[dict[str, Any]] = []
        for idx, param in enumerate(cand.params):
            if idx < len(actual_args):
                _check_arg_expr(
                    model, f_ast, opaq, root, children_map, scope, actual_args[idx][0], actual_args[idx][1], param, callee_label, cand_errs, checked_tables
                )
        score = (arity_penalty + missing_penalty, len(cand_errs))
        if score == (0, 0):
            return
        if best_score is None or score < best_score:
            best_score = score
            best_errs = cand_errs

    if best_errs:
        violations.extend(best_errs)


def _check_file_calls(
    model: TypeModel,
    f_ast: FileAst,
    opaq: list[AstNode],
    scope_info: tuple[ScopeEnv, dict[int, list[ScopeEnv]]],
    violations: list[dict[str, Any]],
    checked_tables: set[tuple[int, int]],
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
        arg_spans = _extract_call_arg_spans(f_ast, args_node, opaq)
        if arg_spans is None:
            continue

        # Handle `pcall(fn, ...)` / `xpcall(fn, errh, ...)` forwarding.
        if callee_text in ("pcall", "xpcall") and arg_spans:
            fn_offset = 1 if callee_text == "pcall" else 2
            spec, is_dot_call = _resolve_target_from_expr(
                model, f_ast, opaq, root, children_map, scope, arg_spans[0][0], arg_spans[0][1]
            )
            if spec is None:
                continue
            fn_label = _slice_text(f_ast, arg_spans[0][0], arg_spans[0][1]).strip()
            forwarded = arg_spans[fn_offset:]
            _check_call_candidates(
                model, f_ast, opaq, root, children_map, scope, forwarded, spec, is_dot_call, fn_label, violations, checked_tables
            )
            continue

        spec, is_dot_call = _resolve_call_target(model, f_ast, opaq, root, children_map, scope, call_node)
        if spec is None:
            continue
        _check_call_candidates(
            model, f_ast, opaq, root, children_map, scope, arg_spans, spec, is_dot_call, callee_text, violations, checked_tables
        )
