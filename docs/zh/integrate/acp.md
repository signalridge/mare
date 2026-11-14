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
| `-e`、`--effort <EFFORT>` | 推理强度。 |
| `--tools <TOOLS>` | 只启用这些工具（逗号分隔）。 |
| `--append-system-prompt <TEXT>` | 在系统提示词后追加文本。 |
| `--set <KEY=VALUE>` | 覆盖一个配置值，例如 `--set permission=read-only`。 |
| `--no-plugins` | 跳过包、用户插件和项目插件。 |
| `--clean` | 不使用用户或项目配置、用户插件和包。 |

例如，固定使用某个模型的只读服务器：

```json
{ "command": "mare", "args": ["acp", "--model", "openai/gpt-6.1-terra", "--set", "permission=read-only"] }
```

会话标志（`-c`、`-r`、`--no-session`）和 `--permission` 不是 `mare acp` 的选项。请改用 `--set permission=...`；取值为 `read-only`、`auto` 和 `full-access`（见[权限](../use/permissions.md)）。

## 已实现的内容

服务器实现以下消息：

| 消息 | 类型 | 行为 |
|---|---|---|
| `initialize` | 请求 | 回显客户端的协议版本，且不声明任何可选的智能体能力。 |
| `session/new` | 请求 | 在客户端发送的 `cwd` 中启动一个新的 mare 会话并返回其 id。 |
| `session/prompt` | 请求 | 运行一轮，结束时返回停止原因。 |
| `session/cancel` | 通知 | 中止该会话正在运行的一轮。 |

每个 `session/new` 都会为给定的 `cwd` 创建单独的 mare 宿主，所以不同文件夹中的多个会话可以并行运行。项目信任按会话所在文件夹，根据已保存的决定来判定（见[权限](../use/permissions.md)）。ACP 无法提示，所以只有已记录的决定（或 `MARE_TRUST_DEFAULT`）才算数，`--approve` 和 `--no-approve` 不适用。在文件夹受信任之前，它的项目插件、技能和提示词都不会加载。在该文件夹中运行一次 `mare trust` 即可记录决定。

### 提示词

提示词中的文本块和嵌入的文本资源用空行连接，并作为用户消息发送。其他类型的块（例如图片）会被忽略。

一轮以下列停止原因之一结束：

| 停止原因 | 时机 |
|---|---|
| `end_turn` | 这一轮已完成。 |
| `cancelled` | 被 `session/cancel` 中止。 |
| `max_tokens` | 最后一条助手消息因长度而停止。 |

provider 错误、持久化失败或未知的会话 id 会作为 JSON-RPC 内部错误返回，绝不会作为成功的 `end_turn`。

### 流式更新

一轮运行期间，mare 发送 `session/update` 通知：

| ACP 更新 | 来源 |
|---|---|
| `agent_message_chunk` | 助手文本的增量。 |
| `agent_thought_chunk` | 推理的增量。 |
| `tool_call` | 工具调用开始。`status` 为 `in_progress`，`title` 是工具名称加上它的 `path` 或 `command` 参数，`rawInput` 是参数。 |
| `tool_call_update` | 工具调用结束。`status` 为 `completed` 或 `failed`，内容是工具的文本输出。 |

工具调用的 `kind`：`read` 工具为 `read`，`write`、`edit` 和 `apply_patch` 为 `edit`，`bash` 为 `execute`，其他所有工具（包括 MCP 工具）为 `other`。

## 局限

- **编辑器中没有权限提示。** mare 不发送 `session/request_permission` 或任何其他客户端请求。审批无法在编辑器中显示，所以请在注册服务器时用 `--set permission=...` 选择权限预设。
- **没有会话模式。** 服务器不声明 ACP 会话模式，也不实现 `session/set_mode`。mare 的权限预设由上述选项在服务器进程范围内固定。
- **没有 `session/load`。** 服务器不声明 `loadSession`，所以编辑器无法通过 ACP 重新打开较早的对话。会话仍由 session 插件保存，并可以从终端恢复（见[会话](../use/sessions.md)）。
- **仅支持文本提示词。** 服务器不声明图片或音频提示词能力，并且忽略客户端在 `session/new` 中发送的 `mcpServers` 列表。MCP 服务器来自 mare 自己的配置（见 [MCP](../use/mcp.md)）。
- **没有客户端的文件或终端方法。** mare 自己读写文件并运行命令。它不会调用编辑器的 `fs/*` 或 `terminal/*` 方法。
- **没有认证步骤。** `initialize` 不返回认证方式。

如果需要带审批、宿主工具和完整会话 API 的程序化控制，请使用 [RPC](rpc.md) 接口。
