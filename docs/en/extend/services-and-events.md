# Services and events

How plugins talk to each other: providing and replacing services, the event dispatch styles, policy and rewrite events, built-in services and main events.

## Services

### Use a service

Name the services you need in `inject`. They are then available as `ctx.<name>`, or through `ctx:get(name)`. Call methods with a colon.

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

`ctx.llm` reaches the current provider on every read. When that provider is reloaded or replaced, the plugins that inject it restart with it.

A service the plugin can run without stays out of `inject`. `ctx:get(name)` returns it, or `nil` while nobody provides it. To register something into it, use `ctx:inject({ name }, fn)`: `fn(ctx)` runs while the service is provided, what it registers through that `ctx` is withdrawn when the service goes away, and `fn` runs again for the next provider. The built-in `profile` plugin adds `/profile` this way.

```lua
return {
  name = "show-model",
  inject = { "llm" },
  apply = function(ctx)
    -- /which-model exists while the commands service does
    ctx:inject({ "commands" }, function(sub)
      sub.commands:register("which-model", {
        description = "Show the current model",
        run = function()
          local m = ctx.llm:current()
          ui.notify(m and m.ref or "no model")
        end,
      })
    end)
  end,
}
```

### Provide a service

Declare the name in `provide` and its methods in `contracts`, then provide it in `apply` with a `mare.Service` class: the constructor names the service, each method of the contract is a method of the class, and `ctx:plugin(Class)` provides it. Inside a method, `self.ctx` is the calling plugin's `ctx`, so what a method registers as an effect of `self.ctx` belongs to the caller and is withdrawn when the caller goes away. The built-in `commands` service registers commands this way.

```lua
-- ~/.config/mare/plugins/greeter.lua
return {
  name = "greeter",
  provide = { "greeter" },
  contracts = { greeter = { required = { "greet", "remember" } } },
  apply = function(ctx)
    local known = {}
    local Greeter = require("cordis").class("Greeter", mare.Service)
    function Greeter:constructor(c)
      Greeter.super.constructor(self, c, "greeter")
    end
    function Greeter:greet(who)
      return known[who] and ("hello again, " .. who) or ("hello " .. who)
    end
    -- remembered until the calling plugin goes away
    function Greeter:remember(who)
      return self.ctx:effect(function()
        known[who] = true
        return function() known[who] = nil end
      end)
    end
    ctx:plugin(Greeter)
  end,
}
```

```lua
-- ~/.config/mare/plugins/greeter-user.lua
return {
  name = "greeter-user",
  inject = { "greeter" },
  apply = function(ctx)
    ctx.greeter:remember("world")
    ui.notify(ctx.greeter:greet("world"))   -- hello again, world
  end,
}
```

A service is checked against its contract before it is published. With no contract, or a required method missing, it is refused: the service is not provided, and the reason is recorded as the plugin's problem. A contract for a name the built-ins already define cannot be redeclared.

A contract can also describe each method, which publishes it to callers outside Lua. Instead of the `required` list, give `methods`: per method a `doc`, `params` and `result` JSON Schemas, the positional `order`, and `expose = "both"`. The kernel checks arguments and results against the schemas and derives the JSON adapter from the contract, and the method becomes the RPC method `service.method`.

### Replace a built-in service

A service has one provider. A second plugin that declares the same name in `provide` is refused before it runs, the error names both files, and the first keeps the service. Nothing falls back: when the provider goes away, the service is gone until a plugin provides it again.

To replace a built-in service, turn its plugin off with `mare.plugin("status", { enabled = false })` in `init.lua` (this closes the name for every source, yours included), and provide the service from your own plugin, implementing every required method of its contract.

```lua
-- ~/.config/mare/plugins/my-status.lua
return {
  name = "my-status",
  provide = { "status" },
  apply = function(ctx)
    local Status = require("cordis").class("Status", mare.Service)
    function Status:constructor(c)
      Status.super.constructor(self, c, "status")
    end
    function Status:get()
      return { state = "idle", message = "", cwd = mare.cwd, pid = mare.pid, seq = 0, session = {} }
    end
    ctx:plugin(Status)
  end,
}
```

Or give your plugin the same name as the built-in plugin and set `override = true`; it then also inherits responsibility for the services of the plugin it replaces. If a replacement of an essential service fails to start, requests are blocked rather than run without it.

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

`ctx:on(event, fn, opts)` subscribes for the plugin's lifetime. Listeners run in registration order; `opts.prepend = true` puts one first. It returns a function that unsubscribes. `ctx:once(event, fn)` is removed after its first call. In `init.lua` use `mare.on(event, fn)`, the same kind of listener; to vote on a decision point such as `tool/before`, use `mare.policy.voter(point, fn, opts)`.

```lua
ctx:on("model/changed", function(ev)
  ui.notify("model is now " .. ev.ref)
end)
```

A listener of a waterfall gets the current value and the event's other arguments, and `next` last. `next(...)` with arguments replaces the entire argument list for later listeners; `next()` keeps the current arguments. It returns their result, and what the listener returns is the result. A listener that does not call `next` ends the chain there.

```lua
ctx:on("context/system", function(text, model, next)
  return next(text .. "\nAnswer in English.", model)
end)
```

### How an event is dispatched

The producer chooses the dispatch style. It decides what your return value means.

| Style | Producer calls | Listeners | Your return value |
|---|---|---|---|
| Notify | `ctx.bus:emit` | All, in order. | Ignored. An error is reported and the rest still run. |
| Checked notify | `ctx.bus:emit_checked` | All, in order. | An error stops the dispatch and reaches the producer. |
| Bail | `ctx.bus:bail` | In order, until one returns non-`nil`. | The first non-`nil` value is the result. |
| Waterfall | `ctx.bus:waterfall`, `ctx.bus:waterfall_checked` | The first registered is outermost; each calls `next` for the rest. | The value passed to `next` goes on; the outermost listener's return value is the result. `waterfall_checked` gives the producer the error of a listener that raised. |
| Policy | `ctx.policy:decide(point, args, opts)` | Voters, in order. | A vote. See below. With `opts.require_explicit_approval`, no voters or only `nil` votes give an `unavailable` deny. |
| Rewrite | `ctx.policy:rewrite(point, call)` | Rewriters, in order. | `nil` to keep the arguments, or a new arguments table. |

Plugins emit their own events with the same calls (`inject = { "bus" }`). Use `name/verb` names and keep them unique to your plugin. By default only the events on the public list (mare-protocol headless) reach the RPC and JSON event streams. A plugin's or `init.lua`'s `public_events` (exact names or `prefix*`) widens that list, and the primary RPC connection can select other events with `include`, so leaving a name off the list is not a confidentiality boundary. An event that must never leave the process belongs on the process-only list (`is_process_only`: the former local events and every name under `pipeline/`): no setting or subscription lets those out. There is no separate local channel.

### Policy events

A decision point asks plugins to allow or refuse something. It fails closed.

- A voter returns `nil` (no objection), `"allow"`, `"deny"`, `"ask"`, or a table `{ decision = "deny", reason = "..." }`. Unknown fields or decisions make the vote invalid, and an invalid vote is a deny.
- The first `deny` ends the dispatch and is final. Otherwise `ask` beats `allow`.
- A voter that raises an error, or does not answer within its timeout, counts as a `deny`. The default timeout is 30 seconds. Set `timeout_ms` in the voter's options to change it; `0` removes the limit, which a voter that waits for a person needs.
- `slot = "name"` gives a stateful check one decision slot. Only the first registered voter of that slot runs.
- Votes never rewrite anything. Arguments are frozen before voting.

```lua
ctx.policy:voter("tool/before", function(call, info)
  local command = call.name == "bash" and call.arguments.command or ""
  if command:find("rm%s+%-rf%s+/%s*$") then
    return { decision = "deny", reason = "refusing rm -rf /" }
  end
end)
```

A plugin votes with the policy service's `voter`, as above (`inject = { "policy" }`); a listener of a decision point (`ctx:on`) is not a voter. In `init.lua` the same is `mare.policy.voter(point, fn, opts)`.

Rewriting happens earlier, in the `tool/rewrite` chain. Each rewriter gets a copy of the call with the arguments so far and returns `nil` or a new arguments table. An error, a timeout or a non-table result fails the rewrite, and the call is refused.

```lua
ctx.policy:rewriter("tool/rewrite", function(call)
  if call.name == "bash" then
    local args = {}
    for k, v in pairs(call.arguments) do args[k] = v end
    args.command = (args.command or ""):gsub("^%s+", "")
    return args
  end
end)
```

The decision points are `tool/before`, `tool/approval`, `net/approval`, `request/ready` and `permission/verdict`, plus `fs/edit-intent` and `fs/write-intent` before edit tools write.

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
| `usage/changed` | notify | Token, cost totals, or rate limits changed (`input`, `output`, `cache_read`, `cache_write`, `cache_write_1h?` subset of `cache_write`, `cost`, `cost_unknown?`, `rate_limits?`, …). |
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
