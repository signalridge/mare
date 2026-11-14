# Overview

mare is an agent harness with a small Rust core and everything else written as Lua plugins you can read, change or replace.

## What mare is

You run `mare` in a project directory and talk to a model. The model can read files, edit them and run commands, and you approve or deny what it does. The terminal interface is one way in; scripts, CI, editors and your own programs reach the same session through headless mode, JSON-RPC and ACP. What is different is how mare is built.

The Rust core provides primitives and enforces safety. The agent loop, the tools, the model providers, compaction, the permission rules and the terminal UI are built-in Lua plugins that ship inside the binary.

| Layer | Written in | What it does |
| --- | --- | --- |
| Core | Rust | Plugin kernel (events, services, lifecycle, watchdog), the Lua runtime, OS sandbox, session storage, file snapshots, project trust, terminal renderer and input editor, JSON-RPC protocol |
| Built-in plugins | Lua 5.5 | Agent loop, tools, providers, compaction, permissions, approvals, sessions, slash commands, statusline, review, background jobs, MCP client |
| Your plugins | Lua 5.5 | Anything you add or override, from `init.lua`, `~/.config/mare/plugins/`, a project's `.mare/plugins/` or an installed package |

You can see the split on your own machine. `mare runtime` prints the directory where mare writes read-only copies of the built-in plugins and the Lua type definitions. Reading `agent.lua` or `tools.lua` there shows exactly how the agent loop and the tools behave.

## Replace, not patch

Because the built-ins are ordinary plugins, you change behavior at the same level mare's authors do:

- Set options on a plugin with `mare.plugin("tools", { bash_timeout_ms = 120000 })`.
- Add a tool, a slash command, a key binding or a style from `init.lua`.
- Replace a built-in plugin with one of your own that has the same name and `override = true`. `/plugins` then lists it as overriding the built-in.

The core decides what plugins are allowed to do. Sandboxing, permission checks on file and process access, crash-safe session writes, project trust and the plugin watchdog live in Rust, so a replaced agent loop does not weaken them for tool calls that go through the permissions plugin and the guarded tool pipeline. Plugins are trusted code: a plugin that disables or replaces the permissions plugin, or that calls primitives outside a tool call, is not confined by these checks. A plugin that fails to load is recorded and skipped; `/plugins` shows its traceback.

## One set of capabilities, four ways in

The same session, tools and events are reachable from four front ends:

| Front end | Start it with | Use it for |
| --- | --- | --- |
| Lua | `init.lua` or a plugin | Customize and extend mare from inside |
| Headless | `mare -p "prompt"` or `mare --json "prompt"` | Scripts and CI |
| JSON-RPC | `mare --rpc` | Drive mare from any language; `mare rpc schema` prints the protocol schemas |
| ACP | `mare acp` | Use mare from an editor that speaks the Agent Client Protocol |

The interactive terminal UI is the fifth, and it is a plugin too.

## What you can do with it

- Explore an unfamiliar codebase with a read-only permission preset.
- Fix bugs and implement features, approving the steps that leave the sandbox.
- Review uncommitted changes, a commit or a branch with `/review`, in a separate read-only session.
- Run unattended in scripts and CI with limits on turns and time and stable exit codes.
- Undo a turn, restore the files it changed, fork a session or branch from an earlier point.
- Run long commands as background jobs while you keep working.
- Connect MCP servers and install plugin packages declared in `init.lua`.

## Where to go next

1. [Installation](installation.md) gets the binary and checks the setup.
2. [Quickstart](quickstart.md) takes you from the first login to a useful result.
3. [Workflows](workflows.md) has short recipes for common tasks.
4. [Troubleshooting](troubleshooting.md) covers startup and credential problems.
5. [Plugins](../extend/plugins.md) explains the plugin model, and [Writing a plugin](../extend/writing-a-plugin.md) walks through one.
6. [RPC](../integrate/rpc.md) and [ACP](../integrate/acp.md) describe the programmatic interfaces.
