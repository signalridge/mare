# 客户端 SDK（TypeScript 与 Python）

官方客户端 SDK 位于本仓库的 [`sdk/typescript`](../../../sdk/typescript/README.md) 和 [`sdk/python`](../../../sdk/python/README.md) 目录中，直接基于 `mare rpc schema` 生成的线缆类型（`scripts/gen_sdk.py`）封装 [mare RPC 3.3](rpc.md)。两者均**零运行时依赖**：TypeScript 要求 **Node.js >= 22**；Python 要求 **Python >= 3.11**（`asyncio` 核心，导入名 `mare_sdk`）。

> **状态：** 两个包目前均保留在仓库内，尚未发布到 npm 或 PyPI。TypeScript SDK 覆盖 stdio 启动、`mare --web` WebSocket 连接、自定义传输、带类型和无类型 `call()`、SDK 托管的事件订阅、`startSession`/`resumeSession`/`forkSession`、会话操作、`Session.run`、流式 `TurnHandle`、动态 `approval`/`elicitation`/`ui.*` 回调、宿主工具（`tool()`）以及按运行时 `mode` 处理的钩子（`hook()`）。Python SDK（`mare_sdk`）以 `snake_case` 和 `asyncio` 镜像了完整 API，并提供可选 WebSocket extra（`mare-sdk[ws]`）和同步外观（`mare_sdk.sync`）。两者的打包与发布将在后续阶段提供。

## 本地构建与测试

在仓库根目录执行：

```sh
just sdk
```

或在 `sdk/typescript` 内执行：

```sh
npm ci --prefer-offline --ignore-scripts --no-audit --no-fund
npm run build
npm test
```

仅运行 Python SDK 测试（仓库根目录）：

```sh
PYTHONPATH=sdk/python/src python3 -X dev -W error -m unittest discover -s sdk/python/tests
```

编译后的 TypeScript JavaScript 和 `.d.ts` 类型声明输出到 `sdk/typescript/dist/`。两套测试均使用本仓库的 debug 二进制（`MARE_BIN` 或 `target/debug/mare`）与脚本化的 `faux` 模型。

## 启动 mare 与自定义传输

使用 `Mare.spawn()` 通过 stdio 管道启动 `mare --rpc`：

```ts
import { Mare } from "@signalridge/mare-sdk";

await using mare = await Mare.spawn({
  model: "faux/echo",
  persist: false,
  onApproval: async (req) => ({ decision: "deny", reason: "interactive approval disabled" }),
});

const session = await mare.startSession();
const result = await session.run("Summarize this repository.");
console.log(result.text ?? "");
```

Python（`asyncio`，`snake_case`）：

```python
import mare_sdk

async with await mare_sdk.spawn(
    model="faux/echo",
    persist=False,
    on_approval=lambda _req, _ctx: {"decision": "deny", "reason": "interactive approval disabled"},
) as mare:
    session = await mare.start_session()
    result = await session.run("Summarize this repository.")
    print(result.get("text") or "")
```

二进制查找顺序为 `mareBin`/`mare_bin`、`$MARE_BIN`、`PATH` 中的 `mare`（Windows 为 `mare.exe`）。启动选项一一映射到现有 CLI 参数（`cwd` → `-C`、`model` → `--model`、`permission` → `--permission`、`approvalPolicy`/`approval_policy` → `--approval-policy`、`trust` → `--trust` / `--no-trust`、`persist: false`/`persist=False` → `--no-session`、`set`/`set_options` → `--set k=v`，以及额外 `args`）。`home` 用于设置 `MARE_HOME`。传入 `env` 时会**替换**子进程环境，而不是继承父进程环境。

使用 `Mare.fromTransport(transport, options)`（TypeScript）或 `mare_sdk.from_transport(transport, ...)`（Python）可以在实现 `send`、`onMessage`/`on_message`、`onClose`/`on_close`、`close` 的任意自定义传输上运行相同的握手和 JSON-RPC 对端逻辑。

## 通过 WebSocket 连接 `mare --web`

使用 `Mare.connect()` 连接到正在运行的 `mare --web` 监听地址（以 `/rpc` 结尾的 `ws://` 或 `wss://`）：

```ts
import { Mare } from "@signalridge/mare-sdk";

await using mare = await Mare.connect({
  url: "ws://127.0.0.1:7432/rpc",
  tokenFile: process.env.MARE_TOKEN_FILE,
});

const session = await mare.startSession();
const result = await session.run("Summarize this repository.");
console.log(result.text ?? "");
```

- **运行时要求：** 在 **Node.js >= 22** 上无需自定义 `socketFactory`（全局 `WebSocket` 在 Node.js 22.0.0 默认启用、22.4.0 标记为稳定，并通过 Undici 支持 `headers` 选项）。
- **令牌处理：** 传入 `token` 或 `tokenFile`（不可同时传入）。`tokenFile` 在连接时读取；读取失败时仅报文件路径，绝不泄露文件内容。错误消息、关闭原因和 `toString()` 均会脱敏令牌并移除 URL 中的用户名和密码。
- **Header 与 Query 鉴权：** 默认（`authTransport: "auto"`）在运行时或 `socketFactory` 支持握手请求头时（Node.js >= 22、Bun 或自定义 `socketFactory`）使用 `Authorization: Bearer <token>`，否则才回退到 `?token=`。指定 `authTransport: "header"` 且运行时不支持请求头时会抛出 `UsageError`。**警告：** `?token=` 查询参数可能被代理和服务器访问日志记录，请尽量使用请求头鉴权。
- **鉴权失败与不自动重连：** 关闭码 `4001` 会以 `AuthError` 失败或关闭。当令牌文件在进程外轮换（例如执行 `mare token rotate`）时，已打开的 WebSocket 连接会在服务端下一次撤销检查时以 `4001` 关闭——即下一次收到入站帧（`Text`、`Ping` 或 `Pong`）、发送出站帧或服务端保活 ping 触发时（默认 `15 s`）；进程内轮换会通过 watch 通道唤醒连接泵。连接被拒、路径错误（HTTP 404）、TLS 错误以及服务器无响应均会在 `connectTimeoutMs`（默认 `10000` ms）内以有界错误拒绝。注意 Node 全局 `WebSocket` 会将 HTTP 握手拒绝（包括 401/404）报告为通用关闭码 `1006`，不暴露 HTTP 状态码。SDK **不会自动重连**：套接字关闭时所有待处理请求与活跃迭代器均会结束，与 stdio 一致。
- **限制：** 与 stdio 及服务端 `MAX_LINE` 一致：最大收发 UTF-8 消息 `64 MiB`（`maxMessageBytes`，关闭码 `1009`），二进制帧以 `1003` 拒绝，发送缓冲上限 `64 MiB`（`maxBufferedBytes`，关闭码 `1013`）。
- **关闭：** `mare.close()` 仅断开该 WebSocket 客户端，不会停止 `mare --web` 服务端或其他客户端的会话。

完整示例见 [`examples/websocket-connect.ts`](../../../sdk/typescript/examples/websocket-connect.ts)。

## 会话与 `run()`

- `mare.startSession({ cwd?, name?, requestId?, onApproval? })` 携带 `request_id`（默认 UUID）调用 `session.create`，并在收到响应时同步注册 `Session`。
- `mare.resumeSession(sessionId, { onApproval? })` 调用 `session.load`。找不到会话 ID 时直接报错，绝不会回退为创建新会话。
- `mare.forkSession(sessionId, { beforeItemId?, name?, requestId?, onApproval? })` 携带 `request_id`（默认 UUID）调用 `session.fork`，并在收到响应时同步注册分叉后的 `Session`。在同一宿主上以相同 `requestId` 重发会返回原分叉会话，不会重复创建。
- `mare.listSessions(params?)`、`mare.archiveSession(id)`、`mare.unarchiveSession(id)` 与 `mare.deleteSession(id)` 是对应 RPC 方法的一行封装。**`deleteSession` 不可逆**，SDK 不添加客户端确认守卫。
- `session.setOptions(values)`、`session.setPermission(name, { confirm? })` 与 `session.close({ ifUnused? })` 封装 `options.set`、`permissions.set` 与 `session.close`。当 `session.close()` 真正关闭了会话（`result.closed !== false`）时，活跃的 `events()` 迭代器会正常结束，未完成的 `TurnHandle` 会以 `TransportClosedError` 结束；若该会话持有最后一个审批处理器，客户端能力也会随之更新。
- `session.run(input, { outputSchema?, parse?, signal?, requestId?, effort? })` 以 `when_busy: "reject"` 和 `request_id` 发送 `agent.prompt`，然后调用 `agent.wait`：
  - **结构化输出：** 传入 `outputSchema` 时，由 mare 在服务端校验最终输出。`run()` 原样返回 `wait` 的结果（含 `structured`）。传入 `parse` 时，仅在轮次完成且 `structured !== undefined` 时调用，并将返回值放在 `result.parsed` 中。SDK 不会修复无效输出，失败轮次原样返回且不调用 `parse`。
  - **会话繁忙：** `when_busy: "reject"` 会将繁忙状态映射为 `BusyError`（待当前轮次结束后可重试）。如需排队发送，请使用 `session.stream(input, { whenBusy: "queue" })` 或 `mare.call("agent.prompt", { session_id, input, when_busy: "queue" })`。
  - **取消：** 开始前触发 `signal` 会直接抛出 `AbortError` 而不会发送 `agent.prompt`；轮次进行中触发时会发送对应 `turn_id` 的 `agent.cancel` 并以 `AbortError` 拒绝。

## 流式轮次、steer 与 `events()`

使用 `session.stream(input, { whenBusy?, outputSchema?, effort?, requestId?, signal?, maxBuffer? })` 获取 `TurnHandle`：

```ts
import { isEvent, isLaggedEvent } from "@signalridge/mare-sdk";

const turn = await session.stream("Refactor the parser.");
for await (const ev of turn) {
  if (isEvent(ev, "item/delta") && typeof ev.data.delta === "string") {
    process.stdout.write(ev.data.delta);
  } else if (isLaggedEvent(ev)) {
    console.error(`missed events ${ev.from_seq}..${ev.to_seq}`);
  }
}
const result = await turn.wait();
```

- **回复前缓冲：** 按 [RPC 限制](rpc.md#limits)，mare 可能在 `agent.prompt` 响应之前就推送 `turn/started` 及早期事件。当会话上有 `stream()` 请求在途中时，路由器会缓冲未被认领的事件，并仅将新 `turn_id` 的事件按顺序交给新的 `TurnHandle`，其他或更早轮次的事件不会混入。
- **排队提示：** 当 `when_busy` 为 `"queue"`（`stream()` 默认值）或正在压缩上下文时，`agent.prompt` 返回 `{ status: "queued", input_id }`。`TurnHandle` 会跟踪 `queue/changed` 以及携带该 `input_id` 的 `item/started`/`item/completed`，在真正开始后绑定到对应 `turn_id`、回放缓冲的 `turn/started`，并针对该真实轮次执行 `wait()`。排队期间调用 `turn.cancel()` 会发送 `agent.delete_queued`；若在开始前被移除，迭代器和 `wait()` 会以 `AbortError` 结束。如果前一轮失败或被停止，mare 会把该提示留在队列中而不自动开始：用 `mare.call("agent.continue", { session_id })` 继续，或取消该句柄。
- **中途加入：** `session.turn(turnId, { maxBuffer? })` 仅接收后续事件，初始 `complete === false`。开始迭代时会发送 `agent.wait { timeout_ms: 0 }` 探测状态：已结束的轮次会直接正常结束迭代而不挂起，不存在的轮次会抛出 `MareRpcError`。
- **有界缓冲与 `lagged`：** 每个 `TurnHandle` 与 `session.events()` 队列上限为 `maxBuffer`（默认 `1024`）。消费过慢时，较旧事件会合并为 `{ type: "lagged", from_seq, to_seq }` 标记并将 `handle.complete` 设为 `false`；`turn/completed` 保存在独立槽位中，确保迭代器仍会正常结束。已绑定轮次收到服务端 `lagged` 后会通过 `agent.wait`（无轮询）收尾，即使 `turn/completed` 落在缺口内也不会挂起；未绑定的排队提示会查询 `agent.list_messages`（匹配 `input_id` 与 `turn_id`）和 `agent.list_queue`：若已进入消息记录则绑定并通过 `agent.wait` 结束，若仍在队列中则继续等待，若两者均不存在则以 `MareError` 结束而非挂起。
- **事件过滤：** 若 `events`（`include`/`exclude`）排除了 `turn/completed`，`TurnHandle` 会在所有匹配的已入队事件到达后通过 `agent.wait`（无轮询）正常结束。若同时排除了 `item/started` 和 `item/completed`，流上无法观测到排队提示启动，此时 `stream()` 会立即以 `UsageError` 失败——请保留其中之一或传入 `whenBusy: "reject"`。
- **单读者：** 每个 `TurnHandle` 仅支持一个 `for await` 读者。再次迭代会抛出 `UsageError`；如需第二个读者请使用 `session.events()` 或 `session.turn(id)`。
- **提前退出迭代：** 在 `for await` 中提前 `break` 会立即解除监听并释放缓冲，**不会取消该轮次**。如需取消请调用 `turn.cancel({ halt?, clearQueue? })`。
- **控制方法：** `turn.steer(input, { requestId?, clientId?, source? })` 携带 `expected_turn_id` 和 `request_id` 发送 `agent.steer`（若提示仍在排队中则抛出 `UsageError`）。`session.steer(...)` 和 `session.cancel(...)` 提供会话级调用。
- **`session.events({ maxBuffer? })`：** 流式返回该会话的全部事件（`PublicEvent`、`UnknownEvent`、`{ type: "lagged", ... }` 与 `{ type: "snapshot", snapshot }`）。`TurnHandle` 会忽略 `snapshot` 标记，并原样传递未知的插件/未来事件。
- **结束语义：** 所有轮次终态都会结束迭代器并结算 `wait()`——正常完成、错误、中断、被其他客户端取消、提示被拒、`session.close()`、`mare.close()`、连接断开或进程退出（`TransportClosedError`）。连接断开或关闭时，缓冲中尚未读取的事件会先被排空，随后再抛出错误。

完整的流式与 steer 示例见 [`examples/stream-steer.ts`](../../../sdk/typescript/examples/stream-steer.ts)。

## 审批、征询与 UI 回调

可在 `Mare.spawn` / `Mare.fromTransport` 上传入 `onApproval`、`onElicitation`、`ui`，或通过 `mare.onApproval(handler)`、`mare.onElicitation(handler)` 和 `mare.ui({ select?, input?, confirm?, editor?, questions? })` 动态更新。会话级审批覆盖通过 `startSession` / `resumeSession` / `forkSession` 或 `session.onApproval(handler)` 设置。

- `approval.request` 优先路由到匹配 `session_id` 的会话处理器，否则回退到客户端处理器。
- `mare.ui(...)` 按传入字段合并；传入 `undefined` 表示移除对应处理器。
- 仅当某类回调至少安装了一个处理器时，SDK 才会声明对应的能力（`approvals`、`ui`、`elicitation`）。增删处理器会按顺序通过 `connection.set_capabilities`（携带全部四个布尔值）动态同步。未安装处理器时，mare 不会发送该回调，也不会阻塞等待回复。
- 若回调处理器抛出异常或 reject，SDK 会返回不含堆栈或环境变量的有界 JSON-RPC 错误；mare 会将错误、超时和断开视为拒绝/取消，而不会挂起。
- 收到针对待处理回调的 `$/cancel_request` 时，SDK 会中止 `ctx.signal` 并丢弃之后到达的返回值。

## 宿主工具与钩子

通过 `mare.tool(def)`（`scope: "all"`）或 `session.tool(def)`（`scope: "session"`）注册宿主工具，通过 `mare.hook(event, handler, opts?)` 或 `session.hook(event, handler, opts?)` 订阅钩子。两者都返回包含幂等 `release()`（同时实现 `[Symbol.asyncDispose]`）的 `Registration`。存在活跃注册时，SDK 会动态开启 `capabilities.callbacks`，并在最后一个注册释放后撤回。

> **安全警告：** 宿主工具运行在**你的**进程中，拥有该进程的全部权限，完全位于 **mare 沙箱之外**。无论 `sideEffect` 为何值，所有通过 RPC 注册的宿主工具都会被强制设为 `unconfined = true`。在 `read-only` 和 `auto` 权限预设下，mare 仍会在执行前请求审批（`approval.request` 携带 `unconfined: true`），除非已有匹配的会话/持久规则放行（“允许并记住”会保存永久全局工具级放行规则）或使用 `full-access` 预设。此外，`mare.tool()` / `mare.hook()`（`scope: "all"`）会注册到**该服务器上的所有活跃会话**，包括其他客户端创建的会话——你的进程会执行并非由你发起的会话调用。使用 `session.tool()` / `session.hook()`（或传入 `{ session }`）可将注册限定在单个会话内。

- **返回值与错误：** `execute(args, ctx)` 可返回字符串、内容块数组（`text`/`image`）、`{ content, is_error?, terminate?, details? }`、`undefined`（按 `{ content: "" }` 发送）或任意可 JSON 序列化值（编码为 `content`）。抛出或 reject 时返回不含堆栈的有界 `{ content, is_error: true }`。每次调用严格只结束一次。
- **进度更新：** `ctx.progress(partial)` 发送 `callback.update`。调用结束或中止后的更新会被忽略；单次调用最多转发 `maxProgressUpdates` 条（默认 `1024`，与服务端更新通道容量一致）。
- **中止与超时：** `ctx.signal` 会在 `$/cancel_request`、`reg.release()`、`session.close()`、连接断开或 `timeoutMs` 到期时触发。中止或超时后的迟到返回或拒绝会被静默忽略，不产生未处理 rejection。注意：`turn.cancel()`（`mode: "cancel"`）会立即停止轮次并发送 `$/cancel_request`；`turn.cancel({ halt: true })`（`mode: "halt"`）的设计是等待当前运行中的工具结束后再终止轮次，因此永不返回的宿主工具会让 `halt` 中的轮次一直挂起到超时（`timeoutMs` 或 `callback_timeout_ms`）。
- **作用域与会话重开：** `mare.tool()` / `mare.hook()`（`scope: "all"`）保留在连接上，作用于服务器上的所有活跃会话（含其他客户端创建的会话），并在连接保持打开期间自动重新注入到新建或恢复的会话中。`session.tool()` / `session.hook()`（`scope: "session"`）在会话关闭时被移除，**不会**在 `resumeSession()` 后恢复，需要重新注册。连接断开时该连接拥有的所有注册都会释放。未传 `replace: true` 的重名工具、非法名称（需匹配 `^[A-Za-z0-9_-]+$`，1–64 字符）及非法 schema 均返回服务端 `MareRpcError`。
- **钩子按运行时 `mode` 组装回答：** mare 会在每次 `callback.call` 中携带该事件的 `mode`（`{ event, mode, args }`）。SDK 严格依据该运行时 `mode` 组装返回值（`BuiltinHookModes` 是编译期类型提示，并在编译期拒绝非 `waterfall` 内置模式中使用 `stop()`）：
  - `emit`：忽略返回值（发送 `null`）。生产者会等待回调返回或 `timeout_ms` 到期。
  - `serial` / `parallel` / `policy`：`{ value }`（返回 `undefined` 发送 `{}`，在 `policy` 中表示弃权，其他表示 `nil`）。
  - `waterfall`：返回 `undefined` 发送 `{ next: true }`，普通值发送 `{ next: true, value }`，`stop(value)` 发送 `{ value }` 短路后续监听器（`stop()` 要求非空值，在非 `waterfall` 模式下抛出 `UsageError`）。
  - 未知模式：SDK 不做猜测，直接返回包含该模式名的 JSON-RPC 错误。
- **失败语义：** `policy` 钩子**默认失败拒绝（fail-closed）**（错误、超时、断开或非法响应均视为 `deny`）。`serial`、`parallel`、`waterfall` 会将错误、超时和断开传播到分发调用方。进程内事件（如 `agent/queue`）会被服务端以 `-32602`（`invalid_arguments`）拒绝。只要插件声明允许远端参与，不在 `--clean` 目录内的插件事件也能同样工作。

完整示例见 [`examples/tools-and-hooks.ts`](../../../sdk/typescript/examples/tools-and-hooks.ts)。

## 事件订阅

在 mare 中，`events.subscribe` 是连接级状态：任何一次显式的单会话 `events.subscribe` 都会将整条连接收窄到显式订阅的会话集合，并丢弃其他会话的 `scope: "all"` 订阅。

为了避免调用方静默切断其他会话的事件流，SDK 托管了 `events.subscribe`：

1. 在 `initialize` 之后，SDK 立即发送**唯一一次**仅实时的 `events.subscribe { scope: "all", include?, exclude? }`。可通过 `Mare.spawn` / `Mare.fromTransport` 的 `events: { include, exclude }` 选项设置过滤条件。
2. `session.create`、`session.load` 与 `session.fork` 依赖 mare 的默认自动订阅（SDK 不会传 `subscribe: false`，也不会发送单会话订阅）。
3. `event`、`lagged` 与 `snapshot` 通知按 `session_id` 路由到对应 `Session`。原始 `mare.on("event", ...)` 仍能看到连接上的全部事件，包括未通过 `startSession`/`resumeSession`/`forkSession` 注册的会话事件。
4. `mare.call("events.subscribe", ...)` 已被保留，调用会在本地以 `UsageError` 拒绝。如需直接控制 `events.subscribe`，请直接使用自定义传输；这样做会替代 SDK 的路由。

## 调用方法与插件服务

`mare.call()` 提供两种重载：

- **带类型重载**：针对 `mare rpc schema` 生成的内置契约方法（`Methods`）。
- **无类型重载**：`call(method: string, params?: unknown)`，用于运行时注册的插件服务（包括 `initialize` 之后通过 `/reload` 等方式新增的服务）。

由于插件服务可能在握手之后出现，无类型重载不会在本地用 `supports()` 拦截；以 mare 返回的 `-32601`（`method_not_found`）为准并抛出 `MareRpcError`。如需预先检查可用性，请调用 `mare.supports(method)` 或 `mare.call("services.list")`。

## 错误与安全重发

所有错误都继承自 `MareError`：

- `MareRpcError`：包含 `code`、`dataCode`（`error.data.code`）、`data`、`retryableBeforeCommit` 和可选的 `requestId`。
- `BusyError`：`dataCode === "busy"` 时的 `MareRpcError` 子类。
- `TransportClosedError`：包含有界 `stderrTail`（最多 64 KiB）、`exitCode`、`signal` 和可选的 `requestId`。
- `IncompatibleServerError`：服务器 RPC 主版本不兼容时抛出（子进程会被回收）。
- `UnsupportedError`：当 `supports(method)` 为 `false` 时，由带类型包装方法在本地抛出。
- `UsageError`：SDK 用法错误，例如调用被保留的 `events.subscribe`，或在排队提示尚未开始时调用 `turn.steer()`。
- `AbortError`：调用方通过 `AbortSignal` 取消操作，或排队提示在开始前被取消/移除。
- `AuthError`：WebSocket 鉴权失败（关闭码 `4001`，或 `tokenFile` 缺失/为空）。携带可选 `closeCode` 与 `reason`，绝不包含令牌。

SDK 绝不自动重试。`agent.prompt`、`agent.steer`、`session.create` 和 `session.fork` 始终携带 `request_id`（调用方传入或自动生成的 UUID）。不在提交前拒绝列表中的错误（见 `isRejectedBeforeCommit(code)`）以及 `TransportClosedError` 会附带 `requestId`。在同一宿主上重发时，请使用相同的 `requestId` 以便 mare 去重；如果重新启动了新的 stdio 进程（回执仅存在于进程内存中），重发前请先检查 `agent.list_messages` 或 `session.list`。

## 版本兼容性

SDK 使用协议版本 `3.3`（`PROTOCOL_VERSION`）。主版本不同时握手失败并抛出 `IncompatibleServerError`。次版本更旧的服务器会被接受；`mare.supports(method)` 读取 `initialize.result.capabilities.methods`，缺少方法时带类型包装方法会在发送前抛出 `UnsupportedError`。

## 关闭连接

`mare.close()` 是幂等的（并发调用共享同一个关闭 Promise），并实现了 `[Symbol.asyncDispose]`：

1. 发送 `shutdown`（受 `shutdownTimeoutMs` 限制，默认 1000 ms）。
2. 关闭 stdin，让 mare 正常退出。
3. 在 Unix 上发送 `SIGTERM`（受 `killTimeoutMs` 限制，默认 1000 ms）。
4. 若进程仍未退出，发送 `SIGKILL`（有界等待）。

`close()` 在子进程退出后才 resolve，会以 `TransportClosedError` 结束所有活跃的 `TurnHandle` 与 `events()` 迭代器，并以 `TransportClosedError` 拒绝后续请求。

## 参见

- [RPC 指南](rpc.md) — 完整协议说明与零依赖 Python 最小客户端
- [RPC 参考](../reference/rpc.md) — 由 schema 生成的方法、回调、通知和错误码目录
- [`sdk/typescript/README.md`](../../../sdk/typescript/README.md) — TypeScript 包快速上手（英文）
- [`sdk/python/README.md`](../../../sdk/python/README.md) — Python 包快速上手（英文）

### Python API

Python SDK（`mare_sdk`）使用 `asyncio` 与同源生成的 Python 3.11+ `TypedDict` 类型（含 `py.typed`），以 `snake_case` 镜像 TypeScript API。全部示例位于 `sdk/python/examples/`：[`basic.py`](../../../sdk/python/examples/basic.py)、[`stream_steer.py`](../../../sdk/python/examples/stream_steer.py)、[`tools_and_hooks.py`](../../../sdk/python/examples/tools_and_hooks.py)、[`websocket_connect.py`](../../../sdk/python/examples/websocket_connect.py) 与 [`sync_basic.py`](../../../sdk/python/examples/sync_basic.py)。

- **核心接口：** `spawn`、`connect`、`from_transport`、`start_session`、`resume_session`、`fork_session`、`list_sessions`、`archive_session`、`unarchive_session`、`delete_session`、`on_approval`、`on_elicitation`、`ui(...)`、`tool`、`hook`、`call`、`on`、`supports`、`close`；`Session` 提供 `run`、`stream`、`turn`、`events`、`steer`、`cancel`、`set_options`、`set_permission`、`on_approval`、`tool`、`hook`、`close`；`TurnHandle` 提供 `async for ev in handle`、`steer`、`cancel(halt=...)`、`wait`、`turn_id`、`input_id`、`complete`、`ended`、`status`。
- **谓词与错误：** `is_event`、`is_lagged_event`、`is_snapshot_event`、`MareError`、`MareRpcError`、`BusyError`、`TransportClosedError`、`IncompatibleServerError`、`UnsupportedError`、`UsageError`、`AbortError`、`AuthError`。
- **取消语义：** 取消等待中的 `call()` 会发送 `$/cancel_request`；取消 `run()` 会发送 `agent.cancel`；跳出 `async for ev in turn` 只解除监听不取消轮次。在 `asyncio` 客户端中，同步的审批/征询/UI/钩子处理器会阻塞事件循环；若需等待或阻塞请使用 `async def`。
- **进程组：** `StdioTransport` 会在独立进程组中启动 `mare`（POSIX 为 `start_new_session=True`，Windows 为 `CREATE_NEW_PROCESS_GROUP`），因此终端按 `Ctrl+C` 时，捕获 `SIGINT` 的宿主可只取消当前轮次而不杀死 `mare`。POSIX 上 `close()` 会向整个进程组发信号。

#### Python 宿主工具

```python
async def echo(args: dict[str, Any], ctx: mare_sdk.ToolExecutionContext) -> str:
    ctx.progress({"step": "formatting"})
    return f"host:{args['text']}"

async with await mare.tool(
    name="echo",
    description="Echo text from the host process.",
    side_effect="read",
    parameters={"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]},
    execute=echo,
) as reg:
    result = await session.run("Call echo.")
```

- `parameters` 是普通 `dict`（不依赖 `pydantic`）。
- **宿主工具运行在你的 Python 进程中，完全位于 mare 沙箱之外**（无论 `side_effect` 为何值均为 `unconfined = true`）。`mare.tool()` 会作用于服务器上的所有活跃会话（含其他客户端发起的会话）；限定单会话请用 `session.tool()`。
- 同步 `execute` 函数运行在独立的守护线程中，不会阻塞事件循环。Python 无法强制终止线程，请检查 `ctx.is_cancelled` 或等待 `ctx.cancel_event` 以便在取消或超时后及时退出。
- `ctx.progress(partial)` 线程安全，在调用时立即快照编码，在结束或取消后忽略更新，并受 `max_progress_updates`（默认 `1024`）限制。

#### Python 钩子

```python
def guard(args: list[Any], ctx: mare_sdk.HookContext) -> object:
    if ctx.mode == "waterfall":
        return mare_sdk.stop({"text": "short-circuited"})
    return {"decision": "deny", "reason": "blocked"}

async with await mare.hook("tool/before", guard) as reg:
    ...
```

- 回答按 mare 在运行时传入的 `mode` 组装：`emit` 忽略返回值；`serial`/`parallel`/`policy` 将 `None` 视为 `{}`（弃权），其他值包为 `{"value": value}`；`waterfall` 将 `None` 视为 `{"next": True}`，普通值包为 `{"next": True, "value": value}`，`mare_sdk.stop(value)`（仅限非 `None`）发送 `{"value": value}`。
- 未知 `mode` 或在非 `waterfall` 模式中使用 `stop()` 会抛出 `UsageError`。

#### Python WebSocket（`mare-sdk[ws]`）

```python
async with await mare_sdk.connect(url="ws://127.0.0.1:7432/rpc", token_file=path) as mare:
    session = await mare.start_session()
    print((await session.run("Hello")).get("text") or "")
```

- 通过 `pip install "mare-sdk[ws]"` 安装可选依赖（`websockets>=15,<18`）。导入 `mare_sdk` 不会加载 `websockets`；未安装时调用 `connect()` 会抛出说明安装命令的 `ImportError`。
- 默认（`proxy=None`）对回环地址（`127.0.0.1`、`localhost`、`::1`、`::ffff:127.0.0.1`）绕过环境代理变量（`HTTP_PROXY`、`HTTPS_PROXY`、`WS_PROXY`、`WSS_PROXY`、`ALL_PROXY`），避免把令牌发送给代理；远端地址默认遵循环境代理，可通过 `proxy=False` 关闭或显式传 `proxy=True`/代理 URL 启用。
- 不跟随任何 3xx 重定向，`connect_timeout_ms` 同时覆盖 WebSocket 升级与 `initialize` 握手，`4001` 抛出 `AuthError`，其他握手错误在 `TransportClosedError` 中报告真实 HTTP 状态码（如 `HTTP 404`）。
- 缺少 `websockets` 时实时 WebSocket 测试会带安装说明跳过。CI 通过固定版本和哈希的 `sdk/python/requirements-ws.txt` 安装依赖并设置 `MARE_REQUIRE_WS_TESTS=1`，确保测试不会跳过。

#### Python 同步客户端（`mare_sdk.sync`）

```python
from mare_sdk import sync

with sync.spawn(persist=False, on_approval=lambda req, ctx: {"decision": "allow"}) as mare:
    session = mare.start_session()
    print(session.run("Summarize this repo.").get("text") or "")
```

- 在单个私有守护事件循环线程上驱动异步客户端（`spawn`、`connect`、`from_transport`、`Mare`、`Session`、`TurnHandle`、`Registration`），多线程可安全共享同一客户端。
- 在 `run()` 期间按 `Ctrl+C`（`KeyboardInterrupt`）会取消当前轮次并迅速抛出 `KeyboardInterrupt`；由于 `mare` 运行在独立进程组中，同一客户端上的后续调用仍可继续。
- 同步的 `on_approval`、`on_elicitation`、`ui` 与 `hook` 处理器各自运行在守护线程中，因此 `input("allow? ")` 等阻塞调用不会卡住其他线程或 WebSocket 心跳，且可在回调内安全调用客户端（如 `session.set_permission(...)`）。
- 在运行中的 `asyncio` 事件循环内调用 `mare_sdk.sync` 会抛出 `UsageError`。未调用 `close()` 直接退出时，`atexit` 会关闭客户端并通过 `ctx.is_cancelled` 通知运行中的同步工具；由于工具运行在守护线程中，卡住的工具不会阻止解释器退出（会在进程结束时中止）。
- **不要**在 `os.fork()` 或 `multiprocessing` `"fork"` 模式下跨进程共享活跃的 `mare_sdk.sync.Mare`，请在子进程内创建客户端或使用 `"spawn"`。
- 提前跳出迭代时，请使用 `with iter(turn) as it:`（或调用 `.close()`）以立即解除监听而不取消轮次。
- 后续阶段才会提供：PyPI 打包与发布。
