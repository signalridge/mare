# mare

A personal terminal coding agent harness: **Rust core, Lua 5.5 plugins**. Named after the lunar
maria — the core is the moon, plugins are the seas on its surface. See [SPEC.md](SPEC.md).

## Usage

```sh
mare                         # interactive TUI (main-screen mode: native scrollback)
mare "fix the failing test"  # TUI with an initial prompt
mare -p "summarize @README.md"   # headless: print the final answer
mare --json "…"              # headless JSON event stream
mare -p --max-turns 20 --timeout 10m "…"  # headless limits (exit 4 when reached)
mare --rpc                   # JSON-RPC 2.0 over stdin/stdout (docs/rpc.md)
mare rpc schema              # JSON Schema of the RPC protocol
mare acp                     # Agent Client Protocol server
mare -c / mare -r            # continue the last session / pick one
mare --permission read-only  # permission preset: read-only | auto (default) | full-access (--yolo)
mare pkg sync|upgrade|list   # packages declared in init.lua
mare init | runtime | doctor # default config · runtime dir · health checks
```

In the TUI (interaction modelled on Claude Code and Kimi Code): `/help`, `/model`, `/status`,
`/resume` (`/sessions`), `/clear` (`/new`), `/undo` (`/rewind`), `/compact`, `/usage` (`/cost`),
`/init`, `/copy`, `/export`, `/login`; `@file` mentions, `!cmd` bash mode (`!!` keeps it out of
context). Enter while the agent works queues a message, Ctrl+S steers it into the running turn,
Esc interrupts (Esc Esc when idle undoes a prompt), Ctrl+O (or Ctrl+T) expands the transcript,
Ctrl+G edits in `$EDITOR`, Ctrl+V pastes an image.

Headless exit codes: `0` done, `1` error, `2` bad arguments or configuration, `3` an approval was
needed and nobody could answer, `4` `--max-turns` / `--timeout` reached, `130` interrupted; the
`--json` stream's last line (`settled`) carries the same `exit_code` and `reason`.

## Configuration

`~/.config/mare/init.lua` (a trusted project's `.mare/init.lua` runs after it):

```lua
mare.setup { model = "openai/gpt-6.1-terra", effort = "xhigh" }
mare.plugin("tools", { bash_timeout_ms = 120000 })
mare.packages { { "signalridge/mare-plugins", only = { "todo" } } }

mare.tool.command {
  name = "grep",
  description = "Search file contents with ripgrep.",
  command = { "rg", "--line-number", "--no-heading", "--max-columns=500", "{pattern}", "{path}" },
  params = { pattern = { type = "string", required = true }, path = { type = "string", default = "." } },
}

-- the UI is Lua components: override, wrap, restyle, rebind
mare.ui.style("MareToolName", { fg = "#7aa2f7", bold = true })
mare.keymap.set("editor", "<C-o>", "transcript")
```

Runtime choices (`/model`, `/thinking`) are stored in `~/.local/state/mare/state.json`; values set
in `init.lua` win. Run `mare init` for a `.luarc.json` that gives LuaLS completion from
`~/.local/share/mare/runtime/types`.

Split user configuration into `~/.config/mare/lua/settings.lua` or
`~/.config/mare/lua/settings/init.lua` and load it with `require("settings")`. Dots in a module
name select subdirectories. During project config evaluation, trusted `.mare/lua/` modules take
precedence over same-named user modules; otherwise user modules are used. Each config evaluation
has separate user and project caches, and `/reload config` reevaluates these modules. Config
modules do not replace plugin entries in `package.loaded`. When neither config directory contains
one, the normal Lua `require` search and its cache apply. Those paths can include the current
working directory, so the project-trust setting is not a sandbox for arbitrary Lua `require` calls.

`/config` masks recognized credential fields and conservatively hides header and query-parameter
values. Plugins should declare custom sensitive paths with
`mare.config_sensitive("plugins.myplugin.private_value")`; the path and its descendants are hidden
in `/config`. This does not encrypt config files or redact arbitrary plugin output. Prefer environment
variables or a credential helper to literal credentials.

Trusting a project directory also allows later changes to its project configuration and plugins;
it is not an approval of a fixed set of file contents.

When an enabled package is missing, the interactive startup screen accepts input before installation;
submitted input waits for package/plugin loading, the trust decision and session startup. If an enabled
package or its required plugin cannot load, startup reports the failure instead of sending a request
with incomplete configuration. Currently every enabled package is treated as required; disable one
explicitly if it must not block startup. The same package check applies to non-interactive Host modes.

If `/reload config` fails while evaluating `init.lua`, mare restores the previous options, event
subscriptions, configuration keymaps, registered renderers and status children. Configuration is
executable Lua: direct changes to other UI state and external side effects (such as writing a file or
starting a process) are not rolled back. Reload evaluation currently runs in the live Lua VM and is
not an atomic transaction for concurrent readers.

The `minimal` built-in profile keeps the permissions plugin enabled by default. Explicitly
disabling it removes the built-in approval policy; if no other plugin sets a sandbox, tool calls
run without a session sandbox. A replacement policy plugin can provide its own restrictions.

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
