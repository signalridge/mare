#!/usr/bin/env python3
"""Generate the client SDKs' wire types from the RPC catalog (`mare rpc schema`).

  sdk/typescript/src/protocol.gen.ts   every built-in method, callback, notification and public event

    scripts/gen_sdk.py --mare target/debug/mare           # write
    scripts/gen_sdk.py --mare target/debug/mare --check   # fail when a generated file is stale

`Types` decides which schemas get a name; `TypeScript` renders them. A catalog that cannot be typed
(a dangling `$ref`, two types that end up with one name) stops the run instead of losing a type.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
import tomllib
from dataclasses import dataclass
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from gen_docs import default_mare, rpc_schema

ROOT = Path(__file__).resolve().parent.parent
TYPESCRIPT_OUT = "sdk/typescript/src/protocol.gen.ts"

# Schema keywords the walk descends into; `not`/`if`/`then` only constrain values and carry no type.
SCHEMA_MAPS = ("properties", "$defs")
SCHEMA_LISTS = ("oneOf", "anyOf", "allOf")
SCHEMA_SINGLES = ("items", "additionalProperties")
# Exported names the renderer writes itself; no schema type may take one.
FIXED_NAMES = (
    "BuiltinHookModes", "Callbacks", "ClientNotifications", "ErrorCode", "EventEnvelope",
    "Methods", "Notifications", "PublicEvent", "UnknownEvent",
)  # fmt: skip


class CatalogError(Exception):
    pass


def pascal(name: str) -> str:
    """`agent.prompt` -> `AgentPrompt`, `mare.LiveSession` -> `MareLiveSession`."""
    return "".join(p[0].upper() + p[1:] for p in re.split(r"[^A-Za-z0-9]+", name) if p)


def resolve_pointer(catalog: object, pointer: str) -> object:
    """The catalog node a `$ref` names: a JSON pointer from the catalog root, `~0`/`~1` escaped."""
    if not pointer.startswith("#"):
        raise CatalogError(f"unsupported non-local JSON pointer: {pointer}")
    node = catalog
    for raw in pointer[1:].split("/")[1:]:
        part = raw.replace("~1", "/").replace("~0", "~")
        if isinstance(node, dict) and part in node:
            node = node[part]
        elif isinstance(node, list) and part.isdigit() and int(part) < len(node):
            node = node[int(part)]
        else:
            raise CatalogError(f"unresolved JSON pointer {pointer!r} at segment {part!r}")
    return node


@dataclass
class Named:
    """One schema that asks for a name. `qualified` is its name when another shape wants `base`."""

    schema: object
    base: str
    qualified: str
    doc: str
    is_def: bool


class Types:
    """The named types of a catalog: `$defs` entries, titled schemas, and every params, result and
    event payload. Equal shapes share one name; different shapes that want the same name each take
    their qualified one."""

    def __init__(self, catalog: dict):
        self.catalog = catalog
        self.found: list[Named] = []
        self.visited: set[int] = set()
        self.refs: list[str] = []
        for section in ("methods", "callbacks"):
            for name, spec in sorted(catalog[section].items()):
                self.add_root(spec.get("params", True), pascal(name) + "Params")
                self.add_root(spec.get("result", True), pascal(name) + "Result")
        for section in ("notifications", "client_notifications"):
            for name, schema in sorted(catalog[section].items()):
                self.add_root(schema, pascal(name) + "Params")
        for name, spec in self.public_events():
            self.add_root(spec["data_schema"], pascal(name) + "Data", spec.get("doc", ""))
        self.walk({"$defs": catalog["envelope"].get("$defs", {})}, "Envelope")
        while self.refs:
            self.follow(self.refs.pop())
        self.names: dict[int, str] = {}
        self.aliases: dict[str, Named] = {}
        self.assign()

    def public_events(self) -> list[tuple[str, dict]]:
        return [(n, e) for n, e in sorted(self.catalog["events"].items()) if e["public"]]

    def resolve(self, schema: dict) -> object:
        return resolve_pointer(self.catalog, schema["$ref"])

    def add_root(self, schema: object, path_name: str, doc: str = "") -> None:
        title = schema.get("title") if isinstance(schema, dict) else None
        base = pascal(title) if title else path_name
        self.add(schema, base, path_name, doc, False)
        self.walk(schema, path_name)

    def add(self, schema: object, base: str, qualified: str, doc: str, is_def: bool) -> None:
        if isinstance(schema, dict):
            doc = schema.get("description") or doc
        self.found.append(Named(schema, base, qualified, doc, is_def))

    def walk(self, schema: object, owner: str) -> None:
        if not isinstance(schema, dict) or id(schema) in self.visited:
            return
        self.visited.add(id(schema))
        for name, entry in schema.get("$defs", {}).items():
            self.add(entry, pascal(name), owner + pascal(name), "", True)
        if "$ref" in schema:
            self.refs.append(schema["$ref"])
        children = [c for key in SCHEMA_MAPS for c in schema.get(key, {}).values()]
        children += [c for key in SCHEMA_LISTS for c in schema.get(key, [])]
        children += [schema[key] for key in SCHEMA_SINGLES if key in schema]
        defs = {id(entry) for entry in schema.get("$defs", {}).values()}
        for child in children:
            if isinstance(child, dict) and "title" in child and id(child) not in defs:
                base = pascal(child["title"])
                self.add(child, base, owner + base, "", False)
            self.walk(child, owner)

    def follow(self, pointer: str) -> None:
        """Name a `$defs` entry in a part of the catalog that is not walked itself."""
        target = resolve_pointer(self.catalog, pointer)
        parent, _, name = pointer.replace("~1", "/").replace("~0", "~").rpartition("/$defs/")
        if not parent or any(n.schema is target for n in self.found):
            return
        self.add(target, pascal(name), pascal(parent) + pascal(name), "", True)
        self.walk(target, pascal(parent))

    def shape(self, schema: object, above: tuple[int, ...] = ()) -> object:
        """What a type is made of, without names, docs and value constraints: `$ref`s are expanded
        and a cycle is the distance back up, so copies in different places compare equal."""
        if not isinstance(schema, dict):
            return schema
        if id(schema) in above:
            return {"cycle": len(above) - above.index(id(schema))}
        above += (id(schema),)
        out = {k: schema[k] for k in ("type", "const", "enum") if k in schema}
        if "required" in schema:
            out["required"] = sorted(schema["required"])
        if "properties" in schema:
            out["properties"] = {k: self.shape(v, above) for k, v in schema["properties"].items()}
        for key in SCHEMA_LISTS:
            if key in schema:
                out[key] = [self.shape(s, above) for s in schema[key]]
        for key in SCHEMA_SINGLES:
            if key in schema:
                out[key] = self.shape(schema[key], above)
        if "$ref" in schema:
            target = self.shape(self.resolve(schema), above)
            # a reference that only adds docs is its target
            out = {**out, "$ref": target} if out else target
        return out

    def assign(self) -> None:
        by_base: dict[str, dict[str, list[Named]]] = {}
        for named in self.found:
            shape = json.dumps(self.shape(named.schema), sort_keys=True)
            by_base.setdefault(named.base, {}).setdefault(shape, []).append(named)
        for base, shapes in by_base.items():
            for group in shapes.values():
                # a `$defs` entry refers to its parts by name; an inlined copy of it does not
                first = next((n for n in group if n.is_def), group[0])
                name = base if len(shapes) == 1 else first.qualified
                if name in self.aliases or name in FIXED_NAMES:
                    raise CatalogError(f"two different schemas are both named {name}")
                doc = first.doc or next((n.doc for n in group if n.doc), "")
                self.aliases[name] = Named(first.schema, base, name, doc, first.is_def)
                self.names.update((id(n.schema), name) for n in group if isinstance(n.schema, dict))


def literal(value: object) -> str:
    return json.dumps(value, ensure_ascii=False)


def ts_key(key: str) -> str:
    return key if re.fullmatch(r"[A-Za-z_$][A-Za-z0-9_$]*", key) else literal(key)


def ts_doc(text: str, pad: str = "") -> list[str]:
    lines = text.replace("*/", "*\\/").strip().splitlines()
    if len(lines) < 2:
        return [f"{pad}/** {line} */" for line in lines]
    return [f"{pad}/**", *(f"{pad} * {line}".rstrip() for line in lines), f"{pad} */"]


def ts_union(parts: list[str]) -> str:
    unique = [p for p in dict.fromkeys(parts) if p != "never"]
    if "unknown" in unique:
        return "unknown"
    return " | ".join(unique) or "never"


def ts_intersection(parts: list[str]) -> str:
    unique = [p for p in dict.fromkeys(parts) if p != "unknown"]
    if len(unique) < 2:
        return "".join(unique) or "unknown"
    return " & ".join(f"({p})" if " | " in p else p for p in unique)


class TypeScript:
    PRIMITIVES = {
        "string": "string", "integer": "number", "number": "number",
        "boolean": "boolean", "null": "null",
    }  # fmt: skip

    def __init__(self, types: Types):
        self.types = types

    def type(self, schema: object, pad: str = "", inlined: tuple[int, ...] = ()) -> str:
        """The TypeScript type of a schema where it is used: its name when it has one."""
        if isinstance(schema, dict) and (name := self.types.names.get(id(schema))):
            return name
        return self.body(schema, pad, inlined)

    def body(self, schema: object, pad: str = "", inlined: tuple[int, ...] = ()) -> str:
        if schema is False:
            return "never"
        if not isinstance(schema, dict):
            return "unknown"
        if id(schema) in inlined:
            return "unknown"  # a cycle that no `$defs` entry or title names
        inlined += (id(schema),)
        parts = []
        if "$ref" in schema:
            parts.append(self.type(self.types.resolve(schema), pad, inlined))
        if "const" in schema:
            parts.append(literal(schema["const"]))
        elif "enum" in schema:
            parts.append(ts_union([literal(v) for v in schema["enum"]]))
        else:
            parts.append(self.typed(schema, pad, inlined))
        for key in ("oneOf", "anyOf"):
            if key in schema:
                parts.append(ts_union([self.type(s, pad, inlined) for s in schema[key]]))
        parts += [self.type(s, pad, inlined) for s in schema.get("allOf", [])]
        return ts_intersection(parts)

    def typed(self, schema: dict, pad: str, inlined: tuple[int, ...]) -> str:
        """The part of a schema that `type`, `properties` and `items` describe."""
        kinds = schema.get("type")
        if kinds is None:
            is_object = "properties" in schema or "additionalProperties" in schema
            kinds = "object" if is_object else "array" if "items" in schema else []
        out = []
        for kind in [kinds] if isinstance(kinds, str) else kinds:
            if kind == "object":
                out.append(self.object(schema, pad, inlined))
            elif kind == "array":
                out.append(f"Array<{self.type(schema.get('items', True), pad, inlined)}>")
            else:
                out.append(self.PRIMITIVES[kind])
        return ts_union(out) if out else "unknown"

    def object(self, schema: dict, pad: str, inlined: tuple[int, ...]) -> str:
        extra = schema.get("additionalProperties")
        # a required key without a schema may hold anything
        props = {**schema.get("properties", {})}
        props.update((key, True) for key in schema.get("required", []) if key not in props)
        if not props:
            value = "unknown" if extra is None else self.type(extra, pad, inlined)
            return f"Record<string, {value}>"
        inner = pad + "  "
        lines = ["{"]
        for key, prop in props.items():
            if isinstance(prop, dict):
                lines += ts_doc(prop.get("description", ""), inner)
            optional = "" if key in schema.get("required", []) else "?"
            lines.append(f"{inner}{ts_key(key)}{optional}: {self.type(prop, inner, inlined)};")
        if extra:
            # TypeScript checks the named keys against the index signature too, so it stays open
            lines.append(f"{inner}[key: string]: unknown;")
        return "\n".join([*lines, pad + "}"])

    def interface(self, name: str, doc: str, entries: list[tuple[str, str, str]]) -> list[str]:
        out = [*ts_doc(doc), f"export interface {name} {{"]
        for key, entry_doc, value in entries:
            out += [*ts_doc(entry_doc, "  "), f"  {ts_key(key)}: {value};"]
        return [*out, "}", ""]

    def calls(self, section: str) -> list[tuple[str, str, str]]:
        """Methods or callbacks: a name and the types of its params and result."""
        out = []
        for name, spec in sorted(self.types.catalog[section].items()):
            params = self.root(spec.get("params", True), pascal(name) + "Params")
            result = self.root(spec.get("result", True), pascal(name) + "Result")
            doc = spec.get("description", "")
            out.append((name, doc, f"{{ params: {params}; result: {result} }}"))
        return out

    def root(self, schema: object, path_name: str) -> str:
        """The name of a params, result or payload (a boolean schema is named by its path only)."""
        return self.types.names.get(id(schema), path_name)

    def params(self, section: str) -> list[tuple[str, str, str]]:
        return [
            (name, "", self.root(schema, pascal(name) + "Params"))
            for name, schema in sorted(self.types.catalog[section].items())
        ]

    def events(self) -> list[str]:
        envelope = self.types.catalog["notifications"]["event"]
        fields = {k: v for k, v in envelope["properties"].items() if k not in ("type", "data")}
        # `seq` has a default for old writers; mare always sends it
        fields = {"type": "object", "properties": fields, "required": ["seq"]}
        out = [
            "/** Fields every event carries next to `type` and `data`. */",
            f"export type EventEnvelope = {self.body(fields)};",
            "",
            "/** Every built-in event that mare streams to clients, told apart by `type`. */",
            "export type PublicEvent =",
        ]
        for name, spec in self.types.public_events():
            data = self.root(spec["data_schema"], pascal(name) + "Data")
            out.append(f"  | (EventEnvelope & {{ type: {literal(name)}; data: {data} }})")
        out[-1] += ";"
        return [
            *out,
            "",
            "/** An event this SDK has no type for: from a plugin, or from a newer mare. */",
            "export type UnknownEvent = EventEnvelope & { type: string; data: unknown };",
            "",
        ]

    def render(self, mare_version: str) -> str:
        catalog = self.types.catalog
        out = [
            "// Generated by scripts/gen_sdk.py from `mare rpc schema`. Do not edit: run `just sdk-gen`.",
            "",
            "/** The RPC protocol version these types describe. */",
            f"export const PROTOCOL_VERSION = {literal(catalog['protocol_version'])};",
            "/** The mare version these types were generated from. */",
            f"export const MARE_VERSION = {literal(mare_version)}; // x-release-please-version",
            "",
        ]
        out += self.interface("Methods", "Client to mare requests.", self.calls("methods"))
        out += self.interface(
            "Callbacks", "mare to client requests; the client answers each one.", self.calls("callbacks")
        )
        out += self.interface(
            "Notifications", "mare to client notifications and their params.", self.params("notifications")
        )
        out += self.interface(
            "ClientNotifications",
            "Client to mare notifications and their params.",
            self.params("client_notifications"),
        )
        out += self.events()
        out += self.interface(
            "BuiltinHookModes",
            "Dispatch mode of each built-in event. Only a typing hint: the `mode` that arrives with a\n"
            "`callback.call` decides how the answer is read.",
            [(name, "", literal(spec["mode"])) for name, spec in sorted(catalog["events"].items())],
        )
        codes = set(catalog["errors"])
        codes.update(code for spec in catalog["methods"].values() for code in spec.get("errors", []))
        out += [
            "/** `error.data.code`. A service's own codes are `<service>.<name>`. */",
            "export type ErrorCode =",
            *(f"  | {literal(code)}" for code in sorted(codes)),
            "  | `${string}.${string}`;",
            "",
        ]
        for name, named in sorted(self.types.aliases.items()):
            out += [*ts_doc(named.doc), f"export type {name} = {self.body(named.schema)};", ""]
        return "\n".join(out)


def mare_version() -> str:
    cargo = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))
    return cargo["workspace"]["package"]["version"]


def generate(catalog: dict, version: str) -> dict[str, str]:
    """Generated files: path relative to the repository -> content."""
    return {TYPESCRIPT_OUT: TypeScript(Types(catalog)).render(version)}


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    ap.add_argument("--mare", default=default_mare(), help="mare binary that prints the catalog")
    ap.add_argument(
        "--check", action="store_true", help="do not write; exit 1 when a generated file differs"
    )
    args = ap.parse_args(argv)
    stale = []
    for rel, content in generate(rpc_schema(args.mare), mare_version()).items():
        path = ROOT / rel
        if not args.check:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content, encoding="utf-8")
        elif not path.exists() or path.read_text(encoding="utf-8") != content:
            stale.append(rel)
    if stale:
        print("stale generated SDK files (run just sdk-gen):", *stale, sep="\n  ", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
