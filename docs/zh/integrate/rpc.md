# RPC

`mare --rpc` 在标准输入和标准输出上把 mare 作为 JSON-RPC 2.0 服务器运行，这样任何能启动进程并读取行的程序都可以驱动会话、注册工具和钩子，并回答审批。本页涵盖传输、握手、方法分组、mare 回调的内容以及对等套接字。

## 启动服务器

```sh
mare --rpc --no-session
```

`--mode rpc` 是同一件事。每条消息是一行上的一个 JSON 对象。标准输出只承载协议消息；日志写入日志文件（见[文件](../reference/files.md)）。该进程通过标准输入和标准输出服务一个宿主：没有端口，也没有认证，因为只有父进程持有管道。

关闭标准输入（或读取错误）会结束会话、取消活动的一轮，并以退出码 0 退出。一次性的提示词请改用无界面模式（见[无界面模式](../use/headless.md)）。

用下面的命令打印协议的 JSON Schema：

```sh
mare rpc schema > mare-rpc.schema.json
```

输出是一个目录，而不是一整条消息的 schema。它的顶层键是 `envelope`、`methods`、`callbacks`、`notifications`、`errors` 和 `headless`，另外还有 `protocolVersion`。条目之间用 `$ref` 相互指向，所以请针对完整目录来解析。RPC 参数和结果中的字段名使用 camelCase。

## 最小客户端

这个 Python 客户端启动 mare，执行握手，发送一个提示词并等待回答。它只使用标准库。

```python
import json
import subprocess

proc = subprocess.Popen(
    ["mare", "--rpc", "--no-session"],
    stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, bufsize=1,
)
next_id = 0


def send(msg):
    msg["jsonrpc"] = "2.0"
    proc.stdin.write(json.dumps(msg) + "\n")
    proc.stdin.flush()


def handle(msg):
    """Notifications and callbacks that arrive while we wait for a response."""
    method = msg["method"]
    if method == "event":
        print("event", msg["params"]["type"])
    elif method == "approval.request":
        send({"id": msg["id"], "result": {"decision": "deny"}})
    elif "id" in msg:  # a callback we did not declare support for
        send({"id": msg["id"], "error": {"code": -32601, "message": "not supported"}})


def call(method, params=None):
    global next_id
    next_id += 1
    rid = next_id
    send({"id": rid, "method": method, "params": params or {}})
    for line in proc.stdout:
        msg = json.loads(line)
        if "method" in msg:
            handle(msg)
        elif msg.get("id") == rid:
            if "error" in msg:
                raise RuntimeError(msg["error"])
            return msg["result"]
    raise RuntimeError("mare closed stdout")


call("initialize", {
    "protocolVersion": "3.0",
    "client": {"name": "demo", "version": "0.1"},
    "capabilities": {"approvals": True},
})
result = call("prompt", {"text": "Summarize this repository", "wait": True})
print(result["result"]["text"])
call("shutdown")
proc.wait()
```

来自 mare 的请求（回调）带有 `id` 和 `method`；你的客户端必须回答每一个。通知有 `method` 而没有 `id`。上面的循环在等待自己的响应时同时处理这两种消息。

## 握手

`initialize` 必须是第一个请求。在连接上 `initialize` 成功之前，除 `shutdown` 之外的任何其他请求都会以 `-32600` 失败。

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{
  "protocolVersion":"3.0",
  "client":{"name":"my-host","version":"1.0"},
  "capabilities":{"tools":true,"hooks":true,"ui":true,"approvals":true,"services":false},
  "callbackTimeoutMs":30000,
  "approvalTimeoutMs":120000}}
```

| 参数 | 含义 |
|---|---|
| `protocolVersion` | `major.minor`。格式错误的值或不同的主版本会以 `unsupported_version` 失败。省略则选用服务器当前的版本（见 [RPC 参考](../reference/rpc.md)）。 |
| `client` | `{name, version?}`，仅供参考。 |
| `capabilities` | 你会回答的回调：`tools`、`hooks`、`ui`、`approvals`、`services`。默认全部为 `false`。mare 绝不会发送你没有声明的回调。 |
| `callbackTimeoutMs` | 普通回调的期限（毫秒）。默认 30000，钳制到 `1..=3600000`。 |
| `approvalTimeoutMs` | 人工审批的期限。没有它时，审批会无期限地等待。 |

结果包含版本、`server`（`{name, version}`）和 `capabilities`：

| 字段 | 含义 |
|---|---|
| `methods` | 此连接可以调用的宿主到 mare 的方法。 |
| `callbacks` | 你声明的能力中处于活动状态的子集。在对等连接上，`ui` 和 `approvals` 为 `false`。 |

次版本会添加可选的字段、方法和事件。删除或重命名内容会提升主版本。

## 宿主到 mare 的方法

| 分组 | 方法 |
|---|---|
| 会话 | `session.new`、`session.resume` `{session}`、`session.fork` `{beforeEntry?}`、`session.list` `{all?}`、`session.messages`、`session.entries` |
| 提示 | `prompt`、`steer` `{text}`、`follow_up` `{text}`、`abort`、`compact` `{instructions?}` |
| 状态 | `state.get`、`status.get`、`models.list`、`commands.run` `{line}` |
| 选项 | `options.get` `{keys?, describe?}`、`options.set` `{values}`、`config.describe` `{keys?}` |
| 扩展 | `events.list`、`events.subscribe` `{include?, exclude?}`、`tools.register` `{tools}`、`hooks.subscribe` `{hooks}` |
| 服务 | `services.list`、`services.call`、`services.register`、`services.unregister`、`registrations.release`；契约中每个远程方法都以 `service.method` 提供（`theme.*`、`llm.*`、`usage.get`，见 `mare rpc schema`） |
| 输出恢复 | `spill.list_backends`、`spill.save`、`spill.read`、`spill.remove` |
| 生命周期 | `initialize`、`shutdown` |
| 对等 | `peer.info`、`peer.message`、`peer.notify_when_idle`（见[对等套接字](#对等套接字)） |

### 提示

`prompt` 接受 `{text, attachments?, content?, wait?, requestId?}`，返回 `{started, queued, turnId?, result?}`。

- 不带 `wait` 时，响应立即到达，你通过 `event` 通知跟踪进度。带 `wait: true` 时，响应在这一轮结束后到达，`result` 包含 `{text, messages, usage, error?}`。
- 如果智能体正忙，提示词会作为后续消息排队：`queued: true`，没有 `turnId`。
- `attachments` 的条目是 `{kind?, path?, data?, mime?, url?, name?}`，`kind` 为 `file`、`image`、`video`、`audio` 之一。视频或音频输入会以 `unsupported` 失败。
- `requestId` 使调用在每个会话内幂等。用相同内容重复使用它，会返回第一次的 `turnId` 并带有 `duplicate: true`，且不启动新的一轮。同一个 id 搭配不同内容会以 `request_id_conflict` 失败。空 id 或超过 1024 个 UTF-8 字节的 id 会在执行任何操作前以 `-32602` 拒绝。

`steer` 把文本注入正在运行的这一轮。`follow_up` 把它排队，在这一轮之后处理。`abort` 中断这一轮并取消任何待处理的 `tool.call`。

### 选项

`options.get` 会对敏感值（凭据、provider 密钥和请求头）做脱敏，与 `/config` 相同。带 `describe: true` 时，它为每个键返回 `{effective, default?, source?, description?, type?, deprecated?, sensitive, redacted}`。`options.set {values: {model: "...", effort: "..."}}` 是设置 `mare.o.<name>` 的 RPC 形式。见[选项](../configure/options.md)。

### 宿主工具

```json
{"jsonrpc":"2.0","id":2,"method":"tools.register","params":{"tools":[
  {"name":"lookup","description":"Look up a ticket","readonly":true,
   "parameters":{"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}}]}}
```

注册的工具与内置工具并列。你需要 `capabilities.tools: true`；mare 通过调用 `tool.call`（见下文）来回应。连接注册的工具和钩子会在它断开时被移除。

### 钩子

`hooks.subscribe {event, priority?, prepend?, timeout_ms?, callbacks: ["handle"]}` 需要 `capabilities.callbacks: true`，并返回 `{registration_id}`（通过 `registrations.release` 释放）。`prepend: true`（或 `priority > 0`）让监听器排在先前注册的监听器之前。`agent/queue` 和 `status/changed` 使用 `emit`；`request/prepare` 使用 `serial`；`request/build`、`tool/result` 和 `tool/rewrite` 使用 `waterfall`。`request/ready`、`tool/before`、`tool/approval` 和 `net/approval` 等决策点使用 `policy`。所有模式均通过 `callback.call`（`callback: "handle"`，`arguments: {event, mode, args}`）投递。

## 来自 mare 的回调

mare 以请求的形式发送这些回调。对每一个都要用结果或错误来回答。

| 回调 | 参数 | 结果 |
|---|---|---|
| `tool.call` | `{name, callId, arguments}` | `{content, isError?, terminate?}`。`content` 是字符串，或 `{type:"text", text}` 与 `{type:"image", data, mime}` 块的列表。缺失或无效的 `content` 会变成工具错误，绝不会变成空的成功。当工具批次的每个结果都设置 `terminate: true` 时，运行会停止而不再询问模型（仍由 `agent/turn-stopping` 决定）。 |
| `approval.request` | `{kind: "tool"\|"network", callId?, tool?, arguments, command?, diff?, host?, cwd, reason?, sideEffect?, unconfined, proposedAmendment?}` | `{decision, amendment?, reason?}` |
| `callback.call` | `{registration_id, callback, session_id?, turn_id?, call_id?, arguments}` | 声明的回调返回值（`null`、`{"next":true}`、`{"value":...}`） |
| `ui.select` | `{title, body?, items: [{label, detail?}], selected?}` | `{index}`（`null` = 已取消） |
| `ui.input` | `{title, placeholder?, secret?}` | `{text}`（`null` = 已取消） |
| `ui.confirm` | `{prompt, default?}` | `{confirmed}` |
| `service.call` | `{registrationId, service, method, arguments, callerId?}` | 声明的 JSON 结果 |

对于耗时较长的 `tool.call`，发送 `tool.update` 通知 `{callId, partial}`，其中 `partial` 是像 `{"output": "..."}` 这样的对象。

### 审批

`approval.request` 只发送给声明了 `capabilities.approvals` 的主连接。`decision` 的取值：

| 决定 | 效果 |
|---|---|
| `allow` | 运行一次。 |
| `allow_session` | 运行；permissions 插件会在本会话内记住这项授权。 |
| `allow_amend` | 运行，并把 `amendment` 交给 permissions 插件，持久化为一条规则。 |
| `deny` | 拒绝。 |
| `abort` | 拒绝并结束当前一轮。 |

没有回答、回答无效、超时或断开都计为 `deny`。mare 不认识的决定值会被拒绝，并按 `deny` 处理。网络访问需要明确的肯定回答；弃权的监听器不会授予它。

### 钩子的回答

`waterfall` 用 `{"next":true}` 原样继续，用 `{"next":true,"value":...}` 改写后传给下一个监听器，或用 `{"value":...}` 短路；`{}` 会产生 `invalid_result`。`tool/rewrite` 的 `value` 是包含 `arguments` 的调用对象，例如 `{"value":{"id":"call-1","name":"tool","arguments":{"key":"new"}}}`。`policy` 决策放在 `value` 中，例如 `{"value":{"decision":"allow"}}`（也可以是 `ask`、`deny`，并附带可选投票字段）。缺少 `value` 表示弃权；未知决定或字段、其他无效回答、超时、断开或撤回 `capabilities.callbacks` 都会拒绝，第一个 deny 会停止分发。

### 取消与超时

当回调不再活动时，mare 发送 `$/cancelRequest {id}`。请关闭它的界面，并忽略之后的任何回答。普通回调在 `callbackTimeoutMs` 之后超时。超时或断开时：

| 回调类别 | 结果 |
|---|---|
| 宿主工具 | 工具错误。 |
| 策略钩子和 `approval.request` | `deny`。 |
| `serial` 和 `waterfall` 钩子 | 错误会传给分发方。 |
| UI 调用 | 已取消。 |

## 通知

| 通知 | 参数 | 说明 |
|---|---|---|
| `event` | `{type, data, session_id?, session_epoch?, seq, turn_id?}` | `turn_id` 与 `prompt` 的结果匹配。`seq` 在每个 `(session_id, session_epoch)` 内严格连续递增。 |
| `snapshot` | `{session_id?, session_epoch, seq, baseline_id, retained, parts}` | 在 `events.subscribe` 返回 `mode = "baseline"` 后立即发送，或在慢游标被淘汰发出 `lagged` 后立即发送。 |
| `lagged` | `{from_seq, to_seq}` | 游标落后的序号范围，随后紧跟新的 `snapshot`。 |
| `status/changed` | `{state, message, session, cwd, model, pid, seq}` | `state` 为 `idle`、`working` 或 `blocked`。无论 `events.subscribe` 如何，都会发送给每个连接。忽略比你见过的最后一个更小的 `seq`。 |
| `ui.notify` | `{text, ...}` | 给用户的消息。 |
| `stream.failed` | `{error}` | 事件流不完整，连接将关闭。 |
| `$/cancelRequest` | `{id}` | 回调被取消。 |
| `peer.idle`、`peer.message_status` | 见下文 | 仅限对等套接字。 |

默认情况下，`event` 携带与 `mare --json` 相同的公开事件（见 [JSON 事件流](json-stream.md)）。`public_events` 选项为两者添加插件事件名称。`events.subscribe {include: [...]}` 按名称或 `prefix*` 选择加入更多 JSON 内核事件。进程本地和 provider 私有的事件从不送达。

### 续接与基线同步

当 `events.subscribe` 返回 `mode = "baseline"`（或在收到 `lagged` 后立即收到 `seq = S` 的新 `snapshot`）时，客户端按如下顺序恢复状态：

1. **先缓存 `S` 之后的事件**（`seq >= S + 1`），在分页拉取基线期间不要立即改动尚未对齐的状态。
2. 通过 `baseline.read { baseline_id, part, cursor? }` **分页读取 `snapshot.parts` 中的每个部分**（如 `"entries"`、`"active_items"`），直到不再返回 `next_cursor`。若因 60 秒空闲超时、epoch 变更、重订阅或读完释放收到 `{ status = "stale" }`，重新调用 `events.subscribe` 获取新基线。
3. 基线读取完毕后 **按序应用已缓存的事件**，并校验每条增量的 `item/delta.offset`（或内容块 `offset`）是否等于本地长度；若不一致，不带 `last_seq` 重新调用 `events.subscribe` 重建状态。

## 错误

每个错误都有 `error.data.code`，取自与 Lua 错误值共用的同一套词表；`error.data.data` 是该码的附加数据。数字只做分组：JSON-RPC 标准的五个、取消用 `-32800`，其余一律 `-32000`。服务自己的码写作 `<服务>.<名字>`，由服务契约声明，`services.list` 会列出；未声明或无法编码的错误是 `internal`，消息有长度上限。完整列表见 [RPC 参考](../reference/rpc.md)。

| `data.code` | 数字 | 含义 |
|---|---|---|
| `parse_error` | `-32700` | 解析错误。 |
| `invalid_request` | `-32600` | 无效请求：也包括 `initialize` 之前的调用、重复的进行中 id、超长的行。 |
| `method_not_found` | `-32601` | 未知方法，或 peer socket 上不允许的方法。 |
| `invalid_arguments` | `-32602` | 参数无效。 |
| `internal` | `-32603` | 内部错误；消息有长度上限，不带原始错误值。 |
| `cancelled` | `-32800` | 已取消（`$/cancelRequest`、归属释放、关闭）。 |
| `overloaded` | `-32000` | 进行中的请求超过 256 个。 |
| `busy` | `-32000` | 某项每连接上限已满，或 peer 入站队列已满。 |
| `unsupported_version` | `-32000` | 不支持的协议版本。 |
| `request_id_conflict` | `-32000` | `prompt` 的 `requestId` 被不同内容重复使用。 |
| `unsupported` | `-32000` | 不支持的能力或媒体输入；`data.data.capability` 说明是哪一项。 |
| `timed_out`、`disconnected`、`denied` | `-32000` | 服务调用超时、回调断开、对本连接不允许。远端实现返回的错误没有结构化码时为 `internal`。 |

## 限制

- 请求行最大可为 64 MiB。更长的行会被跳过，并以 `-32600` 回答。
- 每个连接最多接纳 4096 个选中的事件和 64 MiB 的序列化事件记录，输出队列最多容纳 4096 行和 64 MiB。超出预算的记录或行会使该连接失败。
- 选中的事件在被接纳时确定。对 `events.subscribe` 的更改适用于之后的事件。
- 响应排在已被接纳的事件之后。
- 如果某个事件无法编码或送达，mare 会在输出仍可写时发送 `stream.failed`。如果不可写，则以 EOF 或被截断的行作为信号。
- 失败或关闭的标准输出会取消活动的一轮。失败的对等连接不会取消共享的会话。

## 对等套接字

通过 `peer.client_connect` 打开的出站客户端属于 RPC 连接，切换会话后仍保持打开。可以用 `peer.client_close` 关闭，RPC 连接断开时也会自动关闭。每条消息的 `from.sessionId` 都是发送时的当前会话 ID。

交互式会话还会监听 `<state>/peers/<pid>.sock`，用 `--peer` 启动的 `--rpc` 或无界面运行也会如此。同一用户的其他程序可以与它通信。该套接字使用本协议的一个最小权限子集：

- 套接字在 0700 目录中，权限为 0600。mare 会检查连接进程的用户 id，并断开其他用户。在 Windows 上，传输是当前用户拥有的命名管道，随机名称写入套接字路径处的端点文件。
- 对等方可以调用 `initialize`、`peer.info`、`status.get`、`peer.message`、`peer.notify_when_idle` 和 `shutdown`（只结束该连接）。其他一切都以 `-32601` 失败。
- 要允许更多，在 `peer` 选项中列出方法名称或 `prefix*` 条目，以及用于事件流的 `"events"`：

```lua
mare.setup {
  peer = { name = "main", allow = { "prompt", "tools.register", "events" } },
}
```

获准 `options.set` 的 peer 只有同时获准 `llm.set_model` / `llm.set_effort` 才能改 `model`、`effort`；其他选项只有其定义声明可授予 peer（`peer = true`，目前是 `reduce_motion`）时才能改，其余只有 owner 可改。

`peer = false` 会关闭套接字。对等方永远不会接管 UI 或审批。对等套接字上的请求行限制为 1 MiB，同时最多有 32 条入站消息在等待用户处理。

| 方法 | 参数 | 结果 |
|---|---|---|
| `peer.info` | `{}` | `{name, pid, cwd, version, allowed}` |
| `status.get` | `{}` | 统一状态，形状与 `status/changed` 相同。 |
| `peer.message` | `{from: {name?, pid?, cwd?, sessionId?}, text, notifyWhenIdle?, policy?}` | `{id, status}` |
| `peer.notify_when_idle` | `{}` | `{ok}`，之后在会话下一次变为空闲或退出时，发送一次 `peer.idle {pid, name, state}` 通知。 |

发送方在 `from` 和 `policy` 中关于自己的说法会展示给接收方用户，且绝不授予任何权限。空的 `text` 会以 `-32602` 失败。消息会被保留，直到接收方用户接受或拒绝，答复以 `peer.message_status {id, status}` 通知到达，值为 `delivered` 或 `rejected`。送达的消息会作为后续消息进入智能体，并包裹在一个数据边界内，标明它来自另一个会话。

### 从 shell 发送消息

```sh
mare peer send --to main "tests are green on the integration branch"
printf 'see the diff in /tmp/x.patch' | mare peer send --to main
```

`--to` 接受套接字路径或已注册的会话名称。不带它时，mare 使用 `$MARE_PEER_SOCKET`，由 mare 会话启动的工具和钩子会继承它。该命令打印结果状态（`held`、`delivered` 或 `handled`），接收方接受消息时以 0 退出。文本来自参数，没有参数时来自标准输入。
