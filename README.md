<p align="center">
  <img src="website/src/assets/mare-wordmark.svg" alt="mare" height="56">
</p>

<p align="center"><strong>A terminal coding agent you can rewrite in Lua.</strong></p>

<p align="center">
  <a href="https://signalridge.github.io/mare/en/">Documentation</a> ·
  <a href="https://signalridge.github.io/mare/en/get-started/quickstart/">Quickstart</a> ·
  <a href="https://signalridge.github.io/mare/zh/">简体中文</a> ·
  <a href="https://signalridge.github.io/mare/ja/">日本語</a>
</p>

<p align="center">
  <img src="docs/assets/screenshots/main-dark.svg" alt="mare fixing a failing test in the terminal" width="820">
</p>

mare is a small Rust core and a set of Lua 5.5 plugins. The agent loop, the tools, the model
providers, compaction, the permission policy and the terminal interface are all plugins: they
ship inside the binary, and you can read, wrap or replace any of them from your own
configuration, the way you configure Neovim or Yazi.

## Why another agent

Coding agents built on Node.js are easy to extend, and get slower as extensions pile up. Native
agents are fast, and usually offer a handful of hooks. mare takes the plugin architecture of
[DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness), where every part of the
agent is a replaceable service, and puts it on a native core with Lua for everything else.

- **Every part is a plugin.** Built-in plugins use only the public API.
  Whatever they do, yours can do.
- **The core enforces what the policy decides.** The OS sandbox, crash-safe sessions and project
  trust live in Rust. Tool calls run under the active permission policy (the built-in
  `permissions` plugin, or one you replace it with); plugin code itself is trusted, like Neovim's.
- **One native binary.** No Node.js and no runtime to install; macOS, Linux and Windows.
- **Same power from outside.** JSON-RPC (`mare --rpc`), the Agent Client Protocol
  (`mare acp`) and a headless JSON stream (`mare --json`) reach the same session as the TUI.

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

## License

MIT
