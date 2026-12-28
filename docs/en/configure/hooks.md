# Hooks, status line, and notifications

mare has no built-in shell-command hook runner in core; instead, hooks are Lua listeners (`mare.on`, `ctx:on`, `mare.policy.voter`, `ctx.policy:rewriter`) or external programs invoked by plugins such as `statusline`, `notify`, or community hook packages.

## Lifecycle hooks in `init.lua` and plugins

Subscribe to kernel events in `~/.config/mare/init.lua` with `mare.on` or vote at decision points with `mare.policy.voter`:

```lua
-- ~/.config/mare/init.lua
mare.on("turn/started", function(ev)
  mare.log("info", "turn started: " .. tostring(ev.turn_id))
end)

mare.policy.voter("tool/before", function(call)
  if call.name == "bash" and (call.arguments.command or ""):find("rm%s+%-rf%s+/%s*$") then
    return { decision = "deny", reason = "refusing rm -rf /" }
  end
end)
```

### Scope in child agents (`subagent`)

Subagent child hosts start with `load_init = false`, so `~/.config/mare/init.lua` and `.mare/init.lua` do not run inside child agents. `mare.on` listeners and `mare.policy.voter` closures registered in `init.lua` apply **only to the parent session** and are absent from child agents' decision buses.

To enforce a policy voter across both the parent session and delegated subagents, register it in a user plugin (`~/.config/mare/plugins/<name>.lua`) or a trusted project plugin (`.mare/plugins/<name>.lua`) via `ctx.policy:voter(...)` inside `apply(ctx)` — plugin `apply` hooks run in both the parent host and each child host (`mare.mode == "child"` inside subagents):

```lua
-- ~/.config/mare/plugins/block-rm-root.lua
return {
  name = "block-rm-root",
  inject = { "policy" },
  apply = function(ctx)
    ctx.policy:voter("tool/before", function(call)
      if call.name == "bash" and (call.arguments.command or ""):find("rm%s+%-rf%s+/%s*$") then
        return { decision = "deny", reason = "refusing rm -rf /" }
      end
    end)
  end,
}
```

See [Subagent child VMs](../extend/writing-a-plugin.md#subagent-child-vms-maremode--child) and [Subagents and side threads](../use/subagents.md).

For full plugin-level control (`ctx:on`, `ctx.policy:rewriter`, `ctx.bus:waterfall`), see [Services and events](../extend/services-and-events.md).

### Key lifecycle and policy hook points

Not every hook point uses `mare.on`: **bus events** (`Notify`, `Checked`, `Waterfall`) use `mare.on` / `ctx:on`, **policy points** (`Policy`) require `mare.policy.voter` / `ctx.policy:voter`, and `tool/rewrite` (`Rewrite`) is plugin-only via `ctx.policy:rewriter` (`mare.policy.rewriter` is `nil` in `init.lua`). Calling `mare.on` on a policy or rewrite point silently succeeds without firing.

| Event / Point | Kind | Subscribe with | Common use |
|---|---|---|---|
| `app/ready`, `app/shutdown` | Notify | `mare.on` / `ctx:on` | Run setup after UI/plugins start or clean up before exit |
| `session/started`, `session/loaded`, `session/changed` | Notify | `mare.on` / `ctx:on` | React when sessions open or switch |
| `input/submit` | Notify (interactive UI only; not fired by `mare -p` / `--json`) | `mare.on` / `ctx:on` | Observe interactive TUI/UI input submissions |
| `input/transform` | Waterfall | `mare.on` / `ctx:on` | Inspect or rewrite user input before a turn starts (including headless `-p`) |
| `request/prepare`, `request/build` | Checked / Waterfall checked | `mare.on` / `ctx:on` | Refresh state or customize outbound model requests |
| `request/ready` | Policy | `mare.policy.voter` / `ctx.policy:voter` | Block outbound model requests before provider I/O |
| `context/system`, `context/transform` | Waterfall | `mare.on` / `ctx:on` | Append dynamic context or filter messages |
| `tool/rewrite` | Rewrite (plugin-only) | `ctx.policy:rewriter` | Sanitize or rewrite tool call arguments before policy/execution |
| `tool/before`, `tool/approval` | Policy | `mare.policy.voter` / `ctx.policy:voter` | Block dangerous calls or gate approvals |
| `tool/after` | Waterfall | `mare.on` / `ctx:on` | Transform tool outputs |
| `turn/started`, `turn/completed`, `agent/settled` | Notify | `mare.on` / `ctx:on` | Track turn start/finish (`turn/completed` runs first; `agent/settled` fires after all its listeners return, carrying `busy`) |
| `option/changed`, `reload/completed` | Notify | `mare.on` / `ctx:on` | React to runtime option edits and reloads |

### Error behavior

Error handling depends on the dispatch mode:

- **Ordinary notifications (`emit`)**: if a listener throws during a turn, mare logs the traceback and prints one short inline line below the turn (`plugin <name> hook <event> failed: ...`) without stopping other listeners or disabling the plugin.
- **Checked hooks (`emit_checked`, `waterfall_checked`)**: errors propagate to the caller. An error in `request/prepare` or `request/build` aborts the outbound model request before provider I/O.
- **Policy gates**: if a `request/ready` voter denies a prompt, mare does not send it and returns the text to the input box. A `tool/before` or `tool/approval` voter that errors or times out (`policy_timeout_ms`, default 30s) fails closed as `deny`.

### Shell-hook packages (`mare-plugins`)

If you want declarative JSON/shell hooks for lifecycle events (`PreToolUse`, `PostToolUse`, `UserPromptSubmit`, `SessionStart`, and similar), install a hook package from `signalridge/mare-plugins` via `/plugins` or `mare.plugins.add` rather than reimplementing process runners in `init.lua`.

## Custom status line (`statusline`)

The `statusline` plugin renders the bar below the input editor (`mode`, `model`, `effort`, `context`, `cwd`, `branch`, `pr`, `changes`, `cost`, `quota`).

### Built-in looks and toggles

Run `/statusline` inside a session to toggle individual segments (saved in `state.json`), or configure layouts in `init.lua`:

```lua
mare.plugin("statusline", {
  layout = "combined", -- "combined" | "classic" | "codex" | "kimi" | custom look table
  hidden = { "pr", "cost" },
  cwd_width = 24,
  gauge_width = 6,
  changed_files = true,
  pr = true,
  layout_opts = { sep = "space", flash = 0 },
})
```

### External status-line command

Set `command` to run your own script after startup, model changes, and each completed turn. It receives a JSON object on stdin (`session_id`, `transcript_path`, `cwd`, `width`, `model`, `context`, `cost`) and mare shows its first stdout line:

```lua
mare.plugin("statusline", {
  command = "~/bin/mare-statusline.sh",
  command_timeout_ms = 1000,
  command_replaces = false, -- set true to hide built-in segments
})
```

Plugins can also register status segments in Lua with `ctx.ui:status(id, { align = "right", order = 20, render = ... })`.

## Notifications (`notify`)

The `notify` plugin sends terminal notifications (OSC 9, OSC 777, Kitty OSC 99, tmux/screen passthrough, or bell, plus native desktop notifications on Windows outside Windows Terminal) when a turn exceeding `min_turn_ms` (default 5000 ms) finishes or when mare waits for user input.

```lua
mare.plugin("notify", {
  on_done = true,
  on_input = true,
  only_unfocused = true,
  min_turn_ms = 5000,
  protocol = "auto", -- "auto" | "bel" | "native"
  bell = false,
  dedupe_ms = 10000,
})
```

### Notifications inside `tmux`

When `TMUX` is set, mare wraps OSC notifications (`OSC 9`, `OSC 777`, Kitty `OSC 99`) in a tmux DCS passthrough (`\x1bPtmux;...\x1b\\`). Because tmux disables passthrough by default, a default tmux session shows no desktop notification. When mare does not recognize the outer terminal, it rings a bell instead; when it does (for example from an inherited `LC_TERMINAL=iTerm2` or `KITTY_WINDOW_ID`), it sends only the OSC passthrough, which tmux drops. To get a notification, configure one of the following:

- **Allow DCS passthrough in tmux** (`~/.tmux.conf`, then reload with `tmux source-file ~/.tmux.conf`):

  ```tmux
  set -g allow-passthrough on
  ```

  Set `allow-passthrough all` if you also want notifications from non-visible or background panes/windows to reach the outer terminal. If mare does not recognize the outer terminal and rings a bell, set `protocol = "osc9"` (or `"osc777"` / `"osc99"`) to send that OSC notification anyway.
- **Use the terminal bell instead**: set `bell = true` (also sends `BEL` after the OSC sequence) or `protocol = "bel"` (sends `BEL` only, without OSC passthrough) in `mare.plugin("notify", { ... })`.
- **Use an external command**: configure `notify.cmd` below to run a desktop notifier directly without relying on terminal escape passthrough.

### External notification command (`notify.cmd`)

To trigger desktop notifications, webhooks, or sounds in any mode (TUI, headless, or RPC), set `cmd`. mare passes one JSON object on stdin (`type` as `"agent-turn-complete"` or `"input-required"`, `session-id`, `turn-id`, `cwd`, and `last-assistant-message` or `message`):

```lua
mare.plugin("notify", {
  cmd = { "notify-send-mare" },
  cmd_timeout_ms = 10000,
})
```

## Related

- [Services and events](../extend/services-and-events.md) for writing Lua event and policy hooks
- [Event reference](../reference/events.md) for generated public protocol event schemas
- [Appearance](ui.md) for themes, borders, and UI component overrides
