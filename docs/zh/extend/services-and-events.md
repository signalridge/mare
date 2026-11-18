# 服务与事件

插件之间如何通信：提供和替换服务、事件分发风格、策略事件和重写事件、内置服务以及主要事件。

## 服务

### 使用服务

在 `inject` 中列出你需要的服务。之后可以通过 `ctx.<name>` 或 `ctx:inject(name)` 使用。调用方法时用冒号。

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

服务引用并不绑定到某一个实现。它在每次调用时解析当前的提供者，因此重新加载或更换提供者无需重启你的插件即可生效。当插件在没有该服务时也能运行，请用 `optional` 代替 `inject`，并检查 `nil`。`ctx:with_service(name, fn)` 会在服务存在时立即运行 `fn(svc, scope)`，并在每次出现新的提供者时再次运行；`fn` 注册的内容会随该提供者一起撤回。

### 提供服务

在 `provide` 中声明名称，在 `contracts` 中声明它必须具备哪些方法，并在 `apply` 中调用 `ctx:provide`。方法的第一个参数是实现本身，第二个参数是调用方插件的 `ctx`。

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

如果名称不在 `provide` 中、不存在契约，或缺少必需的方法或它不是函数，`ctx:provide` 会抛出错误。它返回一个撤回该服务的函数。内置插件已经定义过的名称，其契约不能被重新声明。

契约也可以把方法发布给 Lua 之外的调用方。给方法写上 `doc`、`params` 与 `result` 的 JSON Schema、位置参数顺序 `order` 和 `expose = "both"`；内核按契约派生 JSON 适配，该方法即成为 RPC 方法 `service.method`。其他插件用 `ctx:call_service(service, method, arguments)` 调用。

### 替换内置服务

同一个服务可以有多个提供者。来自最新来源的那个生效（项目优先于用户，用户优先于包，包优先于内置）；它被销毁时，下一个接替。要替换内置服务，写一个提供同一服务的插件，并实现其契约中所有必需的方法。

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

要让原来的插件根本不运行，添加 `mare.plugin("status", { enabled = false })`（这会关掉这个名字下的所有来源，包括你自己的）。或者给你的插件取与内置插件相同的名称并设置 `override = true`；这样它也会继承被替换插件所负责的服务。如果关键服务的替代者启动失败，请求会被阻止，而不是在缺少它的情况下运行。

要改变行为而不替换服务，优先使用事件监听器，或通过各自的 API 修改某一部分：`ctx.tools:shadow(name, def)` 重新注册某个工具修改后的副本，UI 组件也可以被包装（见[外观](../configure/ui.md)）。

### 内置服务

| 服务 | 提供者 | 作用 |
|---|---|---|
| `agent` | `agent` | 运行智能体循环：`prompt`、`steer`、`follow_up`、`abort`、`busy`、`messages`。 |
| `llm` | `llm` | provider 注册表、模型目录和参数：`current`、`set_model`、`resolve`、`recent`、`cycle_param`。 |
| `session` | `session` | 磁盘上的会话树：`info`、`new`、`load`、`fork`、`list`、`entries`、`record`、`records`。 |
| `context` | `context` | 系统提示词组装：`section`、`remove`、`variable`、`system_prompt`、`skills`、`templates`。 |
| `compact` | `compact` | 分阶段的上下文压缩：`run`、`register_stage`、`measure`、`threshold`。 |
| `tools` | `tools` | 工具注册表和唯一受保护的执行路径：`register`、`shadow`、`command`、`get`、`list`、`execute`、`disable`、`enable`。 |
| `permissions` | `permissions` | 沙箱和审批预设：`preset`、`request`、`grants`。 |
| `approvals` | `approvals` | 独立的审批策略和审阅者：`policy`、`set`、`request`、`register_reviewer`。 |
| `commands` | `commands` | 斜杠命令：`register`、`alias`、`run`、`list`、`get`。 |
| `ui` | `ui` | 限定于插件的界面部件：`widget`、`status`、`invalidate`、`key`、`action`、`renderer`、`style`。 |
| `theme` | `theme-default` | 主题：`list`、`get`、`register`、`select`、`preview`、`override`、`reset`。 |
| `jobs` | `jobs` | 后台进程：`start`、`track`、`get`、`list`、`background`、`kill`、`read`。 |
| `usage` | `usage` | token 和费用总计：`totals`、`context_tokens`、`cost_text`、`rate_limits`。 |
| `status` | `status` | 统一的智能体状态：`get`。 |
| `mcp` | `mcp` | MCP 服务器：`status`。 |
| `changes` | `changes` | 每轮的文件更改和回退：`turns`、`diffs`、`rewind`。 |
| `review` | `review` | 代码审阅：`run`、`viewer`。 |
| `images`、`copy`、`pkg`、`update-check`、`output` | 同名插件 | 图片显示、剪贴板复制、包动态、更新检查、结果存储。 |

运行时目录（`mare runtime`）中的 Lua 类型文件给出完整的签名；[Lua API](lua-api.md) 页面由它们生成。

## 事件

### 监听

`ctx:on(event, fn, opts)` 订阅事件。`opts` 有 `priority`（越高越先运行，默认 0，相同时按注册顺序）、`timeout_ms`、`slot` 和 `once`。它返回一个取消订阅的函数。`ctx:once` 就是 `once = true` 的 `ctx:on`。在 `init.lua` 中使用 `mare.on(event, fn)`：它是原生监听者，所以 waterfall 处理函数采用 `fn(value, ..., next)` 的形式；要对 `tool/before` 这类决定点投票，使用 `mare.policy.voter(point, fn, opts)`。

```lua
ctx:on("model/changed", function(ev)
  ctx:log("info", "model is now " .. ev.ref)
end)
```

### 事件如何分发

分发风格由事件的生产者选择。它决定了你的返回值意味着什么。

| 风格 | 生产者调用 | 监听器 | 你的返回值 |
|---|---|---|---|
| 通知 | `ctx:emit` | 全部，按顺序。 | 被忽略。错误会被报告，其余监听器仍会运行。 |
| 受检通知 | `ctx:emit_checked` | 全部，按顺序。 | 错误会停止分发并传回生产者。 |
| bail | `ctx:bail` | 按顺序，直到某个返回非 `nil`。 | 第一个非 `nil` 的值就是结果。 |
| waterfall | `ctx:waterfall` | 按顺序，每个收到当前值。 | 替换值，或 `nil` 表示保持原值。 |
| 策略 | `ctx:policy`、`ctx:policy_with` | 按顺序。 | 一票。见下文。`ctx:policy_with(event, opts, ...)` 接受生产者选项：设了 `require_explicit_approval` 时，没有监听者或全部投 `nil`，结果是 `unavailable` 的拒绝。 |
| 重写 | `ctx:rewrite` | 按顺序。 | `nil` 表示保持参数，或新的参数表。 |

插件用同样的调用发出自己的事件。使用 `name/verb` 形式的名称，并保证它们在你的插件内唯一。默认只有公开事件列表（mare-protocol headless）上的事件会进入 RPC 和 JSON 事件流。插件或 `init.lua` 的 `public_events`（精确名称或 `prefix*`）可以扩大这个列表，主 RPC 连接还能用 `include` 选择其它事件，所以不列入列表并不构成保密边界。绝不能离开进程的事件属于仅限进程内的列表（`is_process_only`：原本地事件以及 `pipeline/` 下的所有名称），任何设置或订阅都不会让它们出去。没有单独的本地通道。

### 策略事件

策略事件请插件允许或拒绝某件事。它采用失败即关闭的方式。

- 监听器返回 `nil`（无异议）、`"allow"`、`"deny"`、`"ask"`，或表 `{ decision = "deny", reason = "..." }`。未知的字段或决定会使投票无效，而无效的投票视为拒绝。
- 第一个 `deny` 结束分发且为最终结果。否则 `ask` 胜过 `allow`。
- 抛出错误，或在超时内没有回答的监听器，计为 `deny`。默认超时是 30 秒。在监听器上设置 `timeout_ms` 可以更改；`0` 或 `false` 取消限制，需要等待人的监听器就需要这样。
- `slot = "name"` 给有状态的检查一个决定槽位。该槽位只有第一个注册的监听器会运行。
- 投票从不重写任何内容。参数在投票前已被冻结。

```lua
ctx:get("policy"):voter("tool/before", function(call, info)
  local command = call.name == "bash" and call.arguments.command or ""
  if command:find("rm%s+%-rf%s+/%s*$") then
    return { decision = "deny", reason = "refusing rm -rf /" }
  end
end)
```

原生插件（`cordis = true`）像上面这样用 policy 服务的 `voter` 投票；决定点上的监听者（`ctx:on`）不是投票者。只有 legacy 插件在 legacy 层删除之前还靠监听投票。在 `init.lua` 中对应的是 `mare.policy.voter(point, fn, opts)`。

重写发生得更早，在 `tool/rewrite` 链中。每个监听器收到带有当前参数的调用副本，并返回 `nil` 或新的参数表。错误、超时或非表的结果会使重写失败，调用被拒绝。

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

策略事件有 `tool/before`、`tool/approval`、`net/approval`、`request/ready` 和 `permission/verdict`，另外还有编辑工具写入之前的 `fs/edit-intent` 和 `fs/write-intent`。

### 主要事件

载荷是 Lua 表。这不是完整的列表；运行时目录的 `types/mare/events.lua` 中的注释记录了其余部分。

| 事件 | 风格 | 载荷与含义 |
|---|---|---|
| `app/ready` | 通知 | UI 已就绪。 |
| `app/shutdown` | 通知 | 正常退出；会等待监听器。 |
| `session/start` | 通知 | `{ id, path, resumed }` |
| `session/changed` | 通知 | `{ id, path, reason }`，reason 为 `resume`、`new` 或 `fork`。 |
| `agent/start` | 通知 | 一轮开始：`{ text, continue?, turn_id }`。 |
| `agent/turn-start` | 通知 | `{ turn, step_id, turn_id }`，在上下文和请求组装之前。 |
| `agent/step-ready` | 策略 | `{ id, step, cancel, turn_id }`，每次模型请求之前；deny 会停止本次运行。 |
| `agent/step-committed` | 通知 | `{ id, step, turn_id }`，某一步的参与者状态提交之后。 |
| `agent/stream` | 通知 | 流式的模型输出。 |
| `agent/message` | 通知 | 已添加 `{ message }`。 |
| `agent/tool-start` | 通知 | `{ call = { id, name, arguments } }` |
| `agent/tool-end` | 通知 | `{ call, result }` |
| `agent/turn-end` | 通知 | `{ message, results, usage }` |
| `agent/end` | 通知 | `{ messages, error }` |
| `agent/settled` | 通知 | `{ turn_id, busy }`，在该次运行的 `agent/end` 监听器全部返回之后发出；另一次运行或外层 `agent/end` 派发仍在进行时 `busy` 为 true。 |
| `agent/error` | 通知 | `{ error }` |
| `agent/turn-stopping` | bail | 返回一条消息可使循环继续。 |
| `request/prepare` | 受检通知 | `{ model, cancel }`，在一个提示词的第一个请求之前。错误会停止请求。 |
| `request/ready` | 策略 | 拒绝会停止请求：显示为 `not sent: <reason>`。 |
| `input/submit` | 通知 | 用户提交了输入。 |
| `input/transform` | waterfall | 在发送之前修改输入。 |
| `context/transform` | waterfall | 在请求之前修改消息。 |
| `request/build` | waterfall | 修改请求。 |
| `context/system` | waterfall | 修改系统提示词。 |
| `tool/rewrite` | 重写 | 在投票之前修改调用的参数。 |
| `tool/before` | 策略 | `(call, { side_effect, idempotent, unconfined })` |
| `tool/approval` | 策略 | 用 `{ decision = "allow" }`、`{ decision = "allow", grant = "allow_session" }`（或带 `amendment` 的 `"allow_amend"`）、`{ decision = "deny" }` 或 `{ decision = "deny", abort = true }` 回答一次 `ask`。 |
| `tool/result` | waterfall | 在默认截断之前修改结果。 |
| `tool/after` | waterfall | 在工具运行之后修改结果。`result.sandbox_denials` 列出被拒绝的操作。 |
| `provider/request` | waterfall | 发送之前的 `{ provider, url, headers, body, model }`。 |
| `model/changed` | 通知 | `{ ref, provider, id }` |
| `usage/changed` | 通知 | token 或费用总计发生变化（`input`、`output`、`cache_read`、`cache_write`、作为 `cache_write` 子集的 `cache_write_1h?`、`cost`、`cost_unknown?` 等）。 |
| `llm/usage` | 通知 | 每次 provider 请求之后的用量（`usage.cache_write_1h?` 为 `cache_write` 子集、`usage.cost?`）。 |
| `compact/before` | bail | `false` 取消一次压缩。 |
| `compact/end` | 通知 | `{ summary, tokens_before, tokens_after, error, ... }` |
| `option/changed` | 通知 | 在 `mare.o.<name> = value` 或重新加载之后的 `{ name, value }`。 |
| `option/apply` | checked | 运行时写入插件选项时、宣布之前的 `{ name = "plugins.<p>.<path>", value }`：所属插件在此应用，出错则写入失败并全部恢复。 |
| `theme/changed` | 通知 | 主题快照。 |
| `theme/palette` | waterfall | 在构建样式之前调整某个风格的调色板。 |
| `ui/caps` | waterfall | 添加或覆盖终端能力。 |
| `ui/commit:before` | waterfall | 即将进入回滚缓冲区的 `{ lines }`。 |
| `jobs/changed` | 通知 | 任务已启动、已结束或已变化的 `{ job }`。 |
| `status/changed` | 通知 | 统一状态（`idle`、`working`、`blocked`）。 |
| `pkg/done` | 通知 | 包操作之后的 `{ action, ok }`。 |
| `reload/done` | 通知 | `/reload` 之后的 `{ added, removed, replaced, reloaded, notices }`。 |
| `kernel/reloaded` | 通知 | 插件已重新加载。 |
| `kernel/error` | 通知 | `{ message, plugin, event, what, error }`：监听器、任务、定时器或销毁钩子失败。 |

外部程序可以通过 RPC 订阅事件；见 [RPC](../integrate/rpc.md)。`public_events` 选项可以把你自己事件的名称加入公开流。
