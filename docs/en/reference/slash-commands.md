# Slash commands

Slash commands registered by the built-in plugins. Packages and your own plugins can add more; `/commands` lists what is available in a running session.

> This page is generated from the code by `scripts/gen_docs.py`. Do not edit it by hand.

| Command | Description | Aliases |
|---|---|---|
| `/add-dir [path]` | Add a directory to the workspace (/add-dir &lt;path&gt;) |  |
| `/agents` | Sub-agents, workflow members, jobs and other sessions |  |
| `/approval [policy]` | Independent approval policy: ask / never / untrusted |  |
| `/archive` | Archive this session and start a new one |  |
| `/btw [question]` | Open or control an ephemeral side conversation (/btw [&lt;question&gt; \| back \| close]) |  |
| `/clone` | Duplicate this session into a new one |  |
| `/commands` | Browse slash commands; Enter runs one |  |
| `/compact [focus\|--cancel]` | Compact the conversation (/compact [focus\|--cancel]) |  |
| `/config [filter]` | Show options, their values and where each was set | `/settings` |
| `/context [all]` | Show what the context is made of (/context all: per item) |  |
| `/continue` | Continue an interrupted turn (after a crash or kill) |  |
| `/copy [N]` | Copy the last response (/copy N: the Nth-last) — a code block or the whole Markdown |  |
| `/debug` | Show recent log lines and the latest crash report |  |
| `/delete [path]` | Delete this session, or delete a session file by path |  |
| `/detach` | Move this session to the background (reattach with mare bg attach) (TUI only) |  |
| `/diff` | File changes by turn |  |
| `/doctor` | Check the installation, credentials, plugins and MCP servers |  |
| `/earlier` | Show earlier messages of a resumed conversation (TUI only) |  |
| `/effort [level]` | Set reasoning effort (/effort [level] [--session]; lists the model's levels) |  |
| `/env [list\|status\|use <id> [cwd]\|reconnect]` | Show or switch the remote execution environment |  |
| `/exit` | Exit mare | `/q`, `/quit` |
| `/export [path]` | Export the conversation as Markdown (/export [path]) | `/export-md` |
| `/fast [on\|off]` | Switch the model's Fast speed (/fast [on\|off] [--session]) |  |
| `/fork [pick]` | Fork into a new session from your latest message (/fork pick: choose one) |  |
| `/help` | Show commands and keyboard shortcuts | `/?`, `/h` |
| `/hotkeys` | Show key bindings |  |
| `/init` | Analyze the codebase and create or update AGENTS.md |  |
| `/jobs` | Background jobs: view output or stop one |  |
| `/label [text]` | Label the current point in the session tree (/label &lt;text&gt;; empty clears) |  |
| `/language [auto\|<code>]` | Pick the interface language (auto / en / zh-CN / ja / installed languages) |  |
| `/login [provider]` | Log in to a provider (/login [provider]) |  |
| `/logout [provider]` | Remove a provider's stored credentials (/logout [provider]) |  |
| `/lua [code]` | Run Lua in mare's running state (/lua [code]) (TUI local command) |  |
| `/mcp [filter]` | MCP servers (/mcp [filter], /mcp reconnect\|enable\|disable\|login\|cancel\|logout\|tools &lt;server&gt;) |  |
| `/memory [add [--user] <text>]` | Show the instruction files (AGENTS.md) in effect; /memory add [--user] &lt;text&gt; |  |
| `/model [provider/id]` | Select model |  |
| `/name [title]` | Name this session (/name &lt;title&gt;) | `/rename`, `/title` |
| `/new` | Start a new session | `/clear` |
| `/news` | Show the update notes of mare and the enabled plugins again |  |
| `/notifications` | Show recent notifications (TUI only) |  |
| `/permission [read-only\|auto\|full-access\|log\|caps\|rules]` | Permission preset (read-only / auto / full-access) · /permission log · /permission caps · /permission rules | `/permissions` |
| `/plugins [tree\|list]` | Manage plugins or show the runtime tree |  |
| `/profile` | Startup timeline and plugin load times |  |
| `/reload [plugin\|config]` | Reload plugins (/reload [plugin]) or the configuration (/reload config) |  |
| `/report [session]` | Write a redacted bug report file (/report [session]) |  |
| `/resume [id\|all\|search <text>]` | Resume a session (/resume all · /resume search &lt;text&gt;) | `/sessions` |
| `/retry` | Regenerate the last answer (the old one stays on its branch: /tree) |  |
| `/review [sha\|commit\|base\|changes\|instructions]` | Review code in a read-only session (/review [sha\|base &lt;branch&gt;\|&lt;instructions&gt;]) |  |
| `/rewind [turn]` | Restore files to before a turn (/rewind [turn]) |  |
| `/session [id]` | Show session info (/session id copies the id) |  |
| `/show-reasoning [on\|off]` | Toggle showing full reasoning instead of “Thought for N s” |  |
| `/side [question]` | Open or control an ephemeral side conversation (/side [&lt;question&gt; \| back \| close]) |  |
| `/skill:plugin-authoring` | Write, load, and reload a local Lua plugin tool for mare us… |  |
| `/skills` | Browse skills; Enter loads one |  |
| `/status` | Show version, model, session and working directory |  |
| `/statusline` | Choose the status bar's segments (saved) |  |
| `/terminal-setup` | Check this terminal's keys (Shift+Enter, Alt+Enter) and show how to fix them |  |
| `/theme [flavor]` | Pick the theme flavor (auto / dark / light / installed flavors) |  |
| `/tree` | Navigate the session tree (branch from any earlier point) |  |
| `/tui [fullscreen\|inline]` | Switch between the fullscreen and the inline TUI for this session |  |
| `/undo [N]` | Rewind the conversation to before a prompt (/undo picks one; /undo N: the Nth-last); files stay — /rewind restores them |  |
| `/usage` | Token usage, cost and subscription quota for this session | `/cost` |
| `/web [on\|off\|status\|mode\|search\|fetch <value>]` | Control the view-only browser listener or list/switch search and fetch backends |  |
| `/yolo` | Switch to full-access (no sandbox; explicit prompt rules and dangerous-command checks still ask) — /permission full-access |  |
