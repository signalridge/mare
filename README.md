<p align="center">
  <img src="website/src/assets/mare-wordmark.svg" alt="mare" height="56">
</p>

<p align="center"><strong>A hyperextensible agent harness.</strong></p>

<p align="center">
  <a href="https://signalridge.github.io/mare/en/">Documentation</a> ·
  <a href="https://signalridge.github.io/mare/en/get-started/quickstart/">Quickstart</a> ·
  <a href="https://signalridge.github.io/mare/zh/">简体中文</a> ·
  <a href="https://signalridge.github.io/mare/ja/">日本語</a>
</p>

<p align="center">
  <img src="docs/assets/screenshots/main-dark.svg" alt="mare's terminal interface fixing a failing test" width="820">
</p>

At its core, mare is a small kernel that confines processes, keeps sessions durable and runs
plugins. Everything else is a plugin.

Use it interactively in the terminal, automate it with `mare -p` or a `--json` event stream,
drive it from your own program over JSON-RPC, or run it inside an editor through the Agent
Client Protocol. mare ships with working defaults; anything else comes as a package or a few
lines in your config.

**If it can be a plugin, it is one** — the agent loop, the tools, the model providers,
compaction, the permission policy and the interface included. They ship with mare, use the same
API as yours, and can be wrapped or replaced.

- Your config lives in `init.lua`.
- The API is documented and typed, and it is the API the built-in plugins are written with.
- JSON-RPC gives programs in any language sessions, tools, approvals and plugin services.
- One native binary for macOS, Linux and Windows.

## Quick start

1. Download the archive for your platform from the
   [releases](https://github.com/signalridge/mare/releases), check its `.sha256`, and put
   `mare` on your `PATH` ([installation](https://signalridge.github.io/mare/en/get-started/installation/)).
2. Log in to a provider: `mare login` (or set its API key variable, e.g. `OPENAI_API_KEY`).
3. Run `mare` in a repository and ask for something. `mare -p "…"` runs one prompt headless.

```lua
-- ~/.config/mare/init.lua  (`mare init` writes a starter and LuaLS settings)
mare.setup { model = "openai/gpt-6.1-terra" }
mare.plugin("tools", { bash_timeout_ms = 120000 })
mare.keymap.set("editor", "<C-o>", "transcript")
```

## Documentation

| | |
|---|---|
| [Get started](https://signalridge.github.io/mare/en/get-started/overview/) | Overview, installation, quickstart, common workflows, troubleshooting |
| [Use mare](https://signalridge.github.io/mare/en/use/tui/) | The terminal UI, sessions, permissions and sandbox, models, context, MCP, headless and CI |
| [Configure](https://signalridge.github.io/mare/en/configure/files/) | `init.lua`, every option, key bindings, appearance, packages |
| [Extend](https://signalridge.github.io/mare/en/extend/plugins/) | Plugins, writing a plugin, services and events, the Lua API |
| [Integrate](https://signalridge.github.io/mare/en/integrate/rpc/) | JSON-RPC, ACP, the JSON event stream |
| [Reference](https://signalridge.github.io/mare/en/reference/cli/) | CLI, slash commands, environment variables, files, exit codes |

The documentation source is in [`docs/`](docs/) and the site in [`website/`](website/). The
reference pages and screenshots are generated from the code:
`python3 scripts/gen_docs.py --mare target/debug/mare` and `scripts/screenshots.py`.

## Development

```sh
just check   # fmt --check, clippy -D warnings, stylua, tests
just run     # debug builds load crates/mare-plugin/preset from disk; /reload picks up edits
```

The design and its decisions are in [SPEC.md](SPEC.md) (Chinese). Third-party code is listed in
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

## Acknowledgements

mare stands on these projects:

- [DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness) (and
  [Cordis](https://github.com/cordiverse/cordis)): the everything-is-a-plugin architecture —
  services, events and a replaceable agent loop.
- [Codex](https://github.com/openai/codex): process execution, sandboxing, the patch format and
  much of the Rust groundwork.
- [Neovim](https://neovim.io/): the configuration model — `init.lua`, a typed Lua API and RPC.
- [Yazi](https://yazi-rs.github.io/): the Lua plugin and package design for a Rust application.
- [WezTerm](https://wezterm.org/): configuration as a program, reloaded without restarting.

The name comes from the lunar maria: the core is the moon, and plugins are the seas on its surface.

## License

Apache License 2.0, see [LICENSE](LICENSE). Third-party code keeps its own license; see
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
