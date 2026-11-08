# mare

A personal terminal coding agent harness: **Rust core, Lua 5.5 plugins**. Named after the lunar
maria — the core is the moon, plugins are the seas on its surface. See [SPEC.md](SPEC.md).

## Usage

```sh
mare                         # interactive TUI (main-screen mode: native scrollback)
mare "fix the failing test"  # TUI with an initial prompt
mare -p "summarize @README.md"   # headless: print the final answer
mare --json "…"              # headless JSON event stream
mare --mode rpc              # JSON-lines RPC over stdin/stdout
mare acp                     # Agent Client Protocol server
mare -c / mare -r            # continue the last session / pick one
mare pkg sync|upgrade|list   # packages declared in init.lua
mare init | runtime | doctor # default config · runtime dir · health checks
```

In the TUI: `/help`, `/model`, `/thinking`, `/login`, `/resume`, `/tree`, `/fork`, `/compact`,
`@file` completion, `!cmd` shell mode, Ctrl+T expanded transcript, Ctrl+G edit in `$EDITOR`,
Ctrl+V paste image, Esc interrupt, Alt+Enter queue a follow-up.

## Configuration

`~/.config/mare/init.lua` (a trusted project's `.mare/init.lua` runs after it):

```lua
mare.setup { model = "openai/gpt-6.1-terra", effort = "xhigh" }
mare.plugin("tools", { bash_timeout_ms = 120000 })
mare.packages { { "signalridge/mare-plugins", only = { "mcp", "todo" } } }

mare.tool.command {
  name = "grep",
  description = "Search file contents with ripgrep.",
  command = { "rg", "--line-number", "--no-heading", "--max-columns=500", "{pattern}", "{path}" },
  params = { pattern = { type = "string", required = true }, path = { type = "string", default = "." } },
  anchors = true,
}

-- the UI is Lua components: override, wrap, restyle, rebind
mare.ui.style("MareToolName", { fg = "#7aa2f7", bold = true })
mare.keymap.set("editor", "<C-o>", "transcript")
```

Runtime choices (`/model`, `/thinking`) are stored in `~/.local/state/mare/state.json`; values set
in `init.lua` win. Run `mare init` for a `.luarc.json` that gives LuaLS completion from
`~/.local/share/mare/runtime/types`.

## Layout

A Cargo workspace in the style of Yazi (`crates/mare-*`), dependencies pointing upward only:

```
mare-shared                     paths, styled text, UI protocol, Lua helpers
mare-macro  mare-config  mare-edit  mare-store  mare-pkg
mare-kernel  mare-binding       plugin kernel · mare.* primitives
mare-plugin                     Lua runtime; preset/ = built-in plugins, UI components, types/
mare-tui  mare-host             renderer, editor, markdown · host + sub-agent runner
mare-cli                        the `mare` binary: TUI, headless, RPC, ACP, doctor, init
```

## Development

```sh
just check   # fmt --check, clippy -D warnings, stylua, cargo test
just run     # debug builds load crates/mare-plugin/preset from disk; /reload picks up edits
```
