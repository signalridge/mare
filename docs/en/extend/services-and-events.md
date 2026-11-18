# Services and events

How plugins talk to each other: providing and replacing services, the event dispatch styles, policy and rewrite events, built-in services and main events.

## Services

### Use a service

Name the services you need in `inject`. They are then available as `ctx.<name>`, or through `ctx:inject(name)`. Call methods with a colon.

```lua
return {
  name = "show-model",
  inject = { "llm", "commands" },
  apply = function(ctx)
    ctx.commands:register("which-model", {
      description = "Show the current model",
      run = function()
        local m = ctx.llm:current()
        ui.notify(m and m.ref or "no model")
      end,
    })
  end,
}
```

A service reference is not tied to one implementation. It resolves the current provider on every call, so a reload or a replacement provider takes effect without restarting you. Use `optional` instead of `inject` when the plugin can run without the service, and check for `nil`. `ctx:with_service(name, fn)` runs `fn(svc, scope)` now if the service exists and again whenever a new provider appears; what `fn` registers is withdrawn with that provider.

### Provide a service

Declare the name in `provide`, declare which methods it must have in `contracts`, and call `ctx:provide` in `apply`. Methods receive the implementation first and the calling plugin's `ctx` second.

```lua
-- ~/.config/mare/plugins/greeter.lua
return {
  name = "greeter",
  provide = { "greeter" },
  contracts = { greeter = { required = { "greet" }, optional = {} } },
  apply = function(ctx)
    ctx:provide("greeter", {
      greet = function(self, caller, who)
        return ("hello %s (asked by %s)"):format(who, caller.name)
      end,
    })
  end,
}
```

```lua
-- ~/.config/mare/plugins/greeter-user.lua
return {
  name = "greeter-user",
  inject = { "greeter" },
  apply = function(ctx)
    ctx:log("info", ctx.greeter:greet("world"))   -- hello world (asked by greeter-user)
  end,
}
```

`ctx:provide` raises an error if the name is not in `provide`, if no contract exists, or if a required method is missing or not a function. It returns a function that withdraws the service. A contract for a name the built-ins already define cannot be redeclared.

A contract can also publish methods to callers outside Lua. Give a method `doc`, `params` and `result` JSON Schemas, the positional `order`, and `expose = "both"`; the kernel derives the JSON adapter from the contract, and the method becomes the RPC method `service.method`. Another plugin calls one with `ctx:call_service(service, method, arguments)`.

### Replace a built-in service

Several providers can exist for one service. The one from the latest origin wins (project over user over package over built-in); when it is disposed, the next takes over. To replace a built-in, write a plugin that provides the same service and implements every required method of its contract.

```lua
-- ~/.config/mare/plugins/my-status.lua
return {
  name = "my-status",
  provide = { "status" },
  apply = function(ctx)
    ctx:provide("status", {
      get = function() return { state = "idle", message = "", cwd = mare.cwd, pid = mare.pid, seq = 0, session = {} } end,
    })
  end,
}
```

To stop the original from running at all, add `mare.plugin("status", { enabled = false })` (this closes the name for every source, yours included). Or give your plugin the same name as the built-in plugin and set `override = true`; it then also inherits responsibility for the services of the plugin it replaces. If a replacement of an essential service fails to start, requests are blocked rather than run without it.

To change behaviour without replacing a service, prefer an event listener, or change one piece through its own API: `ctx.tools:shadow(name, def)` re-registers a modified copy of a tool, and the UI components can be wrapped (see [Appearance](../configure/ui.md)).

### Built-in services

| Service | Provided by | What it does |
|---|---|---|
| `agent` | `agent` | Runs the agent loop: `prompt`, `steer`, `follow_up`, `abort`, `busy`, `messages`. |
| `llm` | `llm` | Provider registry, model catalog and parameters: `current`, `set_model`, `resolve`, `recent`, `cycle_param`. |
| `session` | `session` | The session tree on disk: `info`, `new`, `load`, `fork`, `list`, `entries`, `record`, `records`. |
| `context` | `context` | System prompt assembly: `section`, `remove`, `variable`, `system_prompt`, `skills`, `templates`. |
| `compact` | `compact` | Staged context compaction: `run`, `register_stage`, `measure`, `threshold`. |
| `tools` | `tools` | The tool registry and the one guarded execution path: `register`, `shadow`, `command`, `get`, `list`, `execute`, `disable`, `enable`. |
| `permissions` | `permissions` | Sandbox and approval presets: `preset`, `request`, `grants`. |
| `approvals` | `approvals` | Independent approval policy and reviewers: `policy`, `set`, `request`, `register_reviewer`. |
| `commands` | `commands` | Slash commands: `register`, `alias`, `run`, `list`, `get`. |
| `ui` | `ui` | Plugin-scoped interface pieces: `widget`, `status`, `invalidate`, `key`, `action`, `renderer`, `style`. |
| `theme` | `theme-default` | Themes: `list`, `get`, `register`, `select`, `preview`, `override`, `reset`. |
| `jobs` | `jobs` | Background processes: `start`, `track`, `get`, `list`, `background`, `kill`, `read`. |
| `usage` | `usage` | Token and cost totals: `totals`, `context_tokens`, `cost_text`, `rate_limits`. |
| `status` | `status` | The unified agent state: `get`. |
| `mcp` | `mcp` | MCP servers: `status`. |
| `changes` | `changes` | Per-turn file changes and rewind: `turns`, `diffs`, `rewind`. |
| `review` | `review` | Code review: `run`, `viewer`. |
| `images`, `copy`, `pkg`, `update-check`, `output` | the plugin of the same name | Image display, clipboard copy, package news, update check, result storage. |

The Lua type files in the runtime directory (`mare runtime`) give the full signatures; the [Lua API](lua-api.md) page is generated from them.

## Events

### Listening

`ctx:on(event, fn, opts)` subscribes. `opts` has `priority` (higher runs first, default 0, ties in registration order), `timeout_ms`, `slot` and `once`. It returns a function that unsubscribes. `ctx:once` is `ctx:on` with `once = true`. In `init.lua` use `mare.on(event, fn)`: a native listener, so a waterfall handler takes the `fn(value, ..., next)` form; to vote on a decision point such as `tool/before`, use `mare.policy.voter(point, fn, opts)`.

```lua
ctx:on("model/changed", function(ev)
  ctx:log("info", "model is now " .. ev.ref)
end)
```

### How an event is dispatched

The producer chooses the dispatch style. It decides what your return value means.

| Style | Producer calls | Listeners | Your return value |
|---|---|---|---|
| Notify | `ctx:emit` | All, in order. | Ignored. An error is reported and the rest still run. |
| Checked notify | `ctx:emit_checked` | All, in order. | An error stops the dispatch and reaches the producer. |
| Bail | `ctx:bail` | In order, until one returns non-`nil`. | The first non-`nil` value is the result. |
| Waterfall | `ctx:waterfall` | In order, each gets the current value. | A replacement value, or `nil` to keep it. |
| Policy | `ctx:policy`, `ctx:policy_with` | In order. | A vote. See below. `ctx:policy_with(event, opts, ...)` takes producer options: with `require_explicit_approval`, no listeners or only `nil` votes give an `unavailable` deny. |
| Rewrite | `ctx:rewrite` | In order. | `nil` to keep the arguments, or a new arguments table. |

Plugins emit their own events with the same calls. Use `name/verb` names and keep them unique to your plugin. By default only the events on the public list (mare-protocol headless) reach the RPC and JSON event streams. A plugin's or `init.lua`'s `public_events` (exact names or `prefix*`) widens that list, and the primary RPC connection can select other events with `include`, so leaving a name off the list is not a confidentiality boundary. An event that must never leave the process belongs on the process-only list (`is_process_only`: the former local events and every name under `pipeline/`): no setting or subscription lets those out. There is no separate local channel.

### Policy events

A policy event asks plugins to allow or refuse something. It fails closed.

- A listener returns `nil` (no objection), `"allow"`, `"deny"`, `"ask"`, or a table `{ decision = "deny", reason = "..." }`. Unknown fields or decisions make the vote invalid, and an invalid vote is a deny.
- The first `deny` ends the dispatch and is final. Otherwise `ask` beats `allow`.
- A listener that raises an error, or does not answer within its timeout, counts as a `deny`. The default timeout is 30 seconds. Set `timeout_ms` on the listener to change it; `0` or `false` removes the limit, which a listener that waits for a person needs.
- `slot = "name"` gives a stateful check one decision slot. Only the first registered listener of that slot runs.
- Votes never rewrite anything. Arguments are frozen before voting.

```lua
ctx:get("policy"):voter("tool/before", function(call, info)
  local command = call.name == "bash" and call.arguments.command or ""
  if command:find("rm%s+%-rf%s+/%s*$") then
    return { decision = "deny", reason = "refusing rm -rf /" }
  end
end)
```

A native plugin (`cordis = true`) votes with the policy service's `voter`, as above; a listener of a decision point (`ctx:on`) is not a voter. Only legacy plugins still vote by listening, until the legacy layer goes. In `init.lua` the same is `mare.policy.voter(point, fn, opts)`.

Rewriting happens earlier, in the `tool/rewrite` chain. Each listener gets a copy of the call with the arguments so far and returns `nil` or a new arguments table. An error, a timeout or a non-table result fails the rewrite, and the call is refused.

```lua
ctx:on("tool/rewrite", function(call)
  if call.name == "bash" then
    local args = {}
    for k, v in pairs(call.arguments) do args[k] = v end
    args.command = (args.command or ""):gsub("^%s+", "")
    return args
  end
end)
```

The policy events are `tool/before`, `tool/approval`, `net/approval`, `request/ready` and `permission/verdict`, plus `fs/edit-intent` and `fs/write-intent` before edit tools write.

### Main events

Payloads are Lua tables. This is not the full list; the comments in the runtime directory's `types/mare/events.lua` document the rest.

| Event | Style | Payload and meaning |
|---|---|---|
| `app/ready` | notify | The UI is ready. |
| `app/shutdown` | notify | Clean exit; listeners are awaited. |
| `session/start` | notify | `{ id, path, resumed }` |
| `session/changed` | notify | `{ id, path, reason }`, reason is `resume`, `new` or `fork`. |
| `agent/start` | notify | A turn begins: `{ text, continue?, turn_id }`. |
| `agent/turn-start` | notify | `{ turn, step_id, turn_id }`, before context and request assembly. |
| `agent/step-ready` | policy | `{ id, step, cancel, turn_id }` before each model request; a deny stops the run. |
| `agent/step-committed` | notify | `{ id, step, turn_id }` after a step's participant state was committed. |
| `agent/stream` | notify | Streamed model output. |
| `agent/message` | notify | `{ message }` was added. |
| `agent/tool-start` | notify | `{ call = { id, name, arguments } }` |
| `agent/tool-end` | notify | `{ call, result }` |
| `agent/turn-end` | notify | `{ message, results, usage }` |
| `agent/end` | notify | `{ messages, error }` |
| `agent/settled` | notify | `{ turn_id, busy }`, after every `agent/end` listener of that run returned; `busy` is true while another run or an outer `agent/end` dispatch is still in progress. |
| `agent/error` | notify | `{ error }` |
| `agent/turn-stopping` | bail | Return a message to keep the loop going. |
| `request/prepare` | checked notify | `{ model, cancel }`, before the first request of a prompt. An error stops the request. |
| `request/ready` | policy | A deny stops the request: shown as `not sent: <reason>`. |
| `input/submit` | notify | The user submitted input. |
| `input/transform` | waterfall | Change the input before it is sent. |
| `context/transform` | waterfall | Change the messages before the request. |
| `request/build` | waterfall | Change the request. |
| `context/system` | waterfall | Change the system prompt. |
| `tool/rewrite` | rewrite | Change a call's arguments before voting. |
| `tool/before` | policy | `(call, { side_effect, idempotent, unconfined })` |
| `tool/approval` | policy | Answers an `ask` with `{ decision = "allow" }`, `{ decision = "allow", grant = "allow_session" }` (or `"allow_amend"` with `amendment`), `{ decision = "deny" }` or `{ decision = "deny", abort = true }`. |
| `tool/result` | waterfall | Change a result before default truncation. |
| `tool/after` | waterfall | Change a result after the tool ran. `result.sandbox_denials` lists refusals. |
| `provider/request` | waterfall | `{ provider, url, headers, body, model }` before it is sent. |
| `model/changed` | notify | `{ ref, provider, id }` |
| `usage/changed` | notify | Token or cost totals changed (`input`, `output`, `cache_read`, `cache_write`, `cache_write_1h?` subset of `cache_write`, `cost`, `cost_unknown?`, …). |
| `llm/usage` | notify | Usage after every provider request (`usage.cache_write_1h?` subset of `cache_write`, `usage.cost?`). |
| `compact/before` | bail | `false` cancels a compaction. |
| `compact/end` | notify | `{ summary, tokens_before, tokens_after, error, ... }` |
| `option/changed` | notify | `{ name, value }` after `mare.o.<name> = value` or a reload. |
| `option/apply` | checked | `{ name = "plugins.<p>.<path>", value }` for a runtime plugin option write, before it is announced: the owner applies it, and an error fails the write and puts everything back. |
| `theme/changed` | notify | A theme snapshot. |
| `theme/palette` | waterfall | Adjust a flavor's palette before styles are built. |
| `ui/caps` | waterfall | Add or override terminal capabilities. |
| `ui/commit:before` | waterfall | `{ lines }` about to enter the scrollback. |
| `jobs/changed` | notify | `{ job }` started, finished or changed. |
| `status/changed` | notify | The unified state (`idle`, `working`, `blocked`). |
| `pkg/done` | notify | `{ action, ok }` after a package operation. |
| `reload/done` | notify | `{ added, removed, replaced, reloaded, notices }` after `/reload`. |
| `kernel/reloaded` | notify | Plugins were reloaded. |
| `kernel/error` | notify | `{ message, plugin, event, what, error }`: a listener, task, timer or dispose hook failed. |

External programs can subscribe to events over RPC; see [RPC](../integrate/rpc.md). The `public_events` option adds names of your own events to the public stream.
