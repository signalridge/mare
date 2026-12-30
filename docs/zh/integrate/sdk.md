# TypeScript SDK

官方 TypeScript SDK 位于本仓库的 [`sdk/typescript`](../../../sdk/typescript/README.md) 目录中，直接基于 `mare rpc schema` 生成的线缆类型（`scripts/gen_sdk.py`）封装 [mare RPC 3.3](rpc.md)。它**零运行时依赖**，要求 **Node.js >= 22**。

> **状态（v1）：** 该包目前在仓库内保持私有（`"private": true`），尚未发布到 npm。v1 覆盖通过 stdio 启动 mare、自定义传输、带类型和无类型 `call()`、SDK 托管的事件订阅、`startSession`/`resumeSession`、`Session.run` 以及审批回调。轮次流式事件、steer、宿主工具、钩子、WebSocket 连接和 Python SDK 将在后续阶段提供。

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

编译后的 JavaScript 和 `.d.ts` 类型声明输出到 `sdk/typescript/dist/`。测试运行在 `dist-test/` 的编译产物上，并使用本仓库的 debug 二进制（`MARE_BIN` 或 `target/debug/mare`）与脚本化的 `faux` 模型。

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

二进制查找顺序为 `mareBin`、`$MARE_BIN`、`PATH` 中的 `mare`。启动选项一一映射到现有 CLI 参数（`cwd` → `-C`、`model` → `--model`、`permission` → `--permission`、`approvalPolicy` → `--approval-policy`、`trust` → `--trust` / `--no-trust`、`persist: false` → `--no-session`、`set` → `--set k=v`，以及额外 `args`）。`home` 用于设置 `MARE_HOME`。传入 `env` 时会**替换**子进程环境，而不是继承父进程环境。

使用 `Mare.fromTransport(transport, options)` 可以在实现 `{ send, onMessage, onClose, close }` 的任意自定义传输上运行相同的握手和 JSON-RPC 对端逻辑。

## 会话与 `run()`

- `mare.startSession({ cwd?, name?, requestId?, onApproval? })` 携带 `request_id`（默认 UUID）调用 `session.create`，并在收到响应时同步注册 `Session`。
- `mare.resumeSession(sessionId, { onApproval? })` 调用 `session.load`。找不到会话 ID 时直接报错，绝不会回退为创建新会话。
- `session.run(input, { outputSchema?, parse?, signal?, requestId?, effort? })` 以 `when_busy: "reject"` 和 `request_id` 发送 `agent.prompt`，然后调用 `agent.wait`：
  - **结构化输出：** 传入 `outputSchema` 时，由 mare 在服务端校验最终输出。`run()` 原样返回 `wait` 的结果（含 `structured`）。传入 `parse` 时，仅在轮次完成且 `structured !== undefined` 时调用，并将返回值放在 `result.parsed` 中。SDK 不会修复无效输出，失败轮次原样返回且不调用 `parse`。
  - **会话繁忙：** `when_busy: "reject"` 会将繁忙状态映射为 `BusyError`（待当前轮次结束后可重试）。如需排队发送，请使用 `mare.call("agent.prompt", { session_id, input, when_busy: "queue" })`。
  - **取消：** 开始前触发 `signal` 会直接抛出 `AbortError` 而不会发送 `agent.prompt`；轮次进行中触发时会发送对应 `turn_id` 的 `agent.cancel` 并以 `AbortError` 拒绝。

## 事件订阅

在 mare 中，`events.subscribe` 是连接级状态：任何一次显式的单会话 `events.subscribe` 都会将整条连接收窄到显式订阅的会话集合，并丢弃其他会话的 `scope: "all"` 订阅。

为了避免调用方静默切断其他会话的事件流，SDK 托管了 `events.subscribe`：

1. 在 `initialize` 之后，SDK 立即发送**唯一一次**仅实时的 `events.subscribe { scope: "all", include?, exclude? }`。可通过 `Mare.spawn` / `Mare.fromTransport` 的 `events: { include, exclude }` 选项设置过滤条件。
2. `session.create` 和 `session.load` 依赖 mare 的默认自动订阅（SDK 不会传 `subscribe: false`，也不会发送单会话订阅）。
3. `event` 通知按 `session_id` 路由到对应 `Session`。原始 `mare.on("event", ...)` 仍能看到连接上的全部事件，包括未通过 `startSession`/`resumeSession` 注册的会话事件。
4. `mare.call("events.subscribe", ...)` 已被保留，调用会在本地以 `UsageError` 拒绝。如需直接控制 `events.subscribe`，请直接使用自定义传输；这样做会替代 SDK 的路由。

## 审批回调

在 `Mare.spawn` / `Mare.fromTransport` 上传入 `onApproval` 安装客户端级处理器，也可以在 `startSession` / `resumeSession` 或 `session.onApproval(handler)` 上按会话覆盖。

- `approval.request` 优先路由到匹配 `session_id` 的会话处理器，否则回退到客户端处理器。
- 仅当安装了处理器时，SDK 才会声明 `capabilities.approvals: true`。没有处理器时，mare 不会发送 `approval.request`，并按拒绝处理。
- 如果初始 `capabilities.approvals` 为 `false`，随后添加会话处理器时会用全部四个布尔字段调用 `connection.set_capabilities`。
- 处理器抛出异常时，SDK 返回不含堆栈或环境变量的有界 JSON-RPC 错误；mare 会将错误、超时和断开视为 `deny`。
- 收到针对待处理审批的 `$/cancel_request` 时，SDK 会中止 `ctx.signal` 并丢弃之后到达的返回值。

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
- `UsageError`：SDK 用法错误，例如调用被保留的 `events.subscribe`。
- `AbortError`：调用方通过 `AbortSignal` 取消操作。

SDK 绝不自动重试。`agent.prompt` 和 `session.create` 始终携带 `request_id`（调用方传入或自动生成的 UUID）。不在提交前拒绝列表中的错误（见 `isRejectedBeforeCommit(code)`）以及 `TransportClosedError` 会附带 `requestId`。在同一宿主上重发时，请使用相同的 `requestId` 以便 mare 去重；如果重新启动了新的 stdio 进程（回执仅存在于进程内存中），重发前请先检查 `agent.list_messages` 或 `session.list`。

## 版本兼容性

SDK 使用协议版本 `3.3`（`PROTOCOL_VERSION`）。主版本不同时握手失败并抛出 `IncompatibleServerError`。次版本更旧的服务器会被接受；`mare.supports(method)` 读取 `initialize.result.capabilities.methods`，缺少方法时带类型包装方法会在发送前抛出 `UnsupportedError`。

## 关闭连接

`mare.close()` 是幂等的（并发调用共享同一个关闭 Promise），并实现了 `[Symbol.asyncDispose]`：

1. 发送 `shutdown`（受 `shutdownTimeoutMs` 限制，默认 1000 ms）。
2. 关闭 stdin，让 mare 正常退出。
3. 在 Unix 上发送 `SIGTERM`（受 `killTimeoutMs` 限制，默认 1000 ms）。
4. 若进程仍未退出，发送 `SIGKILL`（有界等待）。

`close()` 在子进程退出后才 resolve，已关闭的客户端会以 `TransportClosedError` 拒绝后续请求。

## 参见

- [RPC 指南](rpc.md) — 完整协议说明与零依赖 Python 最小客户端
- [RPC 参考](../reference/rpc.md) — 由 schema 生成的方法、回调、通知和错误码目录
- [`sdk/typescript/README.md`](../../../sdk/typescript/README.md) — 包快速上手（英文）
