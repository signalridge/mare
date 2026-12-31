#!/usr/bin/env python3
"""Integrity of the built-in interface translations (the catalogs of `locale-default`).

The English source text is the key, so an edited English text silently loses its translations.
For every text a first-party source translates:

  * Lua: the literal argument of `T"..."`, `T("...")`, `T('...')`, `T([[...]])` in a file with
    `local T = mare.i18n.bind("<ns>")`;
  * Rust: the literal first argument of `.tr("...")` / `.trf("...",` (namespace `core`);

each shipped locale must have an entry. A catalog key no source uses is an error too, and so are
a translation with other `{placeholders}` or `/commands` than its key, and zero-width characters
(U+200B, U+FEFF). Text that is not wrapped yet is not reported.

  check_i18n.py              check (just lint, accept.sh, CI lint jobs)
  check_i18n.py --self-test
"""

from __future__ import annotations

import re
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PLUGINS = Path("crates/mare-plugin/preset/plugins")
CATALOGS = PLUGINS / "lua/locale-default"
LOCALES = {"zh-CN": "zh_CN", "ja": "ja"}

LUA_BIND = re.compile(r"""^\s*local T = mare\.i18n\.bind\(["']([\w-]+)["']\)""", re.M)
LUA_CALL = re.compile(
    r"""(?<![\w.:])T\s*\(?\s*(?:"((?:[^"\\\n]|\\.)*)"|'((?:[^'\\\n]|\\.)*)'|\[\[(.*?)\]\])""", re.S
)
RUST_CALL = re.compile(r"""\.trf?\(\s*"((?:[^"\\]|\\.)*)\"""", re.S)
RUST_TESTS = re.compile(r"^#\[cfg\(test\)\]\s*\n(?:#\[.*\]\s*\n)*mod \w+ \{", re.M)
RUST_CORE_ACTION = re.compile(
    r"""(?:(?:declining_|essential_)?act\(\s*"[^"]+"\s*,\s*"((?:[^"\\]|\\.)*)"|\bdesc:\s*"((?:[^"\\]|\\.)*)")"""
)
LUA_DESC = re.compile(r"""\bdesc\s*=\s*(?:"((?:[^"\\\n]|\\.)*)"|'((?:[^'\\\n]|\\.)*)')""")
LUA_CMD_DESC = re.compile(r"""\bdescription\s*=\s*(?:"((?:[^"\\\n]|\\.)*)"|'((?:[^'\\\n]|\\.)*)')""")
LUA_CMD_DESC_ID = re.compile(r"""\bdescription\s*=\s*([A-Z_][A-Z0-9_]*)\b""")
LUA_LOCAL_STR = re.compile(r"""\blocal\s+([A-Z_][A-Z0-9_]*)\s*=\s*(?:"((?:[^"\\\n]|\\.)*)"|'((?:[^'\\\n]|\\.)*)')""")
LUA_PLUGIN_NAME = re.compile(r"""^\s*name\s*=\s*["']([\w-]+)["']""", re.M)
LUA_CONFIG_SCHEMA = re.compile(r"""\bconfig_schema\s*=\s*\{""")
LUA_CMD_REG = re.compile(r"""(?:commands:register|\breg)\(\s*(?:"[^"]+"|\w+)\s*,\s*\{""")
LUA_KEYMAP_ACT = re.compile(r"""(?:keymap\.action|ui:action)\s*\(""")
LUA_REG_ED_ACT = re.compile(r"""(?<!function\s)register_editor_action\s*\(""")
ENTRY = re.compile(
    r"""^\t\[(?:"((?:[^"\\]|\\.)*)"|'((?:[^'\\]|\\.)*)')\] = (?:"((?:[^"\\]|\\.)*)"|'((?:[^'\\]|\\.)*)'),$"""
)
PLACEHOLDER = re.compile(r"\{\w+\}")
COMMAND = re.compile(r"(?<![\w./])/[a-z][\w-]*")
ZERO_WIDTH = re.compile("[\u200b\ufeff]")


def unescape(text: str) -> str:
    """Quotes, backslashes and newlines, and Rust's line continuation."""
    text = re.sub(r"\\\n\s*", "", text)
    return re.sub(r"\\(.)", lambda m: {"n": "\n", "t": "\t"}.get(m[1], m[1]), text)


def _balanced_slice(text: str, open_end: int, opener: str = "{", closer: str = "}") -> str:
    """Return text inside a balanced delimiter starting right after the opening delimiter."""
    i, depth = open_end, 1
    in_str = None
    while i < len(text) and depth > 0:
        ch = text[i]
        if in_str:
            if ch == "\\":
                i += 2
                continue
            if ch == in_str:
                in_str = None
        else:
            if ch in ('"', "'"):
                in_str = ch
            elif ch == opener:
                depth += 1
            elif ch == closer:
                depth -= 1
        i += 1
    return text[open_end : i - 1]


def _plugin_ns(root: Path, path: Path, text: str) -> str | None:
    rel = path.relative_to(root / PLUGINS)
    parts = rel.parts
    if len(parts) == 1:
        m = LUA_PLUGIN_NAME.search(text)
        return m[1] if m else path.stem
    if parts[0] == "lua" and len(parts) >= 2:
        if parts[1] in ("locale-default", "mare_lib"):
            return None
        return parts[1]
    return None


def source_keys(root: Path) -> dict[tuple[str, str], str]:
    """(namespace, English text) -> the first file that uses it."""
    keys: dict[tuple[str, str], str] = {}
    lua_files = sorted(
        list((root / PLUGINS).rglob("*.lua")) + list((root / "crates/mare-plugin/preset").glob("*.lua"))
    )
    for path in lua_files:
        text = path.read_text(encoding="utf-8")
        rel = str(path.relative_to(root))
        bind = LUA_BIND.search(text)
        if bind:
            for m in LUA_CALL.finditer(text):
                key = m[3] if m[3] is not None else unescape(m[1] if m[1] is not None else m[2])
                keys.setdefault((bind[1], key), rel)
        if not path.is_relative_to(root / PLUGINS):
            continue
        ns = _plugin_ns(root, path, text)
        if not ns:
            continue
        # Command descriptions (translated on read by commands/registry.lua).
        const_strs = {
            cm[1]: unescape(cm[2] if cm[2] is not None else cm[3]) for cm in LUA_LOCAL_STR.finditer(text)
        }
        for m in LUA_CMD_REG.finditer(text):
            body = _balanced_slice(text, m.end(), "{", "}")
            for dm in LUA_CMD_DESC.finditer(body):
                raw = dm[1] if dm[1] is not None else dm[2]
                # Skip concatenated prefixes (e.g. `description = "foo " .. x`).
                after = body[dm.end() :].lstrip()
                if after.startswith(".."):
                    continue
                keys.setdefault((ns, unescape(raw)), rel)
            for im in LUA_CMD_DESC_ID.finditer(body):
                val = const_strs.get(im[1])
                if val is not None:
                    keys.setdefault((ns, val), rel)
        # Plugin option descriptions in config_schema (translated on read in /config).
        for m in LUA_CONFIG_SCHEMA.finditer(text):
            body = _balanced_slice(text, m.end(), "{", "}")
            for dm in LUA_DESC.finditer(body):
                raw = dm[1] if dm[1] is not None else dm[2]
                keys.setdefault((ns, unescape(raw)), rel)
        # Lua keymap action descriptions (translated on read in key help / /hotkeys).
        for m in LUA_KEYMAP_ACT.finditer(text):
            body = _balanced_slice(text, m.end(), "(", ")")
            for dm in LUA_DESC.finditer(body):
                raw = dm[1] if dm[1] is not None else dm[2]
                keys.setdefault((ns, unescape(raw)), rel)
        for m in LUA_REG_ED_ACT.finditer(text):
            body = _balanced_slice(text, m.end(), "(", ")")
            lm = re.search(r""",\s*(?:"((?:[^"\\\n]|\\.)*)"|'((?:[^'\\\n]|\\.)*)')\s*$""", body.rstrip())
            if lm:
                raw = lm[1] if lm[1] is not None else lm[2]
                keys.setdefault((ns, unescape(raw)), rel)
        for m in re.finditer(r"""(?<!function\s)\breg_side\(\s*"[^"]+"\s*,\s*"((?:[^"\\\n]|\\.)*)"\s*\)""", text):
            keys.setdefault((ns, unescape(m[1])), rel)
    # Core option descriptions (translated on read in /config).
    config_preset = root / "crates/mare-config/preset"
    if config_preset.is_dir():
        for path in sorted(config_preset.glob("config_api*.lua")):
            text = path.read_text(encoding="utf-8")
            rel = str(path.relative_to(root))
            for m in LUA_DESC.finditer(text):
                raw = m[1] if m[1] is not None else m[2]
                keys.setdefault(("core", unescape(raw)), rel)
        introspect = config_preset / "config_introspect.lua"
        if introspect.is_file():
            rel = str(introspect.relative_to(root))
            text = introspect.read_text(encoding="utf-8")
            if "Whether this plugin slot is active." in text:
                keys.setdefault(("core", "Whether this plugin slot is active."), rel)
    # Core keymap action descriptions (translated on read in key help / /hotkeys).
    keymap_rs = root / "crates/mare-shared/src/keymap_contexts.rs"
    if keymap_rs.is_file():
        rel = str(keymap_rs.relative_to(root))
        text = keymap_rs.read_text(encoding="utf-8")
        tests = RUST_TESTS.search(text)
        for m in RUST_CORE_ACTION.finditer(text[: tests.start()] if tests else text):
            raw = m[1] if m[1] is not None else m[2]
            keys.setdefault(("core", unescape(raw)), rel)
    for path in sorted((root / "crates").glob("*/src/**/*.rs")):
        if path.stem.endswith("tests"):
            continue
        text = path.read_text(encoding="utf-8")
        tests = RUST_TESTS.search(text)
        for m in RUST_CALL.finditer(text[: tests.start()] if tests else text):
            keys.setdefault(("core", unescape(m[1])), str(path.relative_to(root)))
    return keys


def check(root: Path) -> list[str]:
    errors: list[str] = []
    used = source_keys(root)
    for locale, directory in LOCALES.items():
        translated = set()
        for path in sorted((root / CATALOGS / directory).glob("*.lua")):
            ns, rel = path.stem, path.relative_to(root)
            for number, line in enumerate(path.read_text(encoding="utf-8").splitlines(), 1):
                at = f"{rel}:{number}"
                if ZERO_WIDTH.search(line):
                    errors.append(f"{at}: zero-width character")
                entry = ENTRY.match(line)
                if not entry:
                    if line.startswith("\t") and not line.startswith("\t--"):
                        errors.append(f'{at}: write one `["English"] = "translation",` per line')
                    continue
                key = unescape(entry[1] if entry[1] is not None else entry[2])
                value = unescape(entry[3] if entry[3] is not None else entry[4])
                translated.add((ns, key))
                if (ns, key) not in used:
                    errors.append(f"{at}: no source translates {key!r} in `{ns}`")
                for what, pattern in (("placeholders", PLACEHOLDER), ("commands", COMMAND)):
                    if set(pattern.findall(key)) != set(pattern.findall(value)):
                        errors.append(f"{at}: {what} differ from the key {key!r}")
        for ns, key in sorted(used.keys() - translated):
            errors.append(f"{used[ns, key]}: no {locale} translation of {key!r} in `{ns}`")
    return errors


class SelfTest(unittest.TestCase):
    def errors(self, zh: str, ja: str = "", lua: str = "", rust: str = "") -> list[str]:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            files = {
                PLUGINS / "demo.lua": 'local T = mare.i18n.bind("core")\n' + lua,
                Path("crates/x/src/lib.rs"): rust,
                CATALOGS / "zh_CN/core.lua": "return {\n" + zh + "}\n",
                CATALOGS / "ja/core.lua": "return {\n" + (ja or zh) + "}\n",
            }
            for path, text in files.items():
                (root / path).parent.mkdir(parents=True, exist_ok=True)
                (root / path).write_text(text, encoding="utf-8")
            return check(root)

    def assert_reports(self, errors: list[str], *parts: str) -> None:
        self.assertEqual(len(errors), len(parts), errors)
        for error, part in zip(errors, parts):
            self.assertIn(part, error)

    def test_every_call_form_is_a_source_key(self) -> None:
        zh = (
            "".join(f'\t["{key}"] = "x",\n' for key in ("a", 'b \\"q\\"', "c", "d", "e f", "g"))
            + """\t['h "q"'] = 'y "q"',\n"""
        )
        lua = """T"a" T("b \\"q\\"") T('c', {}) T([[d]]) T('h "q"') FOOT("z") x.T("z")\n"""
        rust = 'tx.tr(\n    "e \\\n     f",\n); tx.trf("g", &[]);\n#[cfg(test)]\nmod tests {\n x.tr("z")\n}\n'
        self.assertEqual(self.errors(zh, lua=lua, rust=rust), [])

    def test_missing_translation(self) -> None:
        self.assert_reports(self.errors('\t["a"] = "x",\n', ja="\t-- none\n", lua='T"a"'), "no ja translation of 'a'")

    def test_orphan(self) -> None:
        self.assert_reports(self.errors('\t["a"] = "x",\n'), *["no source translates 'a'"] * 2)

    def test_placeholders(self) -> None:
        self.assert_reports(self.errors('\t["{n} a"] = "x {m}",\n', lua='T"{n} a"'), *["placeholders differ"] * 2)

    def test_commands(self) -> None:
        zh = '\t["run /undo in a/b"] = "x /redo a/b",\n'
        self.assert_reports(self.errors(zh, lua='T"run /undo in a/b"'), *["commands differ"] * 2)

    def test_zero_width(self) -> None:
        self.assert_reports(self.errors('\t["a"] = "x\u200b",\n', lua='T"a"'), *["zero-width"] * 2)

    def test_unreadable_entry(self) -> None:
        self.assert_reports(self.errors('\t["a"] = "x",\n\tb = "y",\n', lua='T"a"'), *["one `"] * 2)

    def test_registry_keys_are_checked(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            files = {
                PLUGINS / "demo.lua": (
                    'return {\n'
                    '\tname = "demo",\n'
                    '\tconfig_schema = {\n'
                    '\t\tfoo = { type = "boolean", desc = "Opt desc" },\n'
                    '\t},\n'
                    '\tapply = function(ctx)\n'
                    '\t\tctx.commands:register("d", { description = "Cmd desc", run = function() end })\n'
                    '\t\tctx.ui:action("demo.act", function() end, { desc = "Act desc" })\n'
                    '\tend,\n'
                    '}\n'
                ),
                Path("crates/mare-config/preset/config_api.lua"): 'return { x = { desc = "Core opt" } }\n',
                Path("crates/mare-shared/src/keymap_contexts.rs"): 'act("a", "Core act", &["editor"]),\n',
                CATALOGS / "zh_CN/demo.lua": (
                    'return {\n'
                    '\t["Act desc"] = "a",\n'
                    '\t["Cmd desc"] = "c",\n'
                    '\t["Opt desc"] = "o",\n'
                    '}\n'
                ),
                CATALOGS / "ja/demo.lua": (
                    'return {\n'
                    '\t["Act desc"] = "a",\n'
                    '\t["Cmd desc"] = "c",\n'
                    '\t["Opt desc"] = "o",\n'
                    '}\n'
                ),
                CATALOGS / "zh_CN/core.lua": 'return {\n\t["Core act"] = "ca",\n\t["Core opt"] = "co",\n}\n',
                CATALOGS / "ja/core.lua": 'return {\n\t["Core act"] = "ca",\n}\n',
            }
            for path, text in files.items():
                (root / path).parent.mkdir(parents=True, exist_ok=True)
                (root / path).write_text(text, encoding="utf-8")
            self.assert_reports(check(root), "no ja translation of 'Core opt'")


if __name__ == "__main__":
    if sys.argv[1:] == ["--self-test"]:
        unittest.main(argv=sys.argv[:1])
    problems = check(ROOT)
    print("\n".join(problems) if problems else "check_i18n: ok")
    sys.exit(bool(problems))
