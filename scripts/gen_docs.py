#!/usr/bin/env python3
"""Generate the reference pages of the documentation from the code.

Sources of truth:
  docs/<lang>/reference/cli.md             `mare --help` and every subcommand's `--help`
  docs/<lang>/reference/slash-commands.md  command registrations in the built-in plugins
  docs/<lang>/configure/options.md         the option registry (mare-config/preset/config_api.lua)
  docs/<lang>/extend/lua-api.md            the LuaLS definitions (mare-plugin/preset/types)

    scripts/gen_docs.py --mare target/debug/mare           # write
    scripts/gen_docs.py --mare target/debug/mare --check   # fail when a page is stale

Descriptions come from the code and stay in English in every language; only the page
titles and the introductory sentences are translated (STRINGS below).
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
PRESET = ROOT / "crates/mare-plugin/preset"
OPTIONS_LUA = ROOT / "crates/mare-config/preset/config_api.lua"
LANGS = ("en", "zh", "ja")

STRINGS = {
    "generated": {
        "en": "This page is generated from the code by `scripts/gen_docs.py`. Do not edit it by hand.",
        "zh": "本页由 `scripts/gen_docs.py` 从代码生成，请勿手工修改。说明文字来自代码，保持英文。",
        "ja": "このページは `scripts/gen_docs.py` がコードから生成します。手で編集しないでください。説明文はコード由来のため英語のままです。",
    },
    "cli.title": {"en": "CLI", "zh": "命令行", "ja": "CLI"},
    "cli.intro": {
        "en": "Every `mare` command and flag, as printed by `--help`.",
        "zh": "`mare` 的全部命令和参数，内容与 `--help` 的输出一致。",
        "ja": "`mare` のすべてのコマンドとフラグ。`--help` の出力と同じ内容です。",
    },
    "slash.title": {
        "en": "Slash commands",
        "zh": "斜杠命令",
        "ja": "スラッシュコマンド",
    },
    "slash.intro": {
        "en": "Slash commands registered by the built-in plugins. Packages and your own plugins can add more; `/commands` lists what is available in a running session.",
        "zh": "内置插件注册的斜杠命令。包和你自己的插件可以再加；在会话里用 `/commands` 查看当前可用的全部命令。",
        "ja": "組み込みプラグインが登録するスラッシュコマンド。パッケージや自作プラグインで追加できます。実行中のセッションでは `/commands` で一覧できます。",
    },
    "slash.cols": {
        "en": ("Command", "Description", "Aliases"),
        "zh": ("命令", "说明", "别名"),
        "ja": ("コマンド", "説明", "エイリアス"),
    },
    "options.title": {"en": "Options", "zh": "选项", "ja": "オプション"},
    "options.intro": {
        "en": "Core options set with `mare.setup { ... }` in `init.lua`, `MARE_<NAME>` in the environment, or `--set name=value` on the command line.",
        "zh": "核心选项：在 `init.lua` 里用 `mare.setup { ... }` 设置，也可以用环境变量 `MARE_<NAME>` 或命令行 `--set name=value`。",
        "ja": "コアオプション。`init.lua` の `mare.setup { ... }`、環境変数 `MARE_<NAME>`、コマンドラインの `--set name=value` で設定します。",
    },
    "options.more": {
        "en": 'Plugin options are set with `mare.plugin("name", { ... })`; `/config` shows every value in a running session together with the layer and the file and line it came from.',
        "zh": '插件自己的选项用 `mare.plugin("name", { ... })` 设置；在会话里用 `/config` 可以看到每个值、它来自哪一层以及所在的文件和行号。',
        "ja": 'プラグインのオプションは `mare.plugin("name", { ... })` で設定します。実行中のセッションでは `/config` で各値と、その値を決めたレイヤー・ファイル・行を確認できます。',
    },
    "options.cols": {
        "en": ("Option", "Type", "Default", "Description"),
        "zh": ("选项", "类型", "默认值", "说明"),
        "ja": ("オプション", "型", "既定値", "説明"),
    },
    "options.deprecated": {"en": "Deprecated", "zh": "已废弃", "ja": "非推奨"},
    "options.invocation": {
        "en": "Invocation only",
        "zh": "仅限单次调用",
        "ja": "起動時のみ",
    },
    "lua.title": {"en": "Lua API", "zh": "Lua API", "ja": "Lua API"},
    "lua.intro": {
        "en": "The public `mare.*` functions, taken from the LuaLS definitions that ship with mare. Run `mare init` to get completion and inline documentation for all of them in your editor.",
        "zh": "公开的 `mare.*` 函数，取自随 mare 发布的 LuaLS 类型定义。运行 `mare init` 后，编辑器里可以得到全部函数的补全和内联文档。",
        "ja": "公開されている `mare.*` 関数。mare に同梱される LuaLS 定義から抽出しています。`mare init` を実行すると、エディターで補完とインラインドキュメントが使えます。",
    },
    "lua.source": {"en": "Defined in", "zh": "定义于", "ja": "定義元"},
}


def cell(text: str) -> str:
    """One table cell: escape pipes everywhere and angle brackets outside code spans."""
    parts = text.replace("\n", " ").strip().split("`")
    for i in range(0, len(parts), 2):
        parts[i] = parts[i].replace("<", "&lt;").replace(">", "&gt;")
    return "`".join(parts).replace("|", "\\|")


def header(lang: str, key: str) -> list[str]:
    return [
        f"# {STRINGS[key + '.title'][lang]}",
        "",
        STRINGS[key + ".intro"][lang],
        "",
        f"> {STRINGS['generated'][lang]}",
        "",
    ]


# --- CLI -----------------------------------------------------------------------------------


def run_help(mare: str, args: list[str]) -> str:
    out = subprocess.run(
        [mare, *args, "--help"],
        capture_output=True,
        text=True,
        check=True,
        env={
            "NO_COLOR": "1",
            "PATH": "/usr/bin:/bin",
            "HOME": "/nonexistent",
            "COLUMNS": "100",
        },
    )
    return "\n".join(line.rstrip() for line in out.stdout.strip().splitlines())


def subcommands(help_text: str) -> list[str]:
    names, inside = [], False
    for line in help_text.splitlines():
        if line.startswith("Commands:"):
            inside = True
            continue
        if inside:
            if not line.startswith("  "):
                break
            name = line.split()[0]
            if name != "help":
                names.append(name)
    return names


def gen_cli(mare: str, lang: str) -> str:
    out = header(lang, "cli")
    top = run_help(mare, [])
    out += ["## mare", "", "```text", top, "```", ""]
    for name in subcommands(top):
        text = run_help(mare, [name])
        out += [f"## mare {name}", "", "```text", text, "```", ""]
        for sub in subcommands(text):
            out += [
                f"### mare {name} {sub}",
                "",
                "```text",
                run_help(mare, [name, sub]),
                "```",
                "",
            ]
    return "\n".join(out).rstrip() + "\n"


# --- slash commands ------------------------------------------------------------------------

# A throwaway plugin asks the running command registry for its list once the agent starts
# (the offline `faux/echo` model answers, so nothing leaves the machine). Aliases are hidden
# from the list, so the alias names found in the source are checked against the registry.
PROBE = """
return {
  name = "zz-docs-probe",
  inject = { "commands" },
  apply = function(ctx)
    ctx:on("agent/start", function()
      local out = { commands = {}, aliases = {} }
      for _, d in ipairs(ctx.commands:list()) do
        out.commands[#out.commands + 1] = { name = d.name, description = d.description, args = d.args }
      end
      for _, name in ipairs(%(candidates)s) do
        local d = ctx.commands:get(name)
        if d and d.alias_of then out.aliases[name] = d.alias_of end
      end
      mare.fs.write(%(out)s, mare.json.encode(out))
    end)
  end,
}
"""
ALIAS_CALL = re.compile(r'alias\(\s*"([^"]+)"\s*,\s*"([^"]+)"\s*\)')


def registered_commands(mare: str) -> dict:
    candidates = sorted(
        {
            m.group(1)
            for p in (PRESET / "plugins").rglob("*.lua")
            for m in ALIAS_CALL.finditer(p.read_text(encoding="utf-8"))
        }
    )
    with tempfile.TemporaryDirectory(prefix="mare-docs-") as tmp:
        t = Path(tmp)
        (t / "config/mare/plugins").mkdir(parents=True)
        (t / "work").mkdir()
        out = t / "commands.json"
        lua_list = "{ " + ", ".join(json.dumps(c) for c in candidates) + " }"
        (t / "config/mare/plugins/zz-docs-probe.lua").write_text(
            PROBE % {"candidates": lua_list, "out": json.dumps(str(out))}
        )
        (t / "config/mare/init.lua").write_text(
            'mare.setup { model = "faux/echo", update_check = false, news = false }\n'
        )
        env = {
            "HOME": str(t),
            "XDG_CONFIG_HOME": str(t / "config"),
            "XDG_STATE_HOME": str(t / "state"),
            "XDG_DATA_HOME": str(t / "data"),
            "XDG_CACHE_HOME": str(t / "cache"),
            "PATH": "/usr/bin:/bin",
            "NO_COLOR": "1",
        }
        subprocess.run(
            [mare, "-p", "--no-session", "hi"],
            cwd=t / "work",
            env=env,
            capture_output=True,
            check=True,
            timeout=60,
        )
        return json.loads(out.read_text(encoding="utf-8"))


def gen_slash(data: dict, lang: str) -> str:
    aliases: dict[str, list[str]] = {}
    for short, target in data["aliases"].items():
        aliases.setdefault(target, []).append(short)
    cols = STRINGS["slash.cols"][lang]
    out = header(lang, "slash")
    out += [f"| {cols[0]} | {cols[1]} | {cols[2]} |", "|---|---|---|"]
    for d in sorted(data["commands"], key=lambda d: d["name"]):
        usage = f"/{d['name']}" + (f" {d['args']}" if d.get("args") else "")
        extra = ", ".join(f"`/{a}`" for a in sorted(aliases.get(d["name"], [])))
        out.append(
            f"| `{usage.replace('|', '\\|')}` | {cell(d.get('description') or '')} | {extra} |"
        )
    return "\n".join(out) + "\n"


# --- options -------------------------------------------------------------------------------

LUA_DUMP = r"""
local mare = {}
local chunk = assert(loadfile(arg[1]))
pcall(chunk, mare, {})
local function show(v)
  if type(v) == "table" then
    local keys = {}
    for k in pairs(v) do keys[#keys + 1] = k end
    table.sort(keys, function(a, b) return tostring(a) < tostring(b) end)
    local parts = {}
    for _, k in ipairs(keys) do
      parts[#parts + 1] = (type(k) == "number" and "" or (tostring(k) .. " = ")) .. show(v[k])
    end
    return "{ " .. table.concat(parts, ", ") .. " }"
  elseif type(v) == "string" then
    return string.format("%q", v)
  end
  return tostring(v)
end
local names = {}
for name in pairs(mare.options) do names[#names + 1] = name end
table.sort(names)
for _, name in ipairs(names) do
  local o = mare.options[name]
  local ty = type(o.type) == "table" and table.concat(o.type, " or ") or tostring(o.type)
  local flag = o.deprecated and "deprecated" or (o.invocation_only and "invocation" or "")
  io.write(table.concat({ name, ty, o.default ~= nil and show(o.default) or "", flag, ((o.desc or ""):gsub("[\t\n]", " ")) }, "\t"), "\n")
end
"""


def gen_options(lua: str, lang: str) -> str:
    dump = subprocess.run(
        [lua, "-e", LUA_DUMP.replace("arg[1]", repr(str(OPTIONS_LUA)))],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    cols = STRINGS["options.cols"][lang]
    out = header(lang, "options")
    out += [
        STRINGS["options.more"][lang],
        "",
        f"| {cols[0]} | {cols[1]} | {cols[2]} | {cols[3]} |",
        "|---|---|---|---|",
    ]
    for line in dump.splitlines():
        name, ty, default, flag, desc = line.split("\t")
        if flag == "deprecated":
            desc = f"**{STRINGS['options.deprecated'][lang]}.** {desc}"
        elif flag == "invocation":
            desc = f"**{STRINGS['options.invocation'][lang]}.** {desc}"
        out.append(
            f"| `{name}` | {cell(ty)} | {('`' + cell(default) + '`') if default else ''} | {cell(desc)} |"
        )
    return "\n".join(out) + "\n"


# --- Lua API -------------------------------------------------------------------------------

FUNC = re.compile(r"^function (mare(?:\.\w+)*[.:]\w+)\((.*?)\) end")


def gen_lua_api(lang: str) -> str:
    types = PRESET / "types"
    groups: dict[str, list[tuple[str, str, str]]] = {}
    for path in sorted(types.rglob("*.lua")):
        rel = path.relative_to(types).as_posix()
        doc: list[str] = []
        for line in path.read_text(encoding="utf-8").splitlines():
            if line.startswith("---"):
                body = line[3:].strip()
                if not body.startswith("@"):
                    doc.append(body)
                continue
            m = FUNC.match(line)
            if m:
                full, params = m.group(1), m.group(2)
                if "._" not in full and not full.split(".")[-1].startswith("_"):
                    namespace = (
                        full.rsplit(".", 1)[0]
                        if "." in full.replace(":", ".")
                        else "mare"
                    )
                    namespace = re.split(r"[:]", namespace)[0]
                    summary = " ".join(doc).strip()
                    if len(summary) > 220:
                        summary = summary[:217].rsplit(" ", 1)[0] + "…"
                    entries = groups.setdefault(namespace, [])
                    sig = f"{full}({params})"
                    # the same function declared in two type files: keep one row, prefer a description
                    dup = next((i for i, e in enumerate(entries) if e[0] == sig), None)
                    if dup is None:
                        entries.append((sig, summary, rel))
                    elif summary and not entries[dup][1]:
                        entries[dup] = (sig, summary, rel)
            doc = []
    out = header(lang, "lua")
    for namespace in sorted(groups):
        entries = groups[namespace]
        sources = sorted({rel for _, _, rel in entries})
        out += [
            f"## {namespace}",
            "",
            f"{STRINGS['lua.source'][lang]} "
            + ", ".join(f"`types/{s}`" for s in sources)
            + ".",
            "",
        ]
        out += ["| | |", "|---|---|"]
        for sig, summary, _ in entries:
            out.append(f"| `{cell(sig)}` | {cell(summary)} |")
        out.append("")
    return "\n".join(out).rstrip() + "\n"


def main() -> int:
    ap = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    ap.add_argument(
        "--mare",
        default=str(ROOT / "target/debug/mare"),
        help="mare binary used for --help output",
    )
    ap.add_argument(
        "--lua",
        default="lua",
        help="Lua 5.4+ interpreter used to read the option registry",
    )
    ap.add_argument(
        "--check", action="store_true", help="do not write; exit 1 when a page differs"
    )
    args = ap.parse_args()

    stale = []
    commands = registered_commands(args.mare)
    for lang in LANGS:
        pages = {
            f"docs/{lang}/reference/cli.md": gen_cli(args.mare, lang),
            f"docs/{lang}/reference/slash-commands.md": gen_slash(commands, lang),
            f"docs/{lang}/configure/options.md": gen_options(args.lua, lang),
            f"docs/{lang}/extend/lua-api.md": gen_lua_api(lang),
        }
        for rel, content in pages.items():
            path = ROOT / rel
            if args.check:
                if not path.exists() or path.read_text(encoding="utf-8") != content:
                    stale.append(rel)
            else:
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(content, encoding="utf-8")
    if stale:
        print(
            "stale generated docs (run scripts/gen_docs.py):",
            *stale,
            sep="\n  ",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
