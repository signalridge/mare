# Permissions and sandbox

How mare decides what the agent may do: permission presets, approvals, rules, project trust and the operating-system sandbox, including what is not protected.

Two mechanisms work together. The sandbox is enforced by the operating system and limits what a spawned process can write, read and reach over the network. Approvals decide when mare asks you before a tool call that goes beyond the sandbox. Both are provided by the built-in `permissions` plugin; if you disable that plugin, mare runs with full access.

## Presets

A preset sets the sandbox level and the approval behaviour together. Choose one per session.

| Preset | Status bar | Sandbox | Asks |
| --- | --- | --- | --- |
| `read-only` | `READ` | Read everywhere. No writes. Network blocked (not on the default Windows tier, which cannot block it; see the sandbox section below). | Before a file write, and before anything that needs more than the sandbox gives. |
| `auto` (default) | `AUTO` | Write in the workspace and temporary directories. Network open unless you turn it off. | When the model asks to leave the sandbox, for tools that are not confined by it, and for dangerous commands (including destructive `git` commands; below). |
| `full-access` | `FULL` | None. | Explicit `prompt` rules, unanalyzable commands when a restrictive rule applies in scope, and dangerous commands (below). |

```sh
mare --permission read-only          # for this run
mare --yolo                          # same as --permission full-access
```

```lua
-- ~/.config/mare/init.lua
mare.plugin("permissions", { preset = "auto" })
```

Inside a session, `/permission` opens a picker, `/permission read-only` (or `auto`, `full-access`) switches directly, and `Shift+Tab` cycles through `read-only` → `auto` → `full-access` → `read-only`. `/yolo` switches to `full-access`; mare asks you to confirm. `/permission log` shows what was decided and why, `/permission caps` shows what the sandbox backend on this machine can enforce, and `/permission rules` [lists and revokes remembered rules and session grants](#reviewing-and-revoking). The session records its preset, so resuming restores it.

In an untrusted project (see below), an explicit CLI flag preset (`--permission` or `--yolo`) still wins first; otherwise mare starts in `untrusted_preset`, whose default is `read-only`, instead of the configured `preset` (including values set via `--set plugins.permissions.preset=...`), and downgrades to that ceiling if project trust is revoked. Pressing `Shift+Tab` in an untrusted directory still steps down directly to `read-only` (for example from `full-access`), and when the next preset in the cycle is `auto` or `full-access`, it opens the same picker as `/permission` with the current preset selected instead of raising permissions on a single keypress. Pressing `Esc` leaves the current preset unchanged, choosing `auto` applies to the session, choosing `full-access` still asks for confirmation, and switching presets never changes project trust. Editors connected over [ACP](../integrate/acp.md#permission-modes) switch presets with their mode picker; in an untrusted project they are offered only presets up to `untrusted_preset`.

In `auto` and `read-only`, shell commands run inside the sandbox without asking. If a command fails because the sandbox denied something, the model can retry it with a request for the narrowest extra right that the denial names: network access (to a host), write access to a path, or everything. That retry asks you. An approval applies to that one call and is never retried automatically.

The default Windows tier cannot control the network, and mare accepts that gap without refusing. To keep the `read-only` promise as far as it can, mare asks before every shell or command tool (`info.command_tool == true`, covering `bash`, `powershell`, and `mare.tool.command` tools) unless that exact unrestricted access (`all` / `danger-full-access`) was already approved or allowed by rule. For strict refusal instead, set `accept_partial` explicitly (see below).

### Customizing `auto`

```lua
mare.plugin("permissions", {
  preset = "auto",
  writable = { "~/.cache/pip", "/data/scratch" },   -- extra writable directories (must exist; use physical paths, not symlinks)
  deny_read = { "/home/alice/secrets" },            -- literal absolute paths the sandbox hides from reads
  accept_partial = { "fs_deny_read" },              -- required for deny_read; merges with default partial acceptances
  network = { default = "deny", allow = { "github.com", "*.npmjs.org" } },
})
```

Relative extra writable directories are resolved against the working directory. A directory that does not exist, or is not a directory, is skipped with a notice and flagged by `mare doctor`. A directory that exists but is a symlink, or lies behind one, is refused by the sandbox policy instead of being skipped; use its physical path. Setting `deny_read` requires `accept_partial = { "fs_deny_read" }` because backends do not yet verify path changes, aliases, or special mounts for per-policy deny rules (and on Windows, run `mare sandbox setup` to enforce `plugins.permissions.deny_read` via enhanced-tier ACLs). `network` is `true` (open), `false` (blocked) or a table with `allow`, `deny`, `default` and `allow_local`. A table is enforced through a local filtering proxy; see network policy below.

On Linux (bubblewrap) and macOS (Seatbelt), confined commands cannot read the standard credential stores: `~/.ssh`, `~/.aws`, `~/.azure`, `~/.gnupg`, `~/.kube`, `~/.docker`, `~/.netrc`, `~/.git-credentials`, `~/.config/gcloud`, `~/.config/gh`, `~/.cargo/credentials`, `~/.cargo/credentials.toml`, `~/.pypirc`; on Linux the keyrings and browser profiles `~/.local/share/keyrings`, `~/.mozilla/firefox`, `~/.config/google-chrome`, `~/.config/chromium` and `~/.config/BraveSoftware`; on macOS the browser profiles `~/Library/Safari` and, under `~/Library/Application Support`, `Google/Chrome`, `Chromium`, `BraveSoftware`, `Arc` and `Firefox`; and mare's own credential files (`auth.json`, its `auth.json.bak` recovery copy and the MCP OAuth tokens in `mcp-oauth` under the state directory). The Windows enhanced tier hides the same paths except the Linux and macOS profiles, plus its own browser profiles (Chrome, Edge, Brave, Firefox) and Windows Credentials (opt out with `mare sandbox setup --no-default-deny-read`). Linux and macOS have no switch to turn this off; you re-open one store at a time. To let commands use a store, for example `~/.ssh` for `git push` over SSH, list that path in `readable`. Naming any path inside a store, such as `~/.ssh/known_hosts`, re-opens the whole store, private keys included. A store also stays readable when a writable directory lies inside it. Approving a read during a session does not re-open a store; only `readable` does. Landlock alone and the Windows default tier cannot hide them.

## Approvals

When a tool call needs your decision, mare shows a dialog titled `Allow <tool>?` with the reason, the working directory and, for edits, a preview of the change.

| Choice | Key | Meaning |
| --- | --- | --- |
| Allow once | `y` | Run this call. |
| Allow for this session | `a` | Run this call, and the same call again without asking, for the rest of the session. For shell commands "the same" means the same command, directory and requested scope: approving `git push` does not approve `git push --force`. |
| Allow and remember | `A` | Save a rule and allow. For shell commands the rule is an argv prefix such as `git push`, saved in the rules file and used by every session. For tools that run outside the sandbox (such as MCP tools) it saves a rule in the rules file that allows every call to that tool in all projects and later sessions. For other tools it allows all calls to that tool for this session. |
| Deny | `n` | Refuse this call. You are asked for an optional reason, which the model reads in the tool result. |
| Deny and stop | `Ctrl+C` | Refuse and end the turn. |

`Esc` denies the call and lets the turn continue. Press `Ctrl+T` (`select.transcript`) while an approval dialog is open to inspect the full transcript without dropping or answering the pending prompt, then press `Esc`, `q`, or `Ctrl+T` to return to it. For a request for extra sandbox rights the choices are for this turn or for this session. Only one approval is shown at a time.

If the call comes from a sub-agent, the dialog names it. Sub-agents inherit the parent's effective preset and sandbox at spawn time: narrowing the parent tightens running sub-agents immediately, while widening the parent to a looser preset (such as `full-access`) resynchronizes unpinned sub-agents on continuation (`subagent_steer`) and auto-allows in-flight sandbox requests already covered by the parent's current preset, while explicit read-only sub-agents remain restricted (see [Subagents and side threads](subagents.md#permission-inheritance-and-parent-changes)).

### Reviewing and revoking

`/permission rules` lists the permission rules you saved with "Allow and remember", what you approved for this session or turn, the rules set in your configuration, and the ones added by plugins (with the plugin's name). `Ctrl+G` in the `/permission` picker opens the same list.

Press `Enter` or `Ctrl+D` on a remembered rule or a session entry to revoke it; mare asks you to confirm. Every mare session stops using a remembered rule at its next tool call, without a restart. If the rules file cannot be read, the list says why, and mare leaves the file as it is.

"This session" lists the tool rules and the exact calls you allowed for the session; "Granted access" lists each read path, write path and network host you granted for the session or turn. When approving a call for a narrower sandbox scope, such as `network` or `write:<path>`, adds a grant, the call appears only as that grant; if the access was already allowed, the call is listed under "This session". These entries belong to the session that lists them; a sub-agent's own are not shown. Revoking one changes later calls only: a command that is already running keeps the access it started with. Revoking a remembered rule does not end any session's own "Allow for this session" approval of the same command; revoke that in its session.

Configured and plugin rules are read-only here: edit your configuration, or disable the plugin. Without an interactive UI the command prints the list as text. The list is never sent to the model.

### Requesting additional permissions

The `permissions` plugin also registers the built-in `request_permissions` tool (see [Tools and shell mode](tools.md)). Instead of failing on a sandbox denial and retrying, the model can call `request_permissions` up front with `additional_permissions` (`read` paths, existing physical `write` directories, or `network` boolean / host allowlist), a required `justification`, and `scope` (`"turn"` by default, or `"session"`).

You can grant all or only part of the request. The tool returns JSON (`{ permissions, scope, expires }`) listing only newly approved or reused additional rights along with the grant expiration (`"turn_end"` for `"turn"` scope or `"session_or_policy_change"` for `"session"` scope); access already present in the baseline preset is omitted, and a denied request grants nothing. Subsequent calls within that turn or session reuse the approved scope without prompting again. If the host sandbox baseline changes (`sandbox/changed`, for example after switching presets or updating the host policy), mare clears all transient turn and session grants and session approval caches so stale grants never carry over.

### Approval policy

The approval policy is separate from the preset. It decides what happens to a request that would ask:

```sh
mare --approval-policy never    # reject every request without prompting
```

- `ask` (default): prompt you.
- `never`: reject requests without prompting. The sandbox still applies.
- `untrusted`: ask before every tool call except those that only read, even where the sandbox would allow it.
- A table `{ mode = "granular", categories = { tool = true, network = true } }` allows asking only for the listed categories and rejects the rest.

Set it with `mare.plugin("approvals", { policy = "never" })` (RPC `options.set {session_id: "...", values: {"plugins.approvals.policy": "never"}}`, `--set plugins.approvals.policy=never`) or `/approval never`. A sub-agent can only tighten the policy it inherits.

### Dangerous commands

Some commands ask in every preset, including `full-access`: `rm -f` / `--force` (including GNU unambiguous prefixes such as `--rec --forc`) and `find -delete` found statically anywhere in the script or through supported execution wrappers (`timeout`, `time`, `nice`, `nohup`, `stdbuf`, `command`, `builtin`, `exec`, `eval`, `xargs`, `sudo`, `doas`, `env` including `env -S`, `su`, `chroot`, `setsid`, `ionice`, `watch`, `flock`, `busybox`, `chronic`, `strace`, `ltrace`, `nsenter`, `unshare`, `taskset`, `rlwrap`, and `sh` / `bash -c`), as well as cross-platform / Windows `pwsh` / `powershell` `Remove-Item -Force` (including nested `-Command` / `-c` and Unicode dash parameter prefixes), `del /f`, and `rd /s /q`.

Static dangerous-command and argv matching intentionally covers only literal commands and those standard wrappers. It does **not** track:
- development runners (`npx`, `uv run`, `poetry run`, `mise exec`, `direnv exec`, etc.);
- interpreters, editors, and debuggers (`gdb -ex` / `gdb` `shell` / `!`, `vim -c`, `awk system()`, `expect`, etc.) or niche process supervisors (`s6`, `daemontools`);
- shells reading from standard input (`newgrp`, pipelines into a bare shell such as `... | sh`, unquoted heredocs fed to a shell) or runtime expansions and alias indirection (`x=rm; $x -f`, `$(...) -f`, `git -c alias.*`).

Unanalyzable commands still cannot match `allow` rules, and Bash/command pattern rules are static guardrails rather than a security boundary — the OS sandbox is the enforcement boundary where untrusted scripts may execute.

### Credential path reminders

By default (`plugins.permissions.sensitive`), mare asks before tool calls whose arguments reference literal credential paths such as `.env` and `.env.*` (`.env.example`, `.env.sample`, and `.env.template` are excluded, and `.envrc` is not matched), SSH private keys, `.netrc`, `.git-credentials`, `.npmrc`, `.pypirc`, or cloud and CLI credential directories. Configure `sensitive.enabled`, `sensitive.disable`, and `sensitive.patterns` to adjust this behaviour.

Credential path reminders are best-effort static/literal heuristics on tool arguments: dynamic path construction, variable expansion, wildcard globs (such as `.e*`), directory search tools (such as `grep -r`), or indirect reads inside opaque scripts may not trigger a reminder. When hard isolation is needed, configure `deny_read` (with `accept_partial = { "fs_deny_read" }`, or `mare sandbox setup` on Windows) so the OS sandbox itself denies reads.

In `auto` only (`full-access` unchanged), mare also asks before destructive `git` commands (`destructive_git`) that irreversibly discard uncommitted work or force-push remote history: `git reset --hard`, `git clean` with `-f` / `--force` (non-dry-run), `git checkout -- <paths>` (or `git checkout -f` / worktree path checkouts), `git restore` when it modifies the working tree (not `--staged` alone), and `git push --force` / `--force-with-lease` / `-f` (non-dry-run). Non-destructive forms such as `git reset --soft`, `git clean -n`, `git checkout <branch>`, `git restore --staged <paths>`, and `git push` do not prompt.

In headless runs nobody can answer, so dangerous commands that would ask are denied. Only a rule that allows that exact command (or turning the built-in off via `dangerous.disable`) lets one pass without asking.

```lua
mare.plugin("permissions", {
  dangerous = { rules = { { "git", "push", "--force" } } },   -- add your own argv prefixes (asks in every preset)
})
```

## Rules

Rules fix a decision for matching commands. They are checked against the parsed command: plain words joined by `&&`, `||`, `;` or `|` are split into segments, and every segment must match an allow rule. A command with `$(...)`, backticks, expansions, subshells, redirections (except fixed sinks like `/dev/null`), `eval` or a nested shell cannot be analyzed, so no allow rule applies to it. Plugins or `init.lua` can also listen on the `permission/parse` waterfall event to mark extra commands or segments as unanalyzable, or attach `deny_reasons` (tightening only; parsed results cannot be loosened).

```lua
mare.plugin("permissions", {
  rules = {
    { argv = { "git", "status" }, decision = "allow" },
    { argv = { "git", "push" },   decision = "prompt" },
    { argv = { "rm", "-rf" },     decision = "forbidden", justification = "never delete recursively" },
    { tool = "my_unconfined_tool", decision = "allow" },
  },
})
```

`decision` is `allow`, `prompt` (always ask) or `forbidden` (always deny), and each rule must match at least one selector (`argv`, `tool`, `path`, or `op`; `tool` cannot be combined with `argv`, and `path`/`op` cannot be combined with `argv`). When several rules match, the strictest wins: `forbidden`, then `prompt`, then `allow`. Optional fields are `path` (path glob), `op` (`"read"`, `"write"`, `"create"`, or `"delete"`), `cwd` (a glob such as `~/src/**`), `env` (`"local"` or a remote environment id; when omitted, `allow` rules match local calls only while `prompt` and `forbidden` match everywhere — see [Remote execution environments](remote-environments.md)), `scope` (`"all"`, `"danger-full-access"`, `"network"`, `"workspace-write"`, `"network:<...>"`, or `"write:<path>"`), `deny_args`, `justification`, `name`, `description`, and `expires` (`"session"` or `"never"`). Rules saved with "Allow and remember" live in `~/.local/state/mare/permissions.json`, which several sessions share safely; review or revoke them with `/permission rules`, or set `rules_file` to move the file.

## Project trust

A project can ship code and prompts that mare would load: `.mare/plugins`, `.mare/init.lua`, `.mare/skills`, `.mare/prompts`, `.mare/SYSTEM.md`, and `.mare/APPEND_SYSTEM.md` from the project resource root (nearest directory with `.mare/` or `.mcp.json`, up to the git root). Trust probing checks upward to the git root for `.agents/skills`; when loading skills, default relative skill directories are resolved once against `mare.project.root`. Project resources load only if you trusted the resource root (with no deny along the path to it). Decisions are stored in `~/.local/state/mare/trust.json`.

```sh
mare trust              # trust the current project; pass a directory with mare trust <dir>
mare trust --revoke     # stop trusting it
mare --trust          # trust it for this run only; saves nothing
mare --no-trust       # distrust it for this run, whatever was saved
```

The first time you open mare in a directory with such resources (or inside a git repository), the interactive TUI shows a trust overlay listing discovered resources by group (project config with a full-API warning for `.mare/init.lua`, plugins, skills, prompt templates, system prompt files, and sanitized MCP server names with executable basename or URL host only; press `e` to expand or collapse groups with more than six items). The overlay offers four choices: **Trust and load** (saved to `trust.json`), **Trust this session only** (loads project resources for the current session without saving), **Don't trust** (saved), and **Not now** (`Esc`, ask again next time). Headless and RPC runs never ask: untrusted resources stay unloaded, permissions fall back to `untrusted_preset` (`read-only` by default) unless overridden with `--permission` or `--yolo`, and mare prints a note to stderr unless you pass `--trust` (trust for this run without saving) or saved trust already exists. The `trust_default` option (`ask`, `trust` or `distrust`) sets the default for directories with no saved decision.

Trust only covers loading project files. MCP servers from the project have their own approval; see [MCP](mcp.md).

## The operating-system sandbox

The sandbox confines the processes mare starts for tools (the `bash` tool, other command tools) and file access made by mare's own file primitives, using the session's current preset. There are three levels: `read-only`, `workspace-write` and `danger-full-access`. Inside `workspace-write` the writable roots are the working directory, extra workspace directories added with `--add-dir` or `/add-dir` (existing absolute physical directories that do not overlap host-protected or project-protected paths), the platform temp areas and `writable`. Inside the workspace, `.git`, `.mare` and `.agents` stay read-only for confined processes, and a missing `.mare` or `.agents` cannot be created when the backend reports `fs_protect`; Landlock and the Windows tiers do not. When the project resource root (the nearest `.mare/` or `.mcp.json` up to the git root, see [MCP](mcp.md)) lies inside a writable root, its `.mare` and an existing `.mcp.json` stay read-only too, with the same backend caveat. A missing `.mcp.json` can be created, but its servers still do not start until you approve them.

![Three-platform OS sandbox backends and probed capabilities](../../assets/diagrams/sandbox-backends.svg)

When a command escalates with `write:.git` inside a git linked worktree or submodule where `.git` is an existing pointer file (`gitdir: ...`), mare resolves the target `gitdir` strictly without symlinks instead of widening the surrounding workspace. For a valid linked worktree (verified `commondir`, `worktrees/` ancestry, `objects`/`refs`/`HEAD` layout, and matching `gitdir` backlink), `write:.git` grants write access to both the worktree's `gitdir` and the shared repository `commondir`; existing symlinked or malformed `.git` pointers and backlinks are rejected. If `.git` itself does not exist, `write:.git` follows the ordinary missing-file branch and requests write scope for its existing parent directory (which still requires the applicable approval).

| Platform | Backend | Notes |
| --- | --- | --- |
| Linux | bubblewrap (`bwrap`), then Landlock | `bwrap` must be installed and able to create namespaces. It mounts the host root read-only, with a private `/proc`, `/dev` and PID namespace, and binds the writable roots. Network is blocked with a network namespace; filtered networking uses a loopback-only namespace bridged to the proxy. If `bwrap` is unusable, Landlock is used: file writes and reads are restricted, and sockets are blocked with seccomp, but it cannot protect `.git` and `.mare` or provide domain filtering. When `bwrap` is installed but fails its probe, `mare doctor` and `/permission caps` say why (for example restricted user namespaces). |
| macOS | Seatbelt (`/usr/bin/sandbox-exec`) | A profile that denies file writes except the writable roots and can restrict reads, outbound network and Unix sockets. |
| Windows, default tier | Restricted token, Low integrity, ACL grants | Writes are confined. Reads and the network are not controlled, and mare reports this as partial. mare accepts the missing network control by default (see the paragraph on approvals above). |
| Windows, enhanced tier | Dedicated sandbox accounts, setup-time deny-read ACLs, firewall filters | Install once with `mare sandbox setup` (asks for elevation). Setup applies deny-read ACLs to credential and browser paths for the sandbox account, but `windows-user` does not declare per-call `fs_deny_read` (nor allowlist `fs_read`), so strict calls requesting explicit `deny_read` are refused unless partial protection is accepted. Network is filtered, but the filter's proxy ports are shared by all sandboxed calls, so per-call network isolation is not enforced and the sandbox does not report `net_block` or `net_proxy`. `mare sandbox status` runs a self-test; `--require-full` exits non-zero unless everything is enforced; because per-call network isolation is not, it currently exits non-zero even when the self-test passes. `mare sandbox setup --remove` undoes the setup. If the self-test fails, mare falls back to the default tier and reports why. |

mare probes each backend on demand and caches which capabilities actually work (`fs_read`, `fs_deny_read`, `fs_write`, `fs_protect`, `fs_host_protect`, `net_block`, `net_proxy`, `unix_socket`). A preset that needs a capability the backend lacks is refused with `SANDBOX_INSUFFICIENT`, naming it, instead of running weaker. If no backend works, commands are refused with `SANDBOX_UNAVAILABLE`; mare never runs them unconfined silently. The default exceptions are a missing `fs_protect`, which is accepted and reported as partial on every platform, and a missing network control on the default Windows tier. To accept other gaps explicitly:

```lua
mare.plugin("permissions", { accept_partial = { "network" } })
```

An explicit `accept_partial = {}` means strict refusal; any non-empty `accept_partial` list merges with the implicit defaults above. Run `mare doctor` to see the backend and capabilities for your machine, or `/permission caps` in a session.

### Network policy

In `auto`, `network = true` leaves the network open for sandboxed commands (the built-in `web_fetch` HTTP client still blocks private, loopback, link-local, and metadata IPs by default). `false` blocks it. A table with `allow` / `deny` hosts and `default` sends traffic through a local proxy that filters by host; the sandbox lets the command connect only to that proxy. Unix sockets are blocked while the network is restricted; per-socket exceptions (`unix_sockets`) apply only on backends that support them (Linux's seccomp `AF_UNIX` path does not support per-socket allowlists). Setting proxy environment variables alone never counts as enforcement.

## What is not protected

- Reads are open by default: under `auto` and `read-only`, a confined command can read any file your user can, except the default credential stores above and paths listed in `deny_read`. Under Landlock alone and the Windows default tier, the credential stores are readable too. Anything read can be sent to the model provider.
- `auto` allows outbound network unless you change `network`.
- With the network open (the `auto` default), a confined command can connect to host Unix sockets it can reach, such as the user D-Bus/systemd bus under `/run/user/<uid>/` or the Docker socket. The services behind them act with your rights outside the sandbox. Setting `network = false` or an `allow` / `deny` table blocks Unix sockets.
- `full-access` and approved unconfined tool calls run without a sandbox. Under `auto`, tools outside the local sandbox (such as MCP tools) ask before running.
- Landlock and the Windows default tier do not protect `.git` or `.mare`; the Windows default tier does not control reads or network.
- The sandbox is not a VM: it shares your kernel, user, and home directory. Approving `write:.git` lets a command edit git hooks that execute outside the sandbox.
- Direct `!cmd` (and `!!cmd`) shell commands run unsandboxed and bypass approval prompts.
- Prompt injection is not solved by sandboxing: read approval prompts before pressing `y`.
- Shell side effects cannot be reverted with `/rewind`; see [Sessions](sessions.md).
