# 远程执行环境

在保持 TUI、会话日志、凭据和模型请求都在本机的同时，将文件读取和 shell 命令放到远程开发机、容器或自定义启动器中执行。

内置的 `environments` 插件管理远程环境声明、会话绑定、后台连接和 `/env` 命令。远程目标通过标准输入/输出运行同一个 `mare` 二进制的 `mare exec-server --stdio`；不会打开监听端口，也不会在目标上加载配置、插件、凭据或会话。

## 前置要求与目标端安装

mare 不会自动安装执行器。连接前请先在目标机器（或容器镜像）上安装 `mare`。

默认情况下，`ssh` 和 `docker` 声明会在目标端查找 `~/.local/bin/mare`。如果二进制在其他位置，请在声明中设置 `bin`。当执行器无法启动（启动器退出码 `126` 或 `127`）时，mare 会报告 `ENV_EXECUTOR_MISSING` 并提示所配置的 `bin` 路径。

远程目标必须是 POSIX（`linux` 或 `macos`）。本机（控制端）可以是任意操作系统。

## 配置

环境声明只能放在**用户级**配置（`~/.config/mare/init.lua`）中，或由受信任的插件通过 `ctx.environments:declare` 注册。项目配置（`.mare/init.lua`）不能声明、覆盖或选择环境。

```lua
-- ~/.config/mare/init.lua
mare.plugin("environments", {
  default = nil,                -- 未传 --env 时用于新 TUI 和无界面会话的环境 id
  connect_timeout_ms = 30000,   -- 握手超时（毫秒）
  list = {
    ["dev-box"] = {
      ssh = "dev-box",
      cwd = "/home/me/project",
      -- bin = "~/.local/bin/mare",
    },
    ["app"] = {
      docker = "myapp-dev",
      -- docker_context = "remote-ctx",
      cwd = "/workspace",
    },
    ["sbx"] = {
      command = { "sandbox-cli", "exec", "i-123", "--" },
      args = {},
      env = { SANDBOX_TOKEN = "..." }, -- 敏感字段；仅传给启动器进程
      cwd = "/work",
      sandbox = "inherit", -- 或 "none"
    },
  },
})
```

### 声明字段

| 字段 | 说明 |
| --- | --- |
| `ssh` | SSH 主机别名或目标地址。不能以 `-` 开头。 |
| `docker` | 容器名称或 ID。不能以 `-` 开头。 |
| `docker_context` | 可选的 Docker context（`docker --context <ctx>`）。不能以 `-` 开头。 |
| `command` | 启动器可执行文件字符串或 argv 数组。除非 `args` / `command` 中已包含 `exec-server`，否则会自动追加 `<bin> exec-server --stdio`。 |
| `args` | 追加在 `command` 之后的额外参数。 |
| `cwd` | 必填：目标端上的绝对 POSIX 起始目录。 |
| `bin` | 目标端 `mare` 的路径（默认 `~/.local/bin/mare`）。开头的 `~/` 会保留供远程 shell 展开。 |
| `env` | 仅传给启动器进程的额外环境变量（标记为敏感）。控制端环境会先被清理（保留 `PATH`、`SSH_AUTH_SOCK` 等基础变量，丢弃本机的 `*_API_KEY` 等密钥）。 |
| `sandbox` | `"inherit"`（默认）或 `"none"`。会写入声明指纹。详见下方[权限与沙箱](#权限与沙箱)。 |

环境 ID 必须匹配 `[a-z0-9][a-z0-9-]*`（1–64 个字符）。`local` 和 `default` 为保留名称。

### SSH 主机密钥行为

对于 `ssh` 声明，mare 会调用：

```text
ssh -T -o BatchMode=yes -o ConnectTimeout=10 -o ServerAliveInterval=15 -o ServerAliveCountMax=3 -o StrictHostKeyChecking=accept-new <host> '<bin> exec-server --stdio'
```

- `BatchMode=yes` 会禁用交互式密码输入（请使用 SSH 密钥或 agent）。
- `StrictHostKeyChecking=accept-new` 在首次连接时记录主机密钥，若密钥之后发生变化则连接失败。
- 由于命令行 `-o` 会覆盖 `~/.ssh/config`，如需更严格的校验（`StrictHostKeyChecking=yes`），请预先写入 `known_hosts`，并改用 `command` 声明传入自己的 `ssh` 参数：

```lua
["strict-box"] = {
  command = {
    "ssh", "-T",
    "-o", "BatchMode=yes",
    "-o", "StrictHostKeyChecking=yes",
    "dev-box",
  },
  cwd = "/home/me/project",
}
```

## 绑定会话（`--env`、`--env-cwd`、`/env`）

启动时：

```sh
mare --env dev-box
mare --env dev-box --env-cwd /home/me/other-repo
mare -p --env dev-box "inspect README.md"
```

- `--env <id>` 将新会话绑定到已声明的远程环境（传 `--env local` 可覆盖 `default`）。
- `--env-cwd <path>` 覆盖该会话的起始目录（必须是绝对 POSIX 路径，且必须与 `--env` 配合使用）。
- 恢复会话会自动恢复其记录的绑定。`/new` 保留当前绑定，`/fork` 会复制该绑定。
- 恢复已有消息或已绑定的会话时，如果传入不同 ID 的 `--env` 会被拒绝。

在会话内：

- `/env` 或 `/env list` 显示已配置的环境、类型、工作目录、连接状态和执行器版本（当前绑定以 `*` 标记）。
- `/env status` 还会显示最近一次连接错误（如有）。
- `/env use <id> [cwd]` 在会话首轮对话之前切换环境（`/env use local` 切回本机）。首轮之后拒绝切换。若会话已经通过 `--add-dir` / `/add-dir` 添加了本机额外目录，也拒绝切换到远程环境。
- `/env reconnect` 关闭当前执行器句柄并用同一声明指纹重新建立连接（新的连接 epoch）。

### 哪些会话会绑定

`plugins.environments.default` 仅对来源为 `tui` 或 `headless` 的会话生效。

- `mare acp` 会话始终保持在本机，忽略 `default`。对 `mare acp` 传入 `--env` 会被拒绝（`--env cannot be used with mare acp: ACP sessions run in the editor's environment`）。
- RPC 与 Web 会话在 v1 中始终保持在本机，忽略 `default`。
- 在远程绑定会话中启动的子代理会继承父会话的绑定，并共享同一个执行器进程（前提是声明指纹一致）。

## 哪些在目标端运行、哪些留在本机

| 界面 / 能力 | 在远程绑定会话中 |
| --- | --- |
| `read`、`ls` | 通过 `Target.fs` 在目标端运行。 |
| `bash`（仅前台） | 通过 `Target.proc.run` 在目标端运行，暂无远程沙箱。`run_in_background`、`stdin`、`tty`、超时转后台和持久 shell 会以 `ENV_UNSUPPORTED` 拒绝。 |
| `!cmd` / `!!cmd` | 通过 `Target.proc.run` 在目标端运行，仍免审批（因为由用户亲手输入）。 |
| `write`、`edit`、`apply_patch` | 在目标端运行，暂无远程沙箱。修改前须先读取文件，写入时在目标端一步替换整个文件。会话绑定在同一环境时，`/rewind` 可以恢复远程文件；无法恢复的文件会报告出来，不会改动本机文件。 |
| 本机工具（`job_*`、`powershell`，以及声明了 `access`/`command_tool` 或 `target = "local"` 的工具） | 从模型的工具列表中隐藏。强制调用会以 `ENV_UNSUPPORTED` 失败，不会触碰本机。 |
| Web、MCP、hooks | 留在本机。 |
| `@path` 附件 | 通过 `Target.fs` 在目标端解析并读取（支持文件、目录和 `:line` / `:start-end` 行范围）。仅存在于本机的路径会提示在目标端未找到，绝不会从本机附加。图片及其他二进制文件会跳过并提示改用 `read`。粘贴的图片不受影响。附加内容和跳过说明都会带 `<env>:<path>` 标记。 |
| `@` 补全 | 绑定远程时关闭（仅提示一次）。执行 `/env local` 后恢复。 |
| 用户级 `AGENTS.md`（配置目录） | 保留。 |
| 本地项目 `AGENTS.md` / `CLAUDE.md`（启动目录及 `read` 时追加的子目录指令） | 绑定远程时丢弃。执行 `/env local` 后恢复。 |
| 本地技能（系统提示、`$name`、`/skills`、`/skill:*`） | 绑定远程时丢弃（目标感知的 `read` 无法读取本机路径）。执行 `/env local` 后恢复。 |
| 本地项目配置、`.mare/plugins`、信任状态 | 不变；在确定绑定前从启动目录加载。如需避免无关项目配置，请从中性目录或匹配的本地检出启动。 |
| `--add-dir` / `/add-dir` | 被拒绝（`额外目录属于本机；在 <id> 上不可用`）。同时传入 `--add-dir` 与 `--env` 会阻止启动；`/env use <id>` 也会拒绝已添加本机额外目录的会话。 |
| 会话存储、`-c`、选择器范围 | 仍保存在本机并按本机启动目录索引。`/resume` 选择器会为已绑定会话添加 `<env>:<cwd>` 标签（并在预览中显示 `env`）；没有绑定记录的会话外观保持不变。 |
| `ctx.fs`（Web 文件视图） | 留在本机。 |

## 断线与失败语义

会话绑定或恢复时会在后台建立连接，不会阻塞启动。首次目标感知工具调用（或 `@path` 附件）会等待连接完成，上限受 `connect_timeout_ms` 控制（`@path` 另有单条消息的有界等待）。

mare **绝不会**回退到本机执行远程调用：

| 错误码 | 含义 |
| --- | --- |
| `ENV_OFFLINE` | 启动器或握手失败，或等待超时。调用未执行。 |
| `ENV_EXECUTOR_MISSING` | 启动器以 `126` 或 `127` 退出。请在目标端安装 `mare` 或检查 `bin`。 |
| `ENV_EXECUTOR_VERSION` | 本机与远程 `mare` 的协议主版本不一致。 |
| `ENV_LOST` | 调用执行期间连接断开，结果未知；重试前请先检查目标端状态。mare 不会自动重试。 |
| `ENV_CHANGED` | 审批与执行之间（或父子会话之间）声明指纹或绑定 `cwd` 发生了变化。同一声明的重连不会触发 `ENV_CHANGED`。 |
| `ENV_NOT_DECLARED` | 恢复的会话所绑定的环境 ID 已不在配置中。 |
| `ENV_UNSUPPORTED` | 该工具或选项暂不支持远程环境。 |

## 权限与沙箱

远程沙箱尚未实现。远程环境上的目标感知调用当前在无沙箱下运行（标记 `unconfined = true`、`environment = <id>`）：

- 在 `auto` 和 `read-only` 预设下，每次远程工具调用（包括 `read` 和 `ls`）都会请求审批，对话框会显示 `Environment: <id>`。
- 在 `full-access`（`--yolo`）下，远程工具调用直接运行（危险命令及显式 `prompt`/`forbidden` 规则除外）。
- 启动器进程本身在清理环境变量后在本机无沙箱运行。

### 使用 `env` 字段限定权限规则

`plugins.permissions.rules` 中的规则及已保存规则支持可选的 `env` 字段（见[权限与沙箱](permissions.md#规则)）：

- `env = "local"`：仅匹配本机调用。
- `env = "<id>"`：仅匹配发往该远程环境 ID 的调用。
- 省略 `env`：正常匹配本机调用。对于远程调用，省略 `env` 的 `allow` 规则**不会**匹配（本机的“允许并记住”不会自动放行远程命令），而 `prompt` 和 `forbidden` 规则仍会在所有环境保守生效。

在远程审批中选择“允许并记住”保存的规则会记录 `env = "<id>"`。

注意：由于远程调用目前无沙箱运行，带有 `decision = "allow"` 的 `path` 规则即使指定了 `env = "<id>"`，也不会让远程工具调用免询问放行（例如 `{ "path": "~/proj/**", "env": "dev-box", "decision": "allow" }` 仍会请求确认）；而带有 `env = "<id>"` 的 `tool` 规则或 `argv` 规则可以（例如 `{ "tool": "read", "env": "dev-box", "decision": "allow" }` 或 `{ "argv": ["git", "status"], "env": "dev-box", "decision": "allow" }`）。

## 当前限制

以下能力暂不可用：

- 远程后台任务（`run_in_background`、`stdin`、超时转后台、`job_*`）、远程 PTY 和持久远程 shell 会话。
- 远程操作系统沙箱（远程调用当前无沙箱，并在 `auto` 下询问）。
- 远程 `@` 补全。
- 远程项目指令（`AGENTS.md`）与远程技能。
- 远程 MCP 服务器、Web 工具或 hooks（三者仍留在本机）。
- 目标端 Web 文件视图（`ctx.fs`）。
- 单个会话同时挂载多个环境。
- Windows 远程目标（v1 仅支持 POSIX）。
- 交互式 SSH 密码提示（SSH 使用 `BatchMode=yes`）。
- 从远程目标加载 `.mare/init.lua`、插件、hooks 或 `.mcp.json`。
