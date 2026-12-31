# Remote execution environments

Run file reads and shell commands inside a remote dev box, container, or custom launcher while keeping the TUI, session log, credentials, and model requests on your machine.

The built-in `environments` plugin manages remote environment declarations, session bindings, background connections, and `/env`. Remote targets run the same `mare` binary as `mare exec-server --stdio` over standard input and output; no listening port is opened and no config, plugins, credentials, or sessions are loaded on the target.

## Prerequisites and installing `mare` on the target

mare never installs the executor automatically. Install `mare` on the target machine (or inside the container image) before connecting.

By default, `ssh` and `docker` declarations look for `~/.local/bin/mare`. If the binary lives elsewhere on the target, set `bin` on the declaration. When the executor cannot be started (launcher exit `126` or `127`), mare reports `ENV_EXECUTOR_MISSING` and points at the configured `bin` path.

Remote targets must be POSIX (`linux` or `macos`). Your local machine (the controller) may be any OS.

## Configuration

Declarations live only in your **user** configuration (`~/.config/mare/init.lua`) or are registered by trusted plugins via `ctx.environments:declare`. Project config (`.mare/init.lua`) cannot declare, override, or select environments.

```lua
-- ~/.config/mare/init.lua
mare.plugin("environments", {
  default = nil,                -- id used for new TUI and headless sessions without --env
  connect_timeout_ms = 30000,   -- handshake deadline in milliseconds
  list = {
    ["dev-box"] = {
      ssh = "dev-box",
      cwd = "/home/me/project",
      -- bin = "~/.local/bin/mare",
    },
    ["app"] = {
      docker = "myapp-dev",
      -- docker_context = "remote-ctx",
      cwd = "/workspace",
    },
    ["sbx"] = {
      command = { "sandbox-cli", "exec", "i-123", "--" },
      args = {},
      env = { SANDBOX_TOKEN = "..." }, -- sensitive; extra env for the launcher process only
      cwd = "/work",
      sandbox = "inherit", -- or "none"
    },
  },
})
```

### Declaration fields

| Field | Description |
| --- | --- |
| `ssh` | SSH host alias or target. Must not start with `-`. |
| `docker` | Container name or ID. Must not start with `-`. |
| `docker_context` | Optional Docker context (`docker --context <ctx>`). Must not start with `-`. |
| `command` | Launcher executable string or argv array. Appends `<bin> exec-server --stdio` unless `args` / `command` already contain `exec-server`. |
| `args` | Extra argv entries appended after `command`. |
| `cwd` | Required absolute POSIX starting directory on the target. |
| `bin` | Path to `mare` on the target (default `~/.local/bin/mare`). Leading `~/` is preserved for remote shell expansion. |
| `env` | Extra environment variables for the launcher process only (marked sensitive). The controller's environment is scrubbed first (`PATH`, `SSH_AUTH_SOCK`, and standard basics are kept; host `*_API_KEY` secrets are dropped). |
| `sandbox` | `"inherit"` (default) or `"none"`. Stored in the declaration fingerprint. See [Permissions and sandbox](#permissions-and-sandbox) below. |

Environment IDs must match `[a-z0-9][a-z0-9-]*` (1–64 characters). `local` and `default` are reserved.

### SSH host-key behavior

For `ssh` declarations, mare invokes:

```text
ssh -T -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=15 -o ServerAliveCountMax=3 -o StrictHostKeyChecking=accept-new <host> '<bin> exec-server --stdio'
```

- `BatchMode=yes` disables interactive password prompts (use SSH keys or an agent).
- `StrictHostKeyChecking=accept-new` records a host's key on the first connection and fails if that key later changes.
- Because command-line `-o` options override `~/.ssh/config`, if you want strict verification (`StrictHostKeyChecking=yes`), pre-seed `known_hosts` and use a `command` declaration with your own `ssh` options:

```lua
["strict-box"] = {
  command = {
    "ssh", "-T",
    "-o", "BatchMode=yes",
    "-o", "StrictHostKeyChecking=yes",
    "dev-box",
  },
  cwd = "/home/me/project",
}
```

## Binding a session (`--env`, `--env-cwd`, `/env`)

At startup:

```sh
mare --env dev-box
mare --env dev-box --env-cwd /home/me/other-repo
mare -p --env dev-box "inspect README.md"
```

- `--env <id>` binds a new session to a declared remote environment (or `--env local` to override `default`).
- `--env-cwd <path>` overrides the starting directory for that session (must be an absolute POSIX path and requires `--env`).
- Resuming a session restores its recorded binding automatically. `/new` keeps the current binding, and `/fork` copies it.
- Passing `--env` with a different ID when resuming a session that already has messages or a binding is refused.

Inside a session:

- `/env` or `/env list` shows configured environments, kinds, working directories, connection statuses, and executor versions (the active binding is marked with `*`).
- `/env status` also prints the last connection error if any.
- `/env use <id> [cwd]` switches the environment before the session's first turn (`/env use local` returns to this machine). Switching is refused after the first turn. Switching to a remote environment is also refused if the session already has extra local directories added via `--add-dir` / `/add-dir`.
- `/env reconnect` closes the current executor handle and opens a new connection with the same declaration fingerprint (a new connection epoch).

### Which sessions bind

`plugins.environments.default` applies only to sessions whose origin is `tui` or `headless`.

- `mare acp` sessions always stay local and ignore `default`. Passing `--env` to `mare acp` is refused (`--env cannot be used with mare acp: ACP sessions run in the editor's environment`).
- RPC and web sessions stay local in v1 and ignore `default`.
- Subagents spawned inside a remote-bound session inherit the parent's binding and share the same executor process (provided the declaration fingerprint matches).

## What runs on the target vs. what stays local

| Surface | In a remote-bound session |
| --- | --- |
| `read`, `ls` | Run on the target through `Target.fs`. |
| `bash` (foreground only) | Runs on the target through `Target.proc.run` without a remote sandbox. `run_in_background`, `stdin`, `tty`, timeout-to-background, and the persistent shell are refused with `ENV_UNSUPPORTED`. |
| `!cmd` / `!!cmd` | Run on the target through `Target.proc.run`, without approval (because you typed them). |
| `write`, `edit`, `apply_patch` | Run on the target without a remote sandbox. Files are read before they are changed, and a write replaces the file in one step on the target. `/rewind` restores remote files while the session is bound to the same environment; a file that cannot be restored is reported and nothing local is touched. |
| Local-machine tools (`job_*`, `powershell`, tools with `access`/`command_tool` or `target = "local"`) | Hidden from the model's tool list. Forced calls fail with `ENV_UNSUPPORTED` without touching this machine. |
| Web, MCP, hooks | Stay on your machine. |
| `@path` attachments | Resolved and read on the target through `Target.fs` (files, directories, and `:line` / `:start-end` ranges). Paths that exist only on this machine are reported as not found on the target and never attached locally. Images and other binary files are skipped with a note pointing at `read`. Pasted images are unaffected. Attached blocks and skip notes carry the `<env>:<path>` label. |
| `@` completion | Disabled while bound remote (shows a one-time notice). Restored after `/env local`. |
| User-global `AGENTS.md` (config dir) | Kept. |
| Local project `AGENTS.md` / `CLAUDE.md` (launch dir and subdirectory appends on `read`) | Dropped while bound remote. Restored after `/env local`. |
| Local skills (system prompt, `$name`, `/skills`, `/skill:*`) | Dropped while bound remote, because the target-aware `read` tool cannot open local paths. Restored after `/env local`. |
| Local project config, `.mare/plugins`, trust | Unchanged; loaded from the launch directory before the binding is known. Launch from a neutral directory or a matching local checkout if you want to avoid unrelated project config. |
| `--add-dir` / `/add-dir` | Refused (`extra directories are local; not available on <id>`). Passing `--add-dir` and `--env` together fails startup; `/env use <id>` refuses a session that already has extra local directories. |
| Session storage, `-c`, picker scope | Stored locally and keyed on the local launch directory. The `/resume` picker adds `<env>:<cwd>` to rows (and `env` to the preview) for bound sessions; sessions without a binding record look unchanged. |
| `ctx.fs` (web file views) | Stays local. |

## Disconnect and failure semantics

Connections open in the background when a session binds or resumes so startup does not block. The first target-aware tool call (or `@path` attachment) waits up to `connect_timeout_ms` (`@path` resolution also applies a bounded per-message wait).

mare **never** falls back to running a remote call locally:

| Error code | Meaning |
| --- | --- |
| `ENV_OFFLINE` | The launcher or handshake failed, or timed out. The call did not run. |
| `ENV_EXECUTOR_MISSING` | Launcher exited `126` or `127`. Install `mare` on the target or adjust `bin`. |
| `ENV_EXECUTOR_VERSION` | Protocol major version mismatch between local and remote `mare`. |
| `ENV_LOST` | The connection dropped while a call was in flight. The outcome is unknown; inspect the target before repeating it. Calls are never retried automatically. |
| `ENV_CHANGED` | The declaration fingerprint or bound `cwd` changed between approval and execution (or between parent and subagent). Reconnecting the same declaration does not trigger `ENV_CHANGED`. |
| `ENV_NOT_DECLARED` | The resumed session is bound to an environment ID that is no longer configured. |
| `ENV_UNSUPPORTED` | The tool or option is not available on a remote environment yet. |

## Permissions and sandbox

Remote sandboxing is not implemented yet. Target-aware calls on a remote environment run unconfined (marked `unconfined = true` with `environment = <id>`):

- Under `auto` and `read-only`, every remote tool call (including `read` and `ls`) asks for approval. The approval dialog shows `Environment: <id>`.
- Under `full-access` (`--yolo`), remote tool calls run without asking (except dangerous commands and explicit `prompt`/`forbidden` rules).
- Launcher processes themselves run unconfined on your machine with a scrubbed environment.

### Scoping permission rules with `env`

Permission rules in `plugins.permissions.rules` and saved rules support an optional `env` field (see [Permissions and sandbox](permissions.md#rules)):

- `env = "local"`: matches local calls only.
- `env = "<id>"`: matches calls targeting that remote environment ID only.
- `env` omitted: matches local calls normally. On a remote call, omitted-`env` `allow` rules do **not** match (so a local "Allow and remember" never auto-runs on a remote host), while `prompt` and `forbidden` rules still apply conservatively everywhere.

Rules saved with "Allow and remember" from a remote approval record `env = "<id>"`.

Note that a `path` rule with `decision = "allow"` does not let a remote tool call run without asking, even when it sets `env = "<id>"`, because remote calls currently run without a sandbox (for example `{ "path": "~/proj/**", "env": "dev-box", "decision": "allow" }` still asks); a `tool` rule or an `argv` rule with `env = "<id>"` does (for example `{ "tool": "read", "env": "dev-box", "decision": "allow" }` or `{ "argv": ["git", "status"], "env": "dev-box", "decision": "allow" }`).

## Current limitations

The following are not available yet:

- Remote background jobs (`run_in_background`, `stdin`, timeout-to-background, `job_*`), remote PTY, and persistent remote shell sessions.
- Remote OS sandbox enforcement (remote calls currently run unconfined and ask under `auto`).
- Remote `@` completion.
- Remote project instructions (`AGENTS.md`) and remote skills.
- Remote MCP servers, web tools, or hooks (all three stay on your machine).
- Web file views (`ctx.fs`) on the target.
- Multiple attached environments in a single session.
- Windows remote targets (v1 targets are POSIX).
- Interactive SSH password prompts (SSH uses `BatchMode=yes`).
- Loading `.mare/init.lua`, plugins, hooks, or `.mcp.json` from the remote target.
