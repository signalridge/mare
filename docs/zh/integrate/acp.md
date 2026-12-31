# ACP 服务器

`mare acp` 通过 stdio 把 mare 作为 Agent Client Protocol 服务器运行，这样支持 ACP 的编辑器就可以启动它，并在面板中与它对话。本页说明如何注册 mare、服务器实现了什么，以及它在哪些地方没有覆盖完整协议。

## 在编辑器中注册 mare

ACP 客户端把智能体作为子进程启动，并通过它的标准输入和标准输出以 JSON-RPC 通信。每个客户端都需要同样的两样东西：一个命令及其参数：

```json
{
  "command": "mare",
  "args": ["acp"]
}
```

这段配置放在哪里取决于编辑器。找到它用于自定义或外部 ACP 智能体的设置，把 `mare` 填为命令，把 `acp` 填为参数。请确保 `mare` 在编辑器能看到的 `PATH` 中；如果不在，请给出完整路径。

`mare acp` 在标准输入上等待协议消息，在收到之前不会打印任何内容。`mare acp --help` 列出它的选项。

## 选项

`mare acp` 接受启动选项的一个子集。把它们加到 `args` 中：

| 选项 | 效果 |
|---|---|
| `-m`、`--model <MODEL>` | 模型，例如 `openai/gpt-6.1-terra`。 |
| `--agent <NAME>` | 为初始会话使用指定的已注册智能体类型。 |
| `-e`、`--effort <EFFORT>` | 推理强度。 |
| `--tools <TOOLS>` | 只启用这些工具（逗号分隔）。 |
| `--exclude-tools <TOOLS>` | 排除这些工具（可重复或逗号分隔，支持 `*`）。 |
| `--append-system-prompt <TEXT>` | 在系统提示词后追加文本。 |
| `--name <NAME>` | 为会话命名。 |
| `--set <KEY=VALUE>` | 覆盖一个配置值，例如 `--set plugins.permissions.preset=read-only`。 |
| `--strict-config` | 出现配置警告时拒绝启动。 |
| `--trust`、`--no-trust` | 为本次运行覆盖已保存的项目信任决定（不落盘）。 |
| `--approve-mcps` | 无需询问即可批准项目及 `$MARE_MCP_CONFIG` 中的 MCP 服务器。 |
| `--login` | 在终端中运行 provider 登录流程并退出（供 ACP 客户端的终端登录调用）。 |
| `--clean` | 不使用用户或项目配置、用户插件和包。 |
| `--startuptime <FILE>` | 将启动耗时记录写入文件。 |
| `-C`、`--cwd <CWD>` | 默认工作目录。 |

例如，固定使用某个模型的只读服务器：

```json
{ "command": "mare", "args": ["acp", "--model", "openai/gpt-6.1-terra", "--set", "plugins.permissions.preset=read-only"] }
```

会话标志（`-c`、`-r`、`--no-session`）和 `--permission` 不是 `mare acp` 的选项。`--set plugins.permissions.preset=...` 设置受信任文件夹的初始模式；会话中请用编辑器的模式选择器切换（见[权限模式](#权限模式)）。

## 已实现的内容

服务器实现以下消息：

| 消息 | 类型 | 行为 |
|---|---|---|
| `initialize` | 请求 | 返回客户端请求版本与服务端 `ProtocolVersion::LATEST` 中的较低值；声明 HTTP MCP、图片、音频和嵌入上下文提示词、`loadSession`，以及会话列表、恢复、关闭、删除和分叉能力。 |
| `authenticate` | 请求 | 客户端声明终端认证能力时，`initialize` 会返回终端登录方式（`mare-login`）；`authenticate` 本身始终返回空成功响应。 |
| `session/new` | 请求 | 在客户端发送的 `cwd` 中启动一个新的 mare 会话并返回其 id。 |
| `session/load` | 请求 | 在原来的 `cwd` 中重新打开已保存且未活动的会话，并在返回前通过 `session/update` 回放历史：回放当前分支，包括压缩之前的对话。 |
| `session/resume` | 请求 | 在原来的 `cwd` 中重新打开已保存且未活动的会话。 |
| `session/fork` | 请求 | 以源会话的历史在其 `cwd` 中启动一个新会话并返回新 id；源会话可以是当前服务端中的活动会话，也可以是已保存且未活动的会话。源会话保持不变。不会回放历史；要查看历史，先关闭分叉再调用 `session/load`。该方法在 ACP 中仍标记为不稳定。 |
| `session/list` | 请求 | 列出已保存且未活动的会话，可按 `cwd` 筛选。 |
| `session/close` | 请求 | 关闭活动会话。 |
| `session/delete` | 请求 | 永久删除 `session/list` 中列出的已保存且未活动的会话，连同其子代理会话。当前服务端中的活动会话会被当作忙碌而拒绝，需先关闭。 |
| `session/set_config_option` | 请求 | 更改会话的模型、推理强度或权限模式。 |
| `session/set_mode` | 请求 | 更改会话的权限模式；与 `session/set_config_option` 的 `mode` 是同一个操作。 |
| `session/prompt` | 请求 | 运行一轮，结束时返回停止原因。会话正在压缩时发送的提示会等压缩结束后执行。 |
| `session/cancel` | 通知 | 中止该会话正在运行的一轮。 |
| `session/request_permission` | 服务器发出的请求 | 请客户端批准工具或网络操作。选项包括 `allow-once`、`reject-once`，以及仅在提供时可选的 `allow-always`。 |

每个 `session/new` 都会为给定的 `cwd` 创建单独的 mare 宿主，所以不同文件夹中的多个会话可以并行运行。项目信任按各会话工作区判定：ACP 会优先尊重显式传入的 `--trust` 和 `--no-trust`，其次再读取 `trust.json` 中保存的决定或 `MARE_TRUST_DEFAULT`（见[权限](../use/permissions.md)）。ACP 从不交互式询问项目信任。在文件夹受信任之前，它的项目插件、技能和提示词都不会加载。可以在该文件夹运行一次 `mare trust` 记录决定，或显式传入 `--trust` / `--no-trust`。

`session/new`、`session/load`、`session/resume` 或 `session/fork` 中提供的 `mcpServers` 接受 HTTP(S) 和 stdio 传输；stdio 命令必须使用绝对路径。不支持 SSE 传输。mare 自身的 MCP 配置见 [MCP](../use/mcp.md)。

### 权限模式

`session/new`、`session/load`、`session/resume` 和 `session/fork` 把[权限预设](../use/permissions.md)作为 ACP 会话模式（`modes`）返回，同时也作为 `configOptions` 中的 `mode` 项返回：先是 `read-only`、`auto`、`full-access`，然后是你自己添加的预设。编辑器会在模式选择器中显示它们。当前状态不是预设时也会列出，名称为 `custom` 或 `off`。

- 在受信任的文件夹中，选择模式会立即切换。这次选择就是你的确认，`full-access` 也一样，mare 不会再问一次。
- 在不受信任的文件夹中，只提供不超过 `untrusted_preset`（默认为 `read-only`）的预设，外加当前模式；其他模式会被拒绝。要解锁其余模式，请在该文件夹中运行 `mare trust`，然后打开新会话。

与 TUI 中一样，切换会清除本会话中给出的批准；选择当前已生效的模式则不会改变任何东西。模式随会话保存。`/permission` 和 `/yolo` 在 ACP 中不可用。

### 从编辑器登录

当客户端声明 `clientCapabilities.auth.terminal` 时，`initialize` 返回一个终端认证方式（`mare-login`），参数为 `args: ["--login"]`。如果客户端发送的是旧版 `_meta["terminal-auth"]: true`，该方式还会附带 `_meta["terminal-auth"]`，指向当前运行的 `mare` 可执行文件、参数 `args: ["login"]`（若设置了 `MARE_HOME` 也会放入 `env`）。两者均未声明时，`authMethods` 为空，`-32000` 错误仍会给出需要运行的命令。

`mare acp --login` 运行与 `mare login` 相同的登录流程，并以 `mare login` 的退出码退出（不会向标准输出写任何 ACP 消息）。当默认模型的 provider 支持登录时直接选中它，否则在终端里打开选择器；在没有 TTY 且没有默认模型时以 `2` 退出。对于 OAuth 和设备码 provider，完成登录后退出码为 `0`。

对于只接受 API 密钥的 provider，`mare login` 不会在终端里读取输入的密钥。`-32000` 错误文本和 `mare acp --login`（当该 provider 是默认模型时不显示选择器，以 `2` 退出）都会打印确切的命令：

```sh
printenv <VAR> | mare login <provider> --with-api-key
```

在 shell 中运行该命令会把密钥写入 `auth.json`，运行中的智能体服务器每次检查都会重新读取它，无需重启。若改为设置环境变量 `<VAR>`，则必须重启智能体服务器，因为它的环境变量在启动时已固定。

### 提示词

提示词按原有顺序接受文本块、嵌入的文本资源（保留非空 URI）、资源链接、图片和音频块。音频和视频块（不超过 8 MiB）在 ACP 中仅检查声明类型和编码长度上限，随后在共享的 agent 准入逻辑中校验并规范化（base64、非空、MIME 别名和容器签名）并存入会话 spill（不在 JSONL 中保存原始 base64）；不支持的类型或无效负载会在回合开始前返回 Invalid params。MIME 类型为 `image/png`、`image/jpeg`、`image/gif` 或 `image/webp` 的嵌入二进制 blob 会作为图片处理，`audio/*` 或 `video/*` blob 按相同的媒体规则校验；其他嵌入二进制资源会被拒绝。资源链接以文本表示，相邻文本用空行连接。

如果会话当前模型未声明支持图片输入，包含图片块的提示词会以参数无效错误被拒绝。模型按会话选择且可以更改，且 mare 在初始化时尚无会话宿主，无法按单个模型决定该标志，因此 `initialize` 为连接声明图片支持，并在每次包含图片的提示中检查当前模型。

一轮以下列停止原因之一结束：

| 停止原因 | 时机 |
|---|---|
| `end_turn` | 这一轮已完成。 |
| `cancelled` | 被 `session/cancel` 中止。 |
| `max_tokens` | 最后一条助手消息因长度而停止。 |
| `max_turn_requests` | 达到 `agent.max_turns` 上限。 |
| `refusal` | provider 拒绝或过滤了回复。 |

provider 错误和持久化失败会作为 JSON-RPC 内部错误返回，绝不会作为成功的 `end_turn`。例外是 provider 凭据缺失或被拒绝，此时返回 `-32000`（Authentication required），原因在 `error.data` 中：`session/prompt` 会返回它；当会话的模型没有凭据，或没有配置模型且没有任何 provider 已登录时，`session/new`、`session/load`、`session/resume` 和 `session/fork` 也会返回它。未知的会话 id 会返回 JSON-RPC 错误 `-32002`（Resource not found）。对当前服务端已激活或被其他 mare 进程锁定的会话调用 `session/load`、`session/resume` 或 `session/delete` 时，会返回 JSON-RPC 错误 `-32602`（`Invalid params`），并在 `error.data` 中附带结构化字段：`{ "code": "session_busy", "reason": "already_loaded" | "locked", "busy": true, "sessionId": "<id>", "message": "<detail>" }`。

### 流式更新

一轮运行期间，mare 发送 `session/update` 通知：

| ACP 更新 | 来源 |
|---|---|
| `agent_message_chunk` | 助手文本的增量。 |
| `agent_thought_chunk` | 推理的增量。 |
| `tool_call` | 工具调用开始。`status` 为 `in_progress`，`title` 是工具名称加上它的 `path` 或 `command` 参数，`rawInput` 是参数。 |
| `tool_call_update` | 工具调用结束。`status` 为 `completed` 或 `failed`，内容包含工具的文本和图片输出。 |
| `usage_update` | 收到含 `last_context` 和正 `context_window` 的 `usage/changed` 时发送，包含 `used` 和 `size`。 |
| `current_mode_update` | 会话的权限模式发生变化时发送（无论由编辑器还是插件更改），携带 `currentModeId`。 |
| `config_option_update` | 会话内模型、推理强度或权限模式发生变化时发送，携带最新的 `configOptions`。 |
| `session_info_update` | 会话被重命名时发送（例如 `/name` 或标题插件），携带新的 `title`；名称为空时发送 `title: null`。 |

工具调用的 `kind` 由内核工具元数据推导（声明 `command_tool` 时为 `execute`，按 `side_effect` 映射为 `read` / `edit`，其余情况及历史回放缺少元数据时为 `other`）。

## 局限

- **额外目录校验。** `session/new` 支持 `additionalDirectories`（`cwd` 之外实际存在的物理目录，在恢复会话时重新校验）；`session/load` 和 `session/resume` 接受已记录且通过重新校验的 `additionalDirectories`，对未记录或失效的目录返回 `Invalid params`。
- **不支持任意二进制提示词。** 非媒体类嵌入二进制资源会被拒绝（`image/png`、`image/jpeg`、`image/gif`、`image/webp` 的 blob 会作为图片接受；不超过 8 MiB 的 `audio/*` 和 `video/*` 块/blob 在当前模型与 wire 支持时接受）。
- **没有客户端的文件或终端方法。** mare 自己读写文件并运行命令。它不会调用编辑器的 `fs/*` 或 `terminal/*` 方法。

如果需要带审批、宿主工具和完整会话 API 的程序化控制，请使用 [RPC](rpc.md) 接口。
