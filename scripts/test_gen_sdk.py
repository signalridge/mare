"""Self-test of scripts/gen_sdk.py: how catalog schemas become TypeScript types, and that --check
reports a stale file without writing it."""

import io
import sys
import tempfile
import unittest
from contextlib import redirect_stderr
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
import gen_sdk  # noqa: E402


def catalog(**sections):
    """The smallest catalog the generator accepts, with `sections` on top."""
    return {
        "protocol_version": "9.1",
        "methods": {},
        "callbacks": {},
        "notifications": {"event": {"title": "EventParams", "type": "object", "properties": {}}},
        "client_notifications": {},
        "events": {},
        "envelope": {},
        "errors": {},
        **sections,
    }


def method(params, result=True):
    return {"params": params, "result": result}


def obj(**properties):
    return {"type": "object", "properties": properties, "required": sorted(properties)}


def render(**sections):
    return gen_sdk.generate(catalog(**sections), "1.2.3")[gen_sdk.TYPESCRIPT_OUT]


def render_py(**sections):
    return gen_sdk.generate(catalog(**sections), "1.2.3")[gen_sdk.PYTHON_OUT]


class SchemaTests(unittest.TestCase):
    def alias(self, name, text):
        """The generated declaration of one type, on one line."""
        declaration = text[text.index(f"export type {name} = ") :].split("\n\n", 1)[0]
        return " ".join(declaration.split())

    def params(self, schema):
        return self.alias("XYParams", render(methods={"x.y": method(schema)}))

    # mare-web scripts/gen-rpc-types.test.ts:23 (resolvePointer rejects invalid pointers)
    def test_a_ref_that_cannot_be_resolved_stops_the_run(self):
        for ref, message in (
            ("#/missing/segment", "unresolved JSON pointer"),
            ("relative/path", "unsupported non-local JSON pointer"),
        ):
            with self.assertRaisesRegex(gen_sdk.CatalogError, message):
                self.params(obj(a={"$ref": ref}))

    def test_refs_resolve_across_the_catalog_with_escaped_segments(self):
        text = render(
            methods={"x.y": method(obj(a={"$ref": "#/headless/a~1b/$defs/Til~0de"}))},
            headless={"a/b": {"$defs": {"Til~de": obj(n={"type": "integer"})}}},
        )
        self.assertEqual(self.alias("XYParams", text), "export type XYParams = { a: TilDe; };")
        self.assertEqual(self.alias("TilDe", text), "export type TilDe = { n: number; };")

    def nested_defs(self, *shapes):
        """One method per shape; each result has its own `$defs` entry called Caps."""
        return render(
            methods={
                f"m{i}": method(
                    True,
                    {**obj(c={"$ref": f"#/methods/m{i}/result/$defs/Caps"}), "$defs": {"Caps": shape}},
                )
                for i, shape in enumerate(shapes)
            }
        )

    def test_equal_nested_defs_share_one_name(self):
        text = self.nested_defs(
            {**obj(a={"type": "string"}), "description": "One."}, obj(a={"type": "string"})
        )
        self.assertEqual(text.count("export type Caps = "), 1)
        for name in ("M0Result", "M1Result"):
            self.assertEqual(self.alias(name, text), f"export type {name} = {{ c: Caps; }};")

    def test_different_nested_defs_with_one_name_are_told_apart_by_owner(self):
        text = self.nested_defs(obj(a={"type": "string"}), obj(a={"type": "number"}))
        self.assertNotIn("export type Caps = ", text)
        self.assertEqual(self.alias("M0Result", text), "export type M0Result = { c: M0ResultCaps; };")
        self.assertEqual(
            self.alias("M1ResultCaps", text), "export type M1ResultCaps = { a: number; };"
        )

    def test_boolean_schemas_and_annotations(self):
        schema = {
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "$comment": "not for clients",
            **obj(any=True, none=False),
        }
        text = render(methods={"x.y": method(schema)})
        self.assertEqual(
            self.alias("XYParams", text), "export type XYParams = { any: unknown; none: never; };"
        )
        self.assertNotIn("not for clients", text)
        self.assertNotIn("json-schema.org", text)

    def test_recursion_is_typed_through_the_name_and_only_an_unnamed_cycle_is_unknown(self):
        ref = {"$ref": "#/methods/x.y/params/$defs/Node"}
        node = {"type": "object", "properties": {"kids": {"type": "array", "items": ref}}}
        text = render(methods={"x.y": method({**obj(root=ref), "$defs": {"Node": node}})})
        self.assertEqual(self.alias("Node", text), "export type Node = { kids?: Array<Node>; };")

        cycle = {"$ref": "#/methods/x.y/params/properties/a"}
        self.assertEqual(
            self.params(obj(a={"type": "array", "items": cycle})),
            "export type XYParams = { a: Array<unknown>; };",
        )

    def test_unions_nullable_types_and_intersections(self):
        text_item = obj(type={"const": "text"}, text={"type": "string"})
        image_item = obj(type={"const": "image"})
        item = '{ type: "text"; text: string; } | { type: "image"; }'
        for schema, expected in (
            ({"oneOf": [text_item, image_item]}, item),
            ({"anyOf": [{"enum": ["a", "b"]}, {"type": "null"}]}, '"a" | "b" | null'),
            (
                {"type": ["array", "null"], "items": {"type": ["string", "null"]}},
                "Array<string | null> | null",
            ),
            # the `event` notification: envelope fields next to a union in `allOf`
            (
                {**obj(seq={"type": "integer"}), "allOf": [{"oneOf": [text_item, image_item]}]},
                f"{{ seq: number; }} & ({item})",
            ),
        ):
            self.assertEqual(self.params(schema), f"export type XYParams = {expected};")

    def test_open_and_closed_objects(self):
        for extra, expected in (
            ({"type": "integer"}, "Record<string, number>"),
            (False, "Record<string, never>"),
        ):
            schema = {"type": "object", "additionalProperties": extra}
            self.assertEqual(self.params(schema), f"export type XYParams = {expected};")
        self.assertEqual(
            self.params({**obj(a={"type": "string"}), "additionalProperties": True}),
            "export type XYParams = { a: string; [key: string]: unknown; };",
        )

    # Codex sdk/python/tests/test_contract_generation.py:156 (every notification has its payload type)
    def test_every_public_event_is_in_the_union_with_its_payload(self):
        def event(public, schema):
            return {"public": public, "mode": "emit", "data_schema": schema}

        text = render(
            events={
                "a/done": event(True, obj(n={"type": "integer"})),
                "b/done": event(True, {**obj(s={"type": "string"}), "title": "BDone"}),
                "c/internal": event(False, obj(secret={"type": "string"})),
            }
        )
        union = self.alias("UnknownEvent", text)
        union = text[text.index("export type PublicEvent") : text.index("export type UnknownEvent")]
        self.assertIn('{ type: "a/done"; data: ADoneData }', union)
        self.assertIn('{ type: "b/done"; data: BDone }', union)
        self.assertNotIn("c/internal", union)
        self.assertEqual(self.alias("ADoneData", text), "export type ADoneData = { n: number; };")


class PythonEmitterTests(unittest.TestCase):
    def exec_module(self, source):
        import types

        name = "_protocol_gen_test"
        mod = types.ModuleType(name)
        sys.modules[name] = mod
        self.addCleanup(sys.modules.pop, name, None)
        exec(compile(source, "<_protocol_gen.py>", "exec"), mod.__dict__)
        return mod.__dict__

    def test_python_keywords_and_non_identifiers_use_functional_typed_dict(self):
        schema = {
            "type": "object",
            "properties": {
                "from": {"type": "string"},
                "class": {"type": "integer"},
                "a-b": {"type": "boolean"},
                "normal": {"type": "string"},
            },
            "required": ["from", "normal"],
        }
        text = render_py(methods={"x.y": method(schema)})
        ns = self.exec_module(text)
        import typing

        hints = typing.get_type_hints(ns["XYParams"], ns, include_extras=True)
        self.assertEqual(set(hints), {"from", "class", "a-b", "normal"})
        self.assertEqual(hints["from"], str)
        self.assertEqual(typing.get_origin(hints["class"]), typing.NotRequired)
        self.assertEqual(typing.get_origin(hints["a-b"]), typing.NotRequired)
        self.assertEqual(ns["XYParams"].__required_keys__, frozenset({"from", "normal"}))
        self.assertEqual(ns["XYParams"].__optional_keys__, frozenset({"class", "a-b"}))

    def test_python_boolean_schemas_recursion_and_unions(self):
        ref = {"$ref": "#/methods/x.y/params/$defs/Node"}
        node = {
            "type": "object",
            "properties": {
                "kids": {"type": "array", "items": ref},
                "any": True,
                "none": False,
                "maybe": {"type": ["string", "null"]},
            },
        }
        text = render_py(
            methods={"x.y": method({**obj(root=ref), "$defs": {"Node": node}})},
            events={
                "a/done": {"public": True, "mode": "emit", "data_schema": obj(n={"type": "integer"})},
                "c/internal": {"public": False, "mode": "policy", "data_schema": obj()},
            },
        )
        ns = self.exec_module(text)
        import typing

        node_hints = typing.get_type_hints(ns["Node"], ns, include_extras=True)
        self.assertEqual(typing.get_origin(node_hints["any"]), typing.NotRequired)
        self.assertEqual(typing.get_args(node_hints["none"]), (typing.Never,))
        self.assertIn("a/done", typing.get_type_hints(ns["BuiltinHookModes"], ns))
        self.assertIn("c/internal", typing.get_type_hints(ns["BuiltinHookModes"], ns))
        self.assertEqual(ns["PublicEvent"].__forward_arg__, "ADoneEvent") if isinstance(ns["PublicEvent"], typing.ForwardRef) else self.assertEqual(ns["PublicEvent"], "ADoneEvent")

    def test_python_builtin_type_name_collision_uses_functional_form(self):
        text = render_py(methods={"x.y": method(obj(str={"type": "string"}, list={"type": "integer"}))})
        ns = self.exec_module(text)
        import typing

        hints = typing.get_type_hints(ns["XYParams"], ns)
        self.assertEqual(hints["str"], str)
        self.assertEqual(hints["list"], int)

    def test_python_base_object_intersected_with_union_distributes(self):
        event_schema = {
            "type": "object",
            "properties": {"seq": {"type": "integer"}, "type": {"type": "string"}},
            "required": ["seq", "type"],
            "allOf": [
                {
                    "oneOf": [
                        obj(type={"const": "a"}, val={"type": "string"}),
                        obj(type={"const": "b"}, count={"type": "integer"}),
                    ]
                }
            ],
        }
        text = render_py(notifications={"event": event_schema})
        ns = self.exec_module(text)
        import typing

        arms = typing.get_args(ns["EventParams"])
        self.assertEqual(len(arms), 2)
        for arm in arms:
            cls = ns[arm.__forward_arg__]
            hints = typing.get_type_hints(cls, ns)
            self.assertEqual(hints["seq"], int)

    def test_python_output_is_deterministic_and_excludes_secrets_in_check(self):
        a = render_py(methods={"b.m": method(True), "a.m": method(True)})
        b = render_py(methods={"a.m": method(True), "b.m": method(True)})
        self.assertEqual(a, b)


class CheckTests(unittest.TestCase):
    # mare-web scripts/gen-rpc-types.test.ts:13,33 (in sync passes; drift fails and writes nothing)
    def test_check_reports_a_stale_file_without_writing_it(self):
        def run(schema, *args):
            with patch.object(gen_sdk, "rpc_schema", lambda _mare: schema):
                with redirect_stderr(io.StringIO()) as err:
                    return gen_sdk.main(["--mare", "mare", *args]), err.getvalue()

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "Cargo.toml").write_text('[workspace.package]\nversion = "1.2.3"\n')
            ts_out = root / gen_sdk.TYPESCRIPT_OUT
            py_out = root / gen_sdk.PYTHON_OUT
            with patch.object(gen_sdk, "ROOT", root):
                self.assertEqual(run(catalog(), "--check")[0], 1)
                self.assertFalse(ts_out.exists())
                self.assertFalse(py_out.exists())
                self.assertEqual(run(catalog())[0], 0)
                ts_written = ts_out.read_text(encoding="utf-8")
                py_written = py_out.read_text(encoding="utf-8")
                self.assertEqual(run(catalog(), "--check"), (0, ""))
                code, err = run(catalog(protocol_version="9.2"), "--check")
                self.assertEqual(code, 1)
                self.assertIn(gen_sdk.TYPESCRIPT_OUT, err)
                self.assertIn(gen_sdk.PYTHON_OUT, err)
                self.assertEqual(ts_out.read_text(encoding="utf-8"), ts_written)
                self.assertEqual(py_out.read_text(encoding="utf-8"), py_written)
                # Removing only the Python file also fails --check without rewriting it.
                py_out.unlink()
                code, err = run(catalog(), "--check")
                self.assertEqual(code, 1)
                self.assertIn(gen_sdk.PYTHON_OUT, err)
                self.assertFalse(py_out.exists())


if __name__ == "__main__":
    unittest.main()
