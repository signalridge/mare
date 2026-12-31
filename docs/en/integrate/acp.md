# ACP server

`mare acp` runs mare as an Agent Client Protocol server over stdio, so an editor that speaks ACP can start it and chat with it in a panel. This page shows how to register mare, what the server implements, and where it stops short of the full protocol.

## Register mare in an editor

An ACP client starts the agent as a subprocess and talks JSON-RPC over its stdin and stdout. Every client needs the same two things, a command and its arguments:

```json
{
  "command": "mare",
  "args": ["acp"]
}
```

Where that block goes depends on the editor. Look for its setting for custom or external ACP agents and enter `mare` as the command and `acp` as the argument. Make sure `mare` is on the `PATH` the editor sees; if it is not, give the full path.

`mare acp` waits for protocol messages on stdin and prints nothing until it gets one. `mare acp --help` lists its options.

## Options

`mare acp` accepts a subset of the startup options. Add them to `args`:

| Option | Effect |
|---|---|
| `-m`, `--model <MODEL>` | Model, for example `openai/gpt-6.1-terra`. |
| `--agent <NAME>` | Use a registered agent type for the initial session. |
| `-e`, `--effort <EFFORT>` | Reasoning effort. |
| `--tools <TOOLS>` | Enable only these tools (comma separated). |
| `--exclude-tools <TOOLS>` | Exclude these tools (repeatable or comma separated; supports `*`). |
| `--append-system-prompt <TEXT>` | Append text to the system prompt. |
| `--name <NAME>` | Name the session. |
| `--set <KEY=VALUE>` | Override a config value, such as `--set plugins.permissions.preset=read-only`. |
| `--strict-config` | Refuse to start when configuration warnings occur. |
| `--trust`, `--no-trust` | Override saved project trust for this run (saves nothing). |
| `--approve-mcps` | Approve project and `$MARE_MCP_CONFIG` MCP servers without prompting. |
| `--login` | Run the provider login flow in a terminal and exit (used by ACP clients for terminal login). |
| `--clean` | No user or project config, no user plugins, no packages. |
| `--startuptime <FILE>` | Write startup timing data to a file. |
| `-C`, `--cwd <CWD>` | Default working directory. |

For example, a read-only server pinned to one model:

```json
{ "command": "mare", "args": ["acp", "--model", "openai/gpt-6.1-terra", "--set", "plugins.permissions.preset=read-only"] }
```

The session flags (`-c`, `-r`, `--no-session`) and `--permission` are not options of `mare acp`. `--set plugins.permissions.preset=...` sets the initial mode of a trusted folder; in a session, switch with the editor's mode picker (see [Permission modes](#permission-modes)).

## What is implemented

The server implements these messages:

| Message | Kind | Behavior |
|---|---|---|
| `initialize` | request | Returns the lower of the client's requested protocol version and the server's `ProtocolVersion::LATEST`; advertises HTTP MCP, image, audio and embedded-context prompts, `loadSession`, and session list, resume, close, delete and fork. |
| `authenticate` | request | `initialize` advertises a terminal login method (`mare-login`) when the client declares terminal auth; `authenticate` itself always returns an empty success response. |
| `session/new` | request | Starts a new mare session in the `cwd` the client sends and returns its id. |
| `session/load` | request | Reopens a saved, inactive session in its original `cwd` and replays its history via `session/update` before responding: the current branch, including the conversation from before any compaction. |
| `session/resume` | request | Reopens a saved, inactive session in its original `cwd`. |
| `session/fork` | request | Starts a new session in the source session's `cwd` from the history of a session that is active in this server or saved and inactive, and returns the new id. The source session does not change. The history is not replayed; close the fork and call `session/load` to see it. This method is still marked unstable in ACP. |
| `session/list` | request | Lists saved, inactive sessions, optionally filtered by `cwd`. |
| `session/close` | request | Closes an active session. |
| `session/delete` | request | Permanently deletes a saved, inactive session listed by `session/list`, together with its child agent sessions. A session that is active in this server is refused as busy; close it first. |
| `session/set_config_option` | request | Changes a session's model, reasoning effort or permission mode. |
| `session/set_mode` | request | Changes a session's permission mode; the same operation as `session/set_config_option` with `mode`. |
| `session/prompt` | request | Runs one turn and returns the stop reason when it ends. A prompt sent while the session is compacting waits and runs after the compaction. |
| `session/cancel` | notification | Aborts the running turn of that session. |
| `session/request_permission` | server request | Asks the client to approve a tool or network operation. Options are `allow-once`, `reject-once`, and `allow-always` when offered. |

Each `session/new` creates a separate mare host for the given `cwd`, so several sessions in different folders can run side by side. Project trust is decided per session workspace: ACP honors explicit `--trust` and `--no-trust` flags first, then falls back to the saved decision in `trust.json` or `MARE_TRUST_DEFAULT` (see [Permissions](../use/permissions.md)). ACP never prompts interactively for project trust. Until a folder is trusted, its project plugins, skills and prompts do not load. Record a decision once with `mare trust` in that folder, or pass `--trust` / `--no-trust` explicitly.

The `mcpServers` supplied with `session/new`, `session/load`, `session/resume`, or `session/fork` are accepted for HTTP(S) and stdio transports; stdio commands must be absolute paths. SSE transport is not supported. See [MCP](../use/mcp.md) for mare's own MCP configuration.

### Permission modes

`session/new`, `session/load`, `session/resume` and `session/fork` return the [permission presets](../use/permissions.md) as ACP session modes (`modes`) and as the `mode` entry of `configOptions`: `read-only`, `auto`, `full-access`, then the presets you added yourself. Editors show them in their mode picker. While the current state is not a preset, it is listed too, as `custom` or `off`.

- In a trusted folder, picking a mode switches at once. The pick counts as your confirmation, also for `full-access`, so mare does not ask again.
- In an untrusted folder, only presets up to `untrusted_preset` (default `read-only`) are offered, plus the current one, and any other mode is refused. To unlock the rest, run `mare trust` in that folder, then open a new session.

Switching drops the approvals given for the session, as in the TUI; picking the mode that is already current changes nothing. The mode is saved with the session. `/permission` and `/yolo` are not available over ACP.

### Logging in from the editor

When the client declares `clientCapabilities.auth.terminal`, `initialize` returns one terminal auth method (`mare-login`) with `args: ["--login"]`. When the client instead sends the legacy `_meta["terminal-auth"]: true`, the method also carries `_meta["terminal-auth"]` pointing at the running `mare` binary with `args: ["login"]` (and `MARE_HOME` in `env` when set). Without either capability, `authMethods` is empty, and `-32000` errors still include the command to run.

`mare acp --login` runs the same login flow as `mare login` and exits with `mare login`'s exit codes (it never speaks ACP on stdout). It chooses the default model's provider when that provider can log in, and otherwise opens a picker in the terminal; without a TTY and with no default model it exits `2`. For OAuth and device-code providers, completing the login exits `0`.

For a provider that only accepts an API key, `mare login` never reads a typed key from the terminal. Both the `-32000` error text and `mare acp --login` (which exits `2` without showing the picker when that provider is the default) print the exact command:

```sh
printenv <VAR> | mare login <provider> --with-api-key
```

Running that command in a shell saves the key to `auth.json`, which the running agent server reads on every check without a restart. Setting `<VAR>` in your environment instead requires restarting the agent server, because its environment is fixed at launch.

### Prompts

Prompts accept text blocks, embedded text resources (preserving non-empty URIs), resource links, images, and audio blocks in their original order. Audio and video blocks (up to 8 MiB) are checked against the declared kind and encoded size limit in ACP, then validated and canonicalized in shared agent admission (base64, emptiness, MIME aliases, and container signatures) and stored in session spill rather than raw JSONL; unsupported kinds and invalid payloads return Invalid params before the turn starts. Embedded blob resources with `image/png`, `image/jpeg`, `image/gif`, or `image/webp` MIME types are treated as images, and `audio/*` or `video/*` blobs follow the same media checks; other embedded binary resources are refused. Resource links are represented as text, and adjacent text is joined with a blank line.

Image blocks are refused with an invalid-params error when the session's current model does not declare image input. `initialize` advertises image support for the connection because the model is selected per session and can change; image support is checked for each prompt containing images, since mare cannot decide this flag from a model at initialization before a session host exists.

A turn ends with one of these stop reasons:

| Stop reason | When |
|---|---|
| `end_turn` | The turn finished. |
| `cancelled` | `session/cancel` aborted it. |
| `max_tokens` | The last assistant message stopped because of length. |
| `max_turn_requests` | The turn reached `agent.max_turns`. |
| `refusal` | The provider refused or filtered the response. |

A provider error or persistence failure is returned as a JSON-RPC internal error, never as a successful `end_turn`. The exception is a missing or rejected provider credential, which returns `-32000` (Authentication required) with the reason in `error.data`: from `session/prompt`, and from `session/new`, `session/load`, `session/resume` and `session/fork` when the session's model has no credentials, or no model is configured and no provider is logged in. An unknown session id returns JSON-RPC error `-32002` (Resource not found). Calling `session/load`, `session/resume` or `session/delete` for a session that is already active in this server or locked by another mare process returns JSON-RPC error `-32602` (`Invalid params`) with structured `error.data`: `{ "code": "session_busy", "reason": "already_loaded" | "locked", "busy": true, "sessionId": "<id>", "message": "<detail>" }`.

### Streaming updates

While a turn runs, mare sends `session/update` notifications:

| ACP update | From |
|---|---|
| `agent_message_chunk` | Assistant text deltas. |
| `agent_thought_chunk` | Reasoning deltas. |
| `tool_call` | A tool call starting. `status` is `in_progress`, `title` is the tool name plus its `path` or `command` argument, `rawInput` is the arguments. |
| `tool_call_update` | A tool call finishing. `status` is `completed` or `failed`, and the content carries the tool's text and image output. |
| `usage_update` | Emitted when `usage/changed` reports `last_context` and a positive `context_window`, carrying `used` and `size`. |
| `current_mode_update` | Emitted when the session's permission mode changes, whether the editor or a plugin changed it, carrying `currentModeId`. |
| `config_option_update` | Emitted when the session's model, reasoning effort or permission mode changes in-session, carrying updated `configOptions`. |
| `session_info_update` | Emitted when the session is renamed (for example with `/name` or by a title plugin), carrying the new `title`; an empty name sends `title: null`. |

The `kind` of a tool call is derived from kernel tool metadata (`execute` when `command_tool` is set, `read` / `edit` from `side_effect`, and `other` otherwise or when metadata is unavailable during history replay).

## Limitations

- **Additional directories validation.** `session/new` accepts `additionalDirectories` (existing physical directories outside `cwd`, revalidated on resume). `session/load` and `session/resume` accept recorded `additionalDirectories` that pass revalidation and refuse unrecorded or invalid directories with `Invalid params`.
- **No arbitrary binary prompts.** Non-media embedded binary resources are refused (`image/png`, `image/jpeg`, `image/gif`, and `image/webp` blobs are accepted as images; `audio/*` and `video/*` blocks/blobs up to 8 MiB are accepted when the active model and wire support them).
- **No client file or terminal methods.** mare reads and writes files and runs commands itself. It does not call the editor's `fs/*` or `terminal/*` methods.

For programmatic control with approvals, host tools and the full session API, use the [RPC](rpc.md) interface.
