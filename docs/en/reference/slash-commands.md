# Slash commands

Slash commands registered by the built-in plugins. Packages and your own plugins can add more; `/commands` lists what is available in a running session.

> This page is generated from the code by `scripts/gen_docs.py`. Do not edit it by hand.

| Command | Description | Aliases |
|---|---|---|
| `/add-dir` | Add a directory to the workspace (/add-dir &lt;path&gt;; no arg lists them) |  |
| `/agents` | Sub-agents, workflow members, jobs and other sessions |  |
| `/approval` | Independent approval policy: ask / never / untrusted |  |
| `/archive` | Archive this session and start a new one |  |
| `/btw <question>` | Ask a side question (/btw &lt;question&gt;; the answer isn't added to the conversation) |  |
| `/clone` | Duplicate this session into a new one |  |
| `/commands` | Browse slash commands; Enter runs one |  |
| `/compact` | Compact the conversation (/compact [focus]) |  |
| `/config` | Show options, their values and where each was set | `/settings` |
| `/context [all]` | Show what the context is made of (/context all: per item) |  |
| `/continue` | Continue an interrupted turn (after a crash or kill) |  |
| `/copy` | Copy the last response (/copy N: the Nth-last) — a code block or the whole Markdown |  |
| `/debug` | Show recent log lines and the latest crash report |  |
| `/delete [path]` | Delete this session, or delete a session file by path |  |
| `/diff` | File changes by turn |  |
| `/doctor` | Check the installation, credentials, plugins and MCP servers |  |
| `/exit` | Exit mare | `/q`, `/quit` |
| `/export` | Export the conversation as Markdown (/export [path]) | `/export-md` |
| `/fork [pick]` | Fork into a new session from your latest message (/fork pick: choose one) |  |
| `/help` | Show commands and keyboard shortcuts | `/?`, `/h` |
| `/hotkeys` | Show key bindings |  |
| `/init` | Analyze the codebase and create or update AGENTS.md |  |
| `/jobs` | Background jobs: view output or stop one |  |
| `/label` | Label the current point in the session tree (/label &lt;text&gt;; empty clears) |  |
| `/login` | Log in to a provider (/login [provider]) |  |
| `/logout` | Remove a provider's stored credentials (/logout [provider]) |  |
| `/mcp` | MCP servers (/mcp [filter], /mcp reconnect\|enable\|disable\|approve\|login\|logout\|tools &lt;server&gt;) |  |
| `/memory [add [--user] <text>]` | Show the instruction files (AGENTS.md) in effect; /memory add [--user] &lt;text&gt; |  |
| `/model [provider/id]` | Select model |  |
| `/name` | Name this session (/name &lt;title&gt;) | `/rename`, `/title` |
| `/new` | Start a new session | `/clear` |
| `/news` | Show the update notes of mare and the enabled extras again |  |
| `/permission [read-only\|auto\|full-access\|log\|caps]` | Permission preset (read-only / auto / full-access) · /permission log · /permission caps | `/permissions` |
| `/pkg` | Packages and extras (lazy.nvim-style panel) |  |
| `/plugins` | List plugins |  |
| `/profile` | Startup timeline and plugin load times |  |
| `/reload` | Reload plugins (/reload [plugin]) or the configuration (/reload config) |  |
| `/resume` | Resume a session (/resume all · /resume search &lt;text&gt;) | `/sessions` |
| `/retry` | Regenerate the last answer (the old one stays on its branch: /tree) |  |
| `/review [sha\|commit\|base\|changes\|instructions]` | Review code in a read-only session (/review [sha\|base &lt;branch&gt;\|&lt;instructions&gt;]) |  |
| `/rewind [turn]` | Restore files to before a turn (/rewind [turn]) |  |
| `/session` | Show session info (/session id copies the id) |  |
| `/show-thinking` | Toggle showing full thinking instead of “Thought for N s” |  |
| `/side` | Open or control an ephemeral side conversation (/side [&lt;question&gt; \| back \| close]) |  |
| `/skills` | Browse skills; Enter loads one |  |
| `/status` | Show version, model, session and working directory |  |
| `/statusline` | Choose the status bar's segments (saved) |  |
| `/terminal-setup` | Check this terminal's keys (Shift+Enter, Alt+Enter) and show how to fix them |  |
| `/theme [flavor]` | Pick the theme flavor (auto / dark / light / installed flavors) |  |
| `/thinking [level]` | Set reasoning effort (/thinking [level] [--session]; lists the model's levels) | `/effort` |
| `/tree` | Navigate the session tree (branch from any earlier point) |  |
| `/undo` | Rewind the conversation to before a prompt (/undo picks one; /undo N: the Nth-last); files stay — /rewind restores them |  |
| `/usage` | Token usage, cost and subscription quota for this session | `/cost` |
| `/web` | List or switch search and fetch backends (/web [mode\|search\|fetch &lt;val&gt;]) |  |
| `/yolo` | Switch to full access (no sandbox, no approvals) — /permission full-access |  |
