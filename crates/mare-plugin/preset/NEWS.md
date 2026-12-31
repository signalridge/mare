# mare news

Shown once after an update (`mare.o.news = false` turns it off). Newest first; one section per
version, `## <version>`.

## 1.4.0

- Messages sent while `/compact` or another compaction between turns is running are queued and run when it ends, instead of being refused. For RPC, ACP and peer clients `agent.prompt` now returns `queued` there; `when_busy = "reject"` still returns `busy`.
- A session can work on another machine or in a container: declare it under `plugins.environments.list` (SSH, Docker or a command) and start with `mare --env <id>`, or choose it with `/env` before the first message. mare must be installed there. The agent reads and lists files there and runs commands with `bash`; `!cmd` runs there too. Commands run in the foreground and without a sandbox, so mare asks before each one unless a rule for that environment (`env = "<id>"`) or the `full-access` preset allows it. Tools that only work on this machine are not offered in such a session.
- In a session on another machine, `@path` attaches files from there, permission rules with `~` or a relative path mean the folders of that machine, and `/resume` shows the environment. Project instructions, skills and extra folders of this machine are left out. The new manual page "Remote execution environments" describes the setup and the limits.
- `write`, `edit` and `apply_patch` work in a session on another machine: the files are changed there, each in one step, after the same read-first check and with the same diff in the approval. `/rewind` restores them through the same environment and says which files it could not restore.
- Fast on the ChatGPT plan: `/fast` switches a model that offers it between Fast and the standard speed, remembered per model, shown in the status line and followed by subagents. ChatGPT models whose list defaults to Fast now use it, which draws on the plan's usage faster; `/fast off` goes back to the standard speed and is remembered.
- Fullscreen: click the first row of a tool call or thinking block to open or close just that block; `Ctrl+O` still switches all of them and clears those choices. From the keyboard, `F4` puts the focus on these blocks: `Up` and `Down` move, `Enter` opens or closes, `Esc` leaves.
- ACP: editors can switch the permission preset from their mode picker during a session. In an untrusted folder only presets up to `untrusted_preset` are offered.
- The session cost now includes what subagents, `/review` and other child runs spent: in `/usage`, `/status`, the status line, ACP and `mare -p`. `/usage` and `/status` show that part in a `subagents` row, and resuming or forking a session keeps it.
- In read-only mode, mare can again answer when a background subagent finishes: the turn that it starts no longer runs in the sandbox of the old tool call.
- Subagent types (`agents/*.md`) take a `skills` list: the agent is offered only those skills, also when its body replaces the system prompt; `skills: []` offers none.
- `/review` no longer leaves out new files when Git warns about line endings (`core.autocrlf`, the default on Windows), and `mare session unarchive <name>` finds the session on Windows.
- Typing `$` at the start of a word lists the skills you can mention in a prompt, as `@` does for files.
- `/permission rules` lists the permission rules you saved and what you allowed for this session or turn, and revokes them one at a time.
- Math in answers (`$…$` and `$$…$$`) is drawn as Unicode, for example α² + a/b; unsupported TeX still shows its source. `markdown = { math = false }` turns it off.
- The agent can suggest an optional plugin when you ask for something mare has no tool for. It is installed only after you choose Enable, and mare reloads when the turn ends.
- `/tui fullscreen` and `/tui inline` switch the screen mode of the running TUI for this session; `/tui` alone goes to the other mode.
- Most of the interface is available in Simplified Chinese and Japanese: trust and approval prompts, the input area, tool rows, dialogs, notices, the status line, subagents and background jobs, the permission pickers, onboarding, desktop notifications and the built-in commands (such as `/status`, `/doctor`, `/usage`, `/diff`, `/review` and the session browser). mare follows the system language; `locale` (for example `"en"` or `"ja"`) sets it. Plugins can translate their own text with `mare.i18n`.
- Watch a terminal session in a browser: `mare --web` in a terminal, or `/web on` during the session, starts a view-only page inside the session, and `mare web url` prints its login link. The terminal keeps control: a browser cannot send prompts, answer approvals or change options. Before, `mare --web` in a terminal started the server without the terminal interface; `mare --rpc --web` still does.
- An interactive session can outlive its terminal on Linux and macOS: start it with `--set detachable=true` or `MARE_DETACHABLE=1`, and when the terminal closes or the connection drops it keeps running. `Ctrl+Z` or `/detach` leaves it, quitting while work is still running asks whether to keep it in the background, `mare bg` lists such sessions, `mare bg attach` shows one in the current terminal, also when another terminal still shows it, and `mare bg stop` ends one. Off by default.
- A session attached from another terminal follows that terminal: colors, images, notifications, the clipboard (also in another tmux or over SSH) and the kind of sign-in fit the terminal in front of you, and commands reach its SSH agent.
- `mare --bg [PROMPT]` starts such a session in the background (Linux and macOS): it prints the session's name and the command that attaches to it, and returns.
- `mare -c` and `mare -r <id>` go back to a session that is still running in the background instead of opening a second mare, and `/resume` marks such sessions (Linux and macOS).
- `/quit`, `/exit` and `/detach` work while mare is still starting.
- Automatic compaction no longer has to stop the turn for its summary: close to the threshold mare writes it in the background, holds it, and swaps it in when compaction is due. `/usage` counts these requests. `mare.plugin("compact", { background = false })` turns it off.
- `/language` lists the installed interface languages, previews the one under the cursor and saves the choice; `/language ja` sets one directly. Plugins can add languages through the `locale` service.
- On Windows and macOS, mare starts in the language of the system when none of `LC_ALL`, `LC_MESSAGES` and `LANG` is set.
- `\(…\)` and `\[…\]` are drawn as math, like `$…$` and `$$…$$`, and a `$$` inside a sentence stays as written.
- ACP: when a login would fix a prompt or the opening of a session, editors get the authentication-required error (`-32000`) instead of an internal error.
- A status line command that fails shows why: it could not start, ran into its timeout, or ended with an exit code. The last good output stays when a later run fails.
- `/report` writes a file for a bug report with the version, the terminal, the settings and the end of the log. Secrets are removed, and the conversation is left out; `/report session` adds the last messages.
- Fullscreen: `Ctrl+Up` and `Ctrl+Down` jump to the previous and the next prompt, and the scrollbar can be dragged.
- With an OpenAI API key, Flex (half price, slower) is offered as a speed for the models that support it, never by default. Estimated costs follow the tier a request was served with.
- When `reduce_motion` is not set, mare draws no moving spinners if the system reports a screen reader or asks for reduced motion.
- A `COMPACT.md` in the config directory, or `plugins.compact.summary_prompt`, replaces the format of the compaction summary. RPC clients and plugins can queue a compaction with `when_busy = "queue"`.
- ACP: editors that support it can open a terminal to log in (`mare acp --login`).
- The agent can watch and listen: `read` gives audio and video files up to 8 MiB to models that accept them (Gemini). Other models get a short placeholder, and a file that the provider refuses is named and left out of later requests.
- Prompts can carry audio and video: RPC and ACP clients attach clips up to 8 MiB, which are kept with the session and survive `/retry` and a resume. OpenAI models that listen get wav, mp3, m4a, webm and ogg; a chat provider that takes audio is declared with `media = { audio = true }`.
- A provider declared with `mare.provider` can sign in with a device code: give it an `oauth` table with the addresses and the client id, then run `mare login <provider>`. mare refreshes the token and `mare logout` revokes it.
- Plugins can generate and edit images with `ctx.llm:generate_image`. The OpenAI provider supports it with an API key and with a ChatGPT login.
- The agent can reload plugins after you confirm it, and then sees the result or the error. When a new version of a plugin fails to load, the previous one keeps running with its own settings, and `/reload <name>` says so.
- For integrators: `sdk/typescript` and `sdk/python` hold TypeScript and Python clients with types generated from `mare rpc schema`. They can stream, steer and cancel turns, manage sessions, answer approvals, add tools and hooks that run in your program, and connect to a running `mare --web`; neither is published yet.

## 1.3.0

- ChatGPT/OpenAI Responses WebSocket: a request that only appends to the previous one sends `previous_response_id` and just the new input, as Codex does (`mare.plugin("provider-openai", { incremental = false })` turns it off; other hosts opt in with `providers.openai.incremental = true`), and with a proxy set the WebSocket now tunnels through it instead of bypassing it or always switching to HTTP (`#1187`, `#1195`).
- ChatGPT models use their full context window by default (872K for `gpt-6-luna`, opt out with `full_context_window = false`), and encrypted reasoning no longer inflates the local token estimate, which made auto-compaction fire far too early (`#1196`).
- Bundled models refreshed for every built-in provider, and a partial user `models` entry keeps a listed model's metadata (`#1197`, `#1201`).
- Plugins: a policy deny can carry a `kind` mapped to the headless exit code, and a wire endpoint can carry a `sign` hook for request-signing providers (`#1183`).
- Agent: discarded retries are counted in `/usage`, an empty reply is retried once instead of the whole ladder, and repeated output-limit cuts during tool calls end the turn (`#1178`).
- Sandbox: confined commands can no longer read standard credential stores (`~/.ssh`, `~/.aws`, `~/.gnupg`, `auth.json`, …), `.agents` is protected like `.mare`, and "Allow and remember" no longer saves over-broad prefixes such as `rm` (`#1179`).
- Sessions: `-c` skips archived sessions, subagents keep their narrowing on resume, and resuming a compressed session no longer loses a race with the cold-compression sweep (`#1181`, `#1208`).
- TUI: resumed sessions show only the current branch, `/earlier` loads older messages, and fullscreen no longer re-renders the whole session on dock height changes (`#1182`).
- Plugin manager and HTTP: a bad third-party catalog entry no longer disables every extra, tool names are validated for every caller, and the SOCKS/PAC proxy error judges only the proxy a request would use (`#1177`, `#1202`).

## 1.2.2

- Subagents: `wait()` reports host failures as `failed` rather than `cancelled`, a subagent resumed from disk keeps its type system prompt (with the read-only sandbox note once), and an in-memory resume right after `wait()` no longer drops the previous run's `end` record (`#1111`, `#1121`).
- Fullscreen TUI: transcript search `n`/`N` steps through every match and restarts from the viewport after a reflow, drag selection keeps wide CJK/emoji glyphs whole at its edges, and Kitty images no longer leave ghosts on scroll or survive an image change (`#1112`, `#1113`, `#1114`).
- Session search: title-only search honours `event_filters`, and `Updated` ordering pre-sorts sessions by modification time instead of sorting each 32 MiB batch on its own (`#1115`).
- Spill storage reuses the shared session index and no longer silently resets a malformed `.ownership.json` (`#1116`).
- `TaskHandle:cancel()` returns whether it cancelled, so a task cancelling itself no longer fails a running `apply()` (`#1117`).
- WebSocket inbound-queue overload rejections now use JSON-RPC code `-32000` with `data.code = "overloaded"`, matching the protocol schema, instead of `-32001` (`#1118`).
- Removed verified dead code and consolidated three drifted helpers (`#1119`).
- Vendored cordis-lua v1.0.3: fixes unload state ordering, cancelled effect setup hanging `dispose()`, update supersession, logger redaction on formatter errors, stale proto watch masks, and component disposer ordering (cordis-lua `#54`–`#61`).

## 1.2.1

- Add fullscreen alternate-screen TUI mode with a top scrollable transcript viewport and a permanently pinned bottom composer (`terminal.alternate_screen = "auto"`, opt out with `--no-alt-screen` or `"never"`), including anchor-based scroll preservation, mouse wheel scrolling, clickable `↓ Back to bottom` / `↓ New output` jump pill, and clean drag-select copy that excludes floating notices and jump chrome (`#1106`, `#1107`).
- Run built-in read-only subagents (`explore` and `plan`) non-interactively (`approval_policy = "never"` across start and disk/in-memory resume) so they enforce the OS read-only sandbox deterministically without forwarding approval popups to the parent session (`#1105`).

## 1.1.3

- Reject stale `edit`/`write` commits via `expected_hash` SHA-256 verification before replacement or truncation (`#1089`), and preserve structured `ReplaceError` error codes across the Rust-to-Lua edit boundary (`#1092`).
- Prevent stale concurrent same-scope `refresh_models` requests from overwriting newer catalog entries (`#1090`), align `budget.summary` input capacity with `context_window_measured` and `per.ratio` precedence (`#1091`), retain cumulative Google `usageMetadata` fields across sparse frames (`#1093`), avoid 10k-node `encode_strict` failures on large tool sets in `request_tokens` (`#1094`), expose `context_window_measured` in `mare.Model` / RPC `ModelInfo` (`#1095`), and deduplicate reload settled predicates (`#1096`).

## 1.1.2

- Fix auto-compaction skipping after out-of-order parallel tool results (`mare_lib.repair_tool_order` canonicalization) and optimize `mare_lib.equal_values` for long histories.
- Avoid double-deducting `default_max_output` on measured ChatGPT `/codex/models` context windows (while clearing measured flags on user `context_window` overrides), cap synthesized fallback reserves at `16384`, and raise unknown/provider fallback default context windows to `1,000,000`.
- Raise `mare.activity.capture` and kernel remote hook node limits to `1,000,000` for long sessions, strip child `messages` from `subagent` / `subagent_wait` tool details, and add a 1-row bottom breathing margin on TUI terminals (`>= 25` rows).

## 1.1.1

- Isolate managed Web/RPC transport onto multi-threaded Tokio with per-request WebSocket overload rejection (`-32001`), clean shutdown `/readyz` ordering, disconnected HTTP route cancellation, and removal of the `remote_admin` tier.
- Resumable completed subagents with follow-up prompts, plus spawned-thread-failure resumability preservation, unified `mare.app.ready()` / `ctx:on_ready` lifecycle callbacks, and busy-turn `/reload` gating.
- Calibrated auto-compaction thresholds and file/stage tracking, hardlink/symlink-safe `apply_patch`, unified streaming file reads, and session-scoped bash output spills.
- Security & network hardening: `is_sensitive_env` filtering and `plugins.mcp.project_env_allow` for project remote MCP configs, pagination-only `web_fetch` caching, symmetric `NetPolicy::intersect`, and schema-bound validation.
- Broad TUI, keymap, paste, modal, slash-command, config-transaction, and strict-config fixes across Linux, macOS, and Windows, along with updated Rust and GitHub Actions dependencies.

## 1.1.0

- Interactive subagent & workflow dock below the editor, live subagent sessions, and subagent symlink/ceiling hardening.
- Web UI declarative panel manifests, dynamic panel registry, and verified asset provenance.
- `mare update` command, install channel detection, and combined background plugin update notices.
- TUI scroll/paging enhancements, transcript inspection during approvals, reasoning token tracking in `/usage`, and destructive git approval guards.
- ACP session cost reporting, slash command discovery/execution, tool diffs/locations, and background cold session log compression.
- Cross-platform stability and security hardening across Linux, macOS, and Windows (including Windows sandbox and PTY fixes).

## 1.0.0

- Initial public release (v1.0.0).
