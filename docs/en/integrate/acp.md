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
| `-e`, `--effort <EFFORT>` | Reasoning effort. |
| `--tools <TOOLS>` | Enable only these tools (comma separated). |
| `--append-system-prompt <TEXT>` | Append text to the system prompt. |
| `--set <KEY=VALUE>` | Override a config value, such as `--set permission=read-only`. |
| `--no-plugins` | Skip packages, user plugins and project plugins. |
| `--clean` | No user or project config, no user plugins, no packages. |

For example, a read-only server pinned to one model:

```json
{ "command": "mare", "args": ["acp", "--model", "openai/gpt-6.1-terra", "--set", "permission=read-only"] }
```

The session flags (`-c`, `-r`, `--no-session`) and `--permission` are not options of `mare acp`. Use `--set permission=...` instead; the values are `read-only`, `auto` and `full-access` (see [Permissions](../use/permissions.md)).

## What is implemented

The server implements these messages:

| Message | Kind | Behavior |
|---|---|---|
| `initialize` | request | Echoes the client's protocol version and declares no optional agent capabilities. |
| `session/new` | request | Starts a new mare session in the `cwd` the client sends and returns its id. |
| `session/prompt` | request | Runs one turn and returns the stop reason when it ends. |
| `session/cancel` | notification | Aborts the running turn of that session. |

Each `session/new` creates a separate mare host for the given `cwd`, so several sessions in different folders can run side by side. Project trust is decided per session folder from the saved decision (see [Permissions](../use/permissions.md)). ACP cannot prompt, so only a recorded decision (or `MARE_TRUST_DEFAULT`) counts, and `--approve` and `--no-approve` do not apply. Until a folder is trusted, its project plugins, skills and prompts do not load. Record a decision once with `mare trust` in that folder.

### Prompts

Text blocks and embedded text resources in the prompt are joined with a blank line and sent as the user message. Other block types, such as images, are ignored.

A turn ends with one of these stop reasons:

| Stop reason | When |
|---|---|
| `end_turn` | The turn finished. |
| `cancelled` | `session/cancel` aborted it. |
| `max_tokens` | The last assistant message stopped because of length. |

A provider error, a persistence failure or an unknown session id is returned as a JSON-RPC internal error, never as a successful `end_turn`.

### Streaming updates

While a turn runs, mare sends `session/update` notifications:

| ACP update | From |
|---|---|
| `agent_message_chunk` | Assistant text deltas. |
| `agent_thought_chunk` | Reasoning deltas. |
| `tool_call` | A tool call starting. `status` is `in_progress`, `title` is the tool name plus its `path` or `command` argument, `rawInput` is the arguments. |
| `tool_call_update` | A tool call finishing. `status` is `completed` or `failed`, and the content is the tool's text output. |

The `kind` of a tool call is `read` for `read`, `edit` for `write`, `edit` and `apply_patch`, `execute` for `bash`, and `other` for every other tool, including MCP tools.

## Limitations

- **No permission prompts in the editor.** mare does not send `session/request_permission` or any other client request. Approvals cannot be shown in the editor, so choose the permission preset when you register the server, with `--set permission=...`.
- **No session modes.** The server does not advertise ACP session modes and does not implement `session/set_mode`. The mare permission preset is fixed for the server process by the option above.
- **No `session/load`.** The server does not advertise `loadSession`, so an editor cannot reopen an earlier conversation through ACP. Sessions are still saved by the session plugin and can be resumed from the terminal (see [Sessions](../use/sessions.md)).
- **Text prompts only.** The server declares no image or audio prompt capability, and it ignores the `mcpServers` list the client sends in `session/new`. MCP servers come from mare's own configuration (see [MCP](../use/mcp.md)).
- **No client file or terminal methods.** mare reads and writes files and runs commands itself. It does not call the editor's `fs/*` or `terminal/*` methods.
- **No authentication step.** `initialize` returns no auth methods.

For programmatic control with approvals, host tools and the full session API, use the [RPC](rpc.md) interface.
