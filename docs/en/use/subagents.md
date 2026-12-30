# Subagents and side threads

mare supports two ways to isolate work from your main conversation: persistent child agents (`subagent`) that execute tasks in separate threads, and ephemeral side threads (`/side`, `/btw`) for quick questions that never enter the session log.

## Subagents

The `subagent` plugin lets the model spawn independent child sessions with their own session context; by default they inherit the parent working directory unless `cwd` is set, with per-type or per-call tool allowlist and model override. Child threads are tracked by the host's `AgentRegistry` (`crates/mare-host`), bounded by core `agents` limits, and persisted under `sessions/<project>/agents/<run>/<seq>-<label>.jsonl`.

### Tools exposed to the model

| Tool | Role |
|---|---|
| `subagent` | Start a child agent with `prompt`, optional `type`, `fork` (`"none"`, `"all"`, or turn count), `description` (a short summary of the task, also used as its label when there is no `name`), `name`, `cwd`, `model`, `effort`, `tools`, `system`, and `wait` (`false` by default). |
| `subagent_wait` | Block until a child finishes (or until `timeout_ms`), returning its final output. |
| `subagent_steer` | Send a steering message into a running child agent. |
| `subagent_resume` | Continue a completed child by `id` (or unique name) with a follow-up `prompt`, keeping its earlier conversation; `wait` is `false` by default. Only completed subagents of the current session can be resumed: running, failed, cancelled and interrupted ones are refused. |
| `subagent_cancel` | Cancel a subagent and its descendants. |
| `subagent_list` | List subagents spawned in the current session with their ids, names, statuses, and tasks. |

By default, `subagent` starts the child in the background. When it finishes, mare delivers a one-line completion summary (`[subagent <id> finished: <status>...]`) to the parent, attaching a `<subagent-output agent="…">` block only when the child produced output or error text. Set `wait = true` to block on the result inline. `subagent_resume` behaves the same way.

A background subagent belongs to the mare process that started it. Closing the terminal ends that process too, unless the session is [detachable](background.md). If the process exits or crashes before the subagent finishes, resuming the session marks it `interrupted`: `subagent_list` and `subagent_wait` report that status, and the model gets one notice naming the subagent and its transcript so it can start the work again.

What a subagent spends is added to the parent session's cost when it ends; see [Subagent spend](usage-and-compaction.md#subagent-spend).

### Built-in subagent types

| Type | Purpose | Tool scope |
|---|---|---|
| `general` | General delegated implementation or investigation work | Inherits available tools and permissions from the parent |
| `explore` | Inspect code and locate evidence without modifying files | `read`, `ls`, `bash` (read-only sandbox) |
| `plan` | Design a concrete implementation plan without modifying files | `read`, `ls`, `bash` (read-only sandbox) |

Subagents of type `explore` or `plan` and the `/review` reviewer keep the default system prompt (working directory, environment, AGENTS.md, rules including the untrusted-content rule, skills and the sandbox) and add their role to it. With a `SYSTEM.md` replacement active, these subagents use `SYSTEM.md` like `general` does and their role text is not added; they stay read-only through their permission. A session started with `--agent explore` or `--agent plan` adds the role to its system prompt, `SYSTEM.md` included.

### Custom subagent types

Define reusable agent types as Markdown files with YAML frontmatter in `~/.config/mare/agents/*.md` or (for trusted projects) `.mare/agents/*.md`:

```markdown
---
name: security-auditor
description: Audits changes for auth, path traversal, and secret leaks.
when_to_use: Use before merging changes to auth, RPC, or sandbox code.
tools:
  - read
  - ls
model: anthropic/claude-sonnet-5-6
effort: high
---

You are a read-only security reviewer. Report concrete findings with file and line numbers.
```

Frontmatter fields: `name`, `description` (required), `when_to_use`, `tools`, `disallowed_tools`, `skills`, `model`, and `effort`. The Markdown body becomes the agent's whole system prompt: it replaces the default prompt, so the agent is not told its working directory, environment or AGENTS.md unless the body says so.

`skills` names the [skills](skills.md) the agent is offered:

```markdown
---
name: docs-writer
description: Writes user docs in the house style.
skills: [docs-style]
---

You write user documentation. Follow the docs-style skill.
```

- Without `skills`, the agent is offered none: its body is the whole prompt. Types that keep the default prompt, like `general`, `explore` and `plan`, are offered every skill.
- With a list, those skills are listed after the body. Skills the model may not load by itself stay hidden, and a name that is not installed is logged and skipped.
- `skills: []` offers none.

A caller of `ctx.subagent:start` can pass `skills` to replace the type's list for one child. A child resumed later keeps the list it was started with. A session started with `--agent` applies the type's `skills` selection to its root prompt too, and `mare doctor` warns about type skill names that are not in the loaded skills. It only filters the listing and is not an access boundary: an agent that can read files can still open any skill's file.

> `tools` filters tool names only; custom subagents inherit the parent's permission ceiling. To enforce a read-only boundary, omit mutating tools such as `bash` or launch with `--permission read-only` (for example `mare --permission read-only --agent security-auditor`; built-in `explore`, `plan`, and `/review` set `permission = "read-only"`).

Add extra search paths in `init.lua` (project-relative directories require trust):

```lua
mare.plugin("subagent", {
  extra_agent_dirs = { ".mare/custom-agents" },
  notify_inline_bytes = 4096,
})
```

### Limits and approvals

Root-shared thread limits are configured in `mare.setup`:

```lua
mare.setup {
  agents = {
    max_active = 16, -- total live descendant threads across the tree (0 disables delegation)
    max_depth = 4,   -- maximum nesting depth from the root session
  },
}
```

When a subagent requests an approval that leaves its sandbox, the `agent-approvals` plugin forwards the request to the parent session's UI (`agent/approval-dialog`). A queue line below the input shows pending child approvals in arrival order, and the dialog names the requesting child.

#### Permission inheritance and parent changes

- **Spawn-time inheritance**: a subagent inherits the parent's live effective permission preset, sandbox policy, and approval policy at the moment it starts. A `general` subagent started after the parent switches to `full-access` (`FULL`) inherits `full-access` with no sandbox ceiling; explicit read-only agents (`explore`, `plan`, `/review`, or `permission = "read-only"`) stay pinned to `read-only` regardless of the parent's preset.
- **Parent narrows while running**: switching the parent to a stricter sandbox policy (e.g. `full-access` → `auto` or `read-only`, or revoking project trust) immediately tightens the sandbox ceiling of every attached descendant VM and applies to already-reserved descendants on attach, affecting their subsequent tool calls and clearing stale grants. Tool calls already in flight keep their frozen execution policy until they finish; preset switches that keep the same sandbox policy and tighten only approval behavior (such as custom `danger-full-access` presets with `like = "read-only"`) take effect on new spawns or continuation (`subagent_steer`).
- **Parent elevates while running**:
  - For unpinned inheriting subagents (such as `general`), continuing the subagent (`subagent_steer` / `mare.subagent.steer`) resynchronizes its permission preset and sandbox ceiling to the parent's current preset, so writes and `request_permissions` within the wider preset succeed without prompting.
  - If an already-running unpinned subagent sends a sandbox approval request after the parent has switched to a wider preset (such as `full-access`), the parent evaluates the request against its current preset and auto-allows sandbox access already permitted by that preset (while still prompting for dangerous commands and explicit `prompt` rules, and denying `forbidden` rules, consistent with the main session's `full-access` behavior).
  - Explicitly pinned read-only subagents (`explore`, `plan`, `/review`, or explicit `permission = "read-only"` / `permission_ceiling`) are never widened on continuation or auto-allowed by a looser parent preset.

#### Policy voters and hooks in `init.lua` vs. plugins

Child subagent hosts start with `load_init = false`, so `~/.config/mare/init.lua` and `.mare/init.lua` are not evaluated in child agents. Any `mare.on` listener or `mare.policy.voter` closure installed in `init.lua` applies **only to the parent session** and is absent from child agents' decision buses.

User plugins (`~/.config/mare/plugins/*.lua`), trusted project plugins (`.mare/plugins/*.lua`), and installed plugin packages still load in child hosts (`mare.mode == "child"`). To enforce a policy voter such as `tool/before` across both the parent session and delegated subagents, register `ctx.policy:voter(...)` inside a plugin's `apply(ctx)` (or install a shell-hook package from `mare-plugins`). See [Hooks, status line, and notifications](../configure/hooks.md#scope-in-child-agents-subagent).

### Inspecting subagents with `/agents`

Run `/agents` (or press `Left` on an empty input) to open the agent list. It shows active subagents, workflow members, background jobs, and (in the Peers tab) other running `mare` sessions on the machine.

- Press `Enter` on a subagent to view its live transcript read-only.
- Press `Alt+Left` / `Alt+Right` to cycle between subagent views.
- Press `Esc` to return to the list, or `Ctrl+G` to jump to `/resume`.

## Side threads (`/side` and `/btw`)

The `conversations` plugin runs ephemeral, parent-isolated side conversations branched from the committed history of your current session. Side threads never write messages to the session JSONL file.

```text
/side why did the test fixture skip line 42?
/btw what does EADDRINUSE mean here?
```

`/side` and `/btw` share the same entrypoint:

| Command | Action |
|---|---|
| `/side` or `/btw` | Open an empty side thread widget above the editor |
| `/side <question>` / `/btw <question>` | Open a side thread and send the question immediately |
| `/side toggle` | Show or hide the active side thread |
| `/side back`, `/side close`, `Esc`, or `Ctrl+D` (when empty) | Close and discard the side thread |

While a side thread is open, prompts you type in the input go to the side thread rather than the main agent, and the widget header displays the parent agent's live state (`idle`, `working`, or `blocked`). In the input box, only safe inspection commands (`/side`, `/btw`, `/help`, `/status`, `/session`) run inside a side thread, and any tool calls executed by the side loop run under the `ephemeral-read-only` tool execution lifetime. Token usage and cost from side requests are still counted by the `usage` plugin.

## Related

- [Permissions and sandbox](permissions.md) for how child approvals and sandbox inheritance work
- [RPC peer sockets](../integrate/rpc.md#peer-sockets) for peer sockets and `mare peer send`
- [Options](../configure/options.md) for `agents` configuration limits
