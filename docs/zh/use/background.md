# 可分离的会话

普通的交互式会话属于启动它的终端：关闭窗口或 SSH 连接断开，会话就随之结束。可分离的会话运行在自己的进程里，并有自己的终端。你的终端消失后，会话继续运行，之后可以在另一个终端里重新显示它。此功能在 Linux 和 macOS 上可用。

## 启动

```sh
mare --set detachable=true
MARE_DETACHABLE=1 mare
```

会话在读取 `init.lua` 之前就已启动，所以不能在那里设置这个选项。要让每个交互式会话都可分离，请在 shell 配置文件中导出 `MARE_DETACHABLE=1`。没有 TUI 的运行方式（`mare -p`、`--rpc`、`--acp`、`TERM=dumb`、输入或输出经过管道）会忽略这个选项。

## 在后台启动

```sh
mare --bg
mare --bg "重构解析器"
mare --bg -- -prompt-starting-with-a-dash
```

`mare --bg [PROMPT]` 隐含 `detachable`，会在不接入终端的情况下启动会话，在 stdout 第一行打印会话名称，第二行打印 `mare bg attach <name>`，并以 `0` 退出。即使 stdin 或 stdout 是管道也能使用（stdin 不会被当作提示词读取）。

因为后台会话启动时没有人看着终端，`mare --bg` 会在启动子进程之前解析目录信任（不加载 `init.lua`）。如果该目录的信任尚未决定，它会以 `2` 退出，不启动 worker，也不写入 `trust.json`，并提示使用 `mare trust`、在该目录运行一次 `mare`，或传入 `--trust` / `--no-trust`。已保存为“不信任”的目录会像 TUI 中一样以不信任状态启动。

如果 worker 在接管自己的终端前失败，会打印其 stderr 并以 `1` 退出。如果它在此之后、首次接入前退出，最多 1 MiB 的屏幕输出会写入 `<state>/log/bg-<pid>.out`（权限 `0600`；最多保留最新的 10 个文件），`mare --bg` 会打印该文件路径并以 `1` 退出。在 `mare --bg` 等待期间按 `Ctrl+C` 只会退出启动器，worker 仍会在后台继续启动；可用 `mare bg list` 查看或用 `mare bg stop` 停止。

`--bg` 不能与 `-p`/`--print`、`--json`、`--mode`、`--rpc`、`--stream-deltas`、`--output-schema`、`--timeout`、`--web`、`--web-listen`、`--no-web-ui`、`--profile-startup`、子命令或不带值的 `--resume` 选择器同时使用。如果启动 shell 的 `TERM=dumb`，worker 会在自己的终端上使用 `TERM=xterm-256color` 启动，以便之后正常接入。在 Windows 上会以 `2` 退出，并输出与 `mare bg` 相同的未支持提示。

## 离开与返回

关闭终端、连接断开，按 `Ctrl+Z`，或输入 `/detach`（在可分离会话中，`Ctrl+Z` 默认绑定到 `detach` 动作；任何绑定到 `suspend` 的键在这里也会释放终端，而不是停止进程）。只要终端还在，就会显示返回的方法：

```text
Detached. Reattach: mare bg attach myproject-a1b2
```

每个可分离会话都有一个名称：如果设置了 `peer.name` 就使用它，否则使用 `<目录名>-<4 位十六进制>`（与 peer 注册表一致）。如果首次启动的 relay 在名称确定前就已分离，它会打印 pid；之后的接入会打印名称。

`mare bg attach [TARGET]` 在当前终端中显示该会话，包括它的对话记录和它正在等待的内容。`TARGET` 可以是会话的 pid、名称、会话 id 或唯一的会话 id 前缀。省略 `TARGET` 时，会自动接入当前目录中唯一处于分离状态的会话；否则打印会话列表并以 `2` 退出。

在 shell 中，`mare -c` 和 `mare -r <id|prefix|name>` 也会在加载 `init.lua` 之前自动接入（即使在未信任目录中也不会运行任何新代码）：

- 当当前目录（或 `-C <dir>`）恰好只有一个处于分离状态的 worker，且它持有该目录最新保存的 TUI 会话（或索引中尚无已保存会话）时，`mare -c` 会直接接入。如果该目录有多个分离的 worker，mare 会列出它们的名称与 pid 并跳过自动接入。
- 当 `mare -r <id|prefix|name>` 按会话 id、名称或唯一前缀匹配到单个运行中的 worker 时，会直接接入（如果已有另一个终端接入，则会接管）。
- 当 stdin/stdout 不是终端，或设置了 `TERM=dumb`、`-p`/`--json`/`--mode`/`--rpc`/`--bg`/`--fork-session`/`-c --all`、`-r -N`、文件路径、提示词参数，或运行中会话无法接管的选项（`--model`、除 `detachable` 外的 `--set`、`--effort`、`--agent`、`--tools`、`--exclude-tools`、`--add-dir`、`--append-system-prompt`、`--session-id`、`--name`、`--max-turns`、`--permission`、`--approval-policy`、`--yolo`、`--strict-config`、`--trust`、`--no-trust`、`--approve-mcps`、`--clean`、`--no-alt-screen`、`--startuptime`、`--profile-startup`，或 `-r` 时指向其他目录的 `-C`）时，会跳过自动接入。若存在匹配的 worker，mare 会明确指出哪些选项或提示词未应用，并继续正常启动。

在 TUI 内，`/resume` 会将处于分离状态的可分离 worker 标记为 `后台`；已接入另一个终端的可分离 worker 仍标记为 `已在 <name> 中打开`。选择此类会话时，锁提示会给出可在 shell 中直接执行的 `mare bg attach` 命令（分离时提示正在后台运行，已接入时提示已在另一个终端打开并可用该命令接管），同时仍只提供只读查看或分叉（不提供嵌套接入）。peer 注册表（`mare.peers.list()`）为这些 worker 提供 `session_id` 与 `detachable = { attached = bool }` 字段；attach 套接字路径绝不会写入注册表。

新的接入会接管已连接的终端：先前的 relay 会恢复它的终端，打印 `Detached: attached from another terminal` 和重新接入命令，并以 `0` 退出。会话仍不能在自己内部接入自己。

## 列出与停止会话

```sh
mare bg                 # 等同于 mare bg list
mare bg list [--json]   # 列出运行中的可分离会话（NAME、PID、STATUS、ATTACHED、CWD、SESSION）
mare bg stop <TARGET>   # 通过套接字请求会话优雅退出
```

查询由 Lua 线程之外维护的快照直接应答，因此在 Lua 繁忙时 `mare bg list` 和 `mare bg attach` 仍可响应。列出会清理进程已退出的残留套接字。`mare bg stop` 从不按 pid 发送信号；它通过套接字发送停止请求，并最多等待 30 秒让会话退出，超时会打印 pid。

| 命令 | 退出码 | 含义 |
|---|---|---|
| `mare --bg` | `0` | 已在后台启动；stdout 打印名称和 `mare bg attach <name>`。 |
| `mare --bg` | `1` | 启动失败（stderr 给出原因，或打印 `<state>/log/bg-<pid>.out` 路径）。 |
| `mare --bg` | `2` | 参数无效、目录信任未决，或运行在 Windows 上。 |
| `mare bg attach` | 会话自己的退出码 | 接入期间会话结束了。 |
| `mare bg attach` | `0` | 你离开了，或被另一个终端接管；会话继续运行。 |
| `mare bg attach` | `1` | 连接丢失、会话意外结束，或会话拒绝了接入。 |
| `mare bg attach` | `2` | 没有匹配的会话、目标有歧义、当前目录没有唯一的分离会话、试图接入自己，或当前不是可用的终端。 |
| `mare bg` / `mare bg list` | `0` | 已列出运行中的可分离会话。 |
| `mare bg stop` | `0` | 会话已正常退出。 |
| `mare bg stop` | `1` | 超过 30 秒未停止、连接丢失或被拒绝。 |
| `mare bg stop` | `2` | 没有匹配的会话，或目标有歧义。 |

## 哪些内容会继续运行

进程所做的一切：当前回合、工具命令、后台任务和子代理。权限确认之类的提问会一直保留，直到你回来作答。还有工作在运行时退出可分离会话（`Ctrl+D`、`/quit`），会询问是留在后台继续运行、停止工作并退出，还是留在会话中。没有工作在运行时，会话照常结束。

从输入框启动的 `$EDITOR` 也会继续运行，重新接入后终端仍归它使用。

通过 `--web`、`webserver.enabled = true` 或 `/web on` 启动的只读 [Web 监听](web.md)运行在会话进程内，终端分离期间会继续保持运行。

## 从另一个终端或 SSH 会话重新接入

接入时，relay 会向会话发送一组白名单内的终端识别环境变量：

- `TERM`、`COLORTERM`、`TERM_PROGRAM`、`TERM_PROGRAM_VERSION`、`KITTY_WINDOW_ID`、`WEZTERM_PANE`、`ALACRITTY_WINDOW_ID`、`VTE_VERSION`、`MARE_COLOR`、`NO_COLOR`、`MARE_NERD_FONT`、`MARE_WIDTH_METHOD`、`MARE_NO_TERM_PROBE`、`MARE_NO_OSC11`
- 复用器标记：`TMUX`、`TMUX_PANE`、`STY`、`ZELLIJ`
- 其他终端标记：`GHOSTTY_RESOURCES_DIR`、`WEZTERM_EXECUTABLE`、`ALACRITTY_SOCKET`、`WT_SESSION`、`ITERM_SESSION_ID`、`WARP_SESSION_ID`、`KONSOLE_VERSION`、`VSCODE_INJECTION`、`LC_TERMINAL`、`TERMINAL_EMULATOR`、`NERD_FONT`
- SSH 会话标记：`SSH_TTY`、`SSH_CONNECTION`

变量值限制在 1024 字节以内，含控制字符的值会被忽略。只要新客户端发送了这组变量，未出现在其中的白名单变量都会视为未设置，而不会沿用旧终端的值。mare 会据此重新检测颜色深度、`NO_COLOR`、图片协议、OSC 8 超链接、通知与响铃、OSC 52 透传、剪贴板复制（包括使用当前接入客户端 `TMUX` 与 `TMUX_PANE` 的 `tmux` 子进程）、浏览器登录（`/login` 和 MCP 登录通过 `mare.env` 读取）、tmux/screen 行尾余量、宽度规则、`bce`、粘贴保护和重排上限，并重新执行带内能力探测。省略 `term_env` 的旧版 relay 仍可接入，并保持当前终端设置不变。

这层覆盖只用于 mare 自身的终端识别。`bash` 工具运行的命令保留的是 worker 启动时的环境（加上 `bash` 工具自身的非交互默认值，如 `TERM=dumb` 和 `NO_COLOR=1`），不会看到新接入终端的变量，唯一例外是 `SSH_AUTH_SOCK`。

对于 SSH 代理转发，worker 启动时会把 `SSH_AUTH_SOCK` 设为 `<state>/agent/<pid>.sock`，位于当前用户所有、权限为 `0700` 的目录中（若目录校验失败则禁用并给出警告）。每次带 `SSH_AUTH_SOCK` 的接入都会通过原子重命名把该符号链接指向新的套接字（拒绝无效路径和指向自身的链接）。不带 `SSH_AUTH_SOCK` 的接入会删除该符号链接，以免没有代理的新客户端沿用上一个客户端的代理。worker 退出时会删除该符号链接，相同 pid 的旧 worker 残留的符号链接会在启动时清理。该符号链接位于 `<state>/host/` 之外，不会改变沙箱命令可访问的范围。

## 要求与限制

- 能连接这个套接字，就能向会话输入内容。该目录只有你的用户可以访问，mare 也会对沙箱中的命令隐藏它（`fs_host_protect`），与 [Web 监听](web.md)的令牌相同。如果沙箱后端做不到，例如 Linux 上没有 `bubblewrap`，会话会作为普通会话启动并给出提示。
- 机器重启后，可分离的会话不会保留。请用 `mare --resume` 从会话文件继续（见[会话](sessions.md)）。如果 `logind.conf` 中设置了 `KillUserProcesses=yes`，注销时 systemd 也会结束它。
- 非终端类环境变量（如 `PATH`、`LANG` 和工具设置）保持为启动会话的进程的值。终端识别设置和 `SSH_AUTH_SOCK` 会跟随当前接入的终端（见上文）。
- 尚不支持 Windows：该选项会被忽略并给出提示。
