# 环境变量

mare 读取的所有环境变量（按控制内容分组），以及 mare 为它所启动的命令设置的变量。对于 `MARE_<OPTION>` 配置类变量，环境变量优先于 `init.lua`，而命令行标志优先于环境变量（其他分节如有不同优先级，会在对应条目中说明，例如 provider 凭据）。

> 本参考页由人工维护（不经 `scripts/gen_docs.py` 自动生成）。

## 目录

mare 在所有平台（包括 Windows 和 macOS）上都使用 XDG 风格的位置。每个目录中放什么，见[文件](files.md)。

| 变量 | 效果 |
|---|---|
| `MARE_HOME` | 四个目录的根。配置、状态、数据和缓存分别变为它下面的 `config`、`state`、`data` 和 `cache`。优先于 `XDG_*` 变量。适合一次性运行和测试。 |
| `XDG_CONFIG_HOME` | 配置目录为 `$XDG_CONFIG_HOME/mare`。默认 `~/.config/mare`。 |
| `XDG_STATE_HOME` | 状态目录为 `$XDG_STATE_HOME/mare`。默认 `~/.local/state/mare`。 |
| `XDG_DATA_HOME` | 数据目录为 `$XDG_DATA_HOME/mare`。默认 `~/.local/share/mare`。 |
| `XDG_CACHE_HOME` | 缓存目录为 `$XDG_CACHE_HOME/mare`。默认 `~/.cache/mare`。 |
| `HOME`、`USERPROFILE` | 上述默认值以及路径中 `~` 所依据的主目录。`USERPROFILE` 是 Windows 上的后备。 |
| `XDG_RUNTIME_DIR` | Unix 运行时目录，用于 askpass 套接字和沙箱网络命名空间路径。 |
| `TMPDIR` | 纳入可写/允许路径的临时目录根；启用时会在沙箱命令内绑定或创建。 |
| `MARE_INSTALL_DIR` | 覆盖 `mare update` 与安装渠道检测所使用的安装目录。 |
| `HOMEBREW_PREFIX`、`SCOOP`、`SCOOP_GLOBAL`、`LOCALAPPDATA` | 检测安装渠道（Homebrew、Scoop）或 Windows Terminal 配置时检查的目录。 |

空值视为未设置。

> **Linux 上 `/tmp` 与 `TMPDIR` 的隔离：** 在 Linux（`bwrap`）的 `workspace-write` 下，沙箱命令内的 `/tmp` 是一个私有的临时 `--tmpfs /tmp`。宿主侧工具（`read`、`write`、`edit`）在 `/tmp` 中创建的文件，沙箱命令在 `/tmp` 下看不到；命令直接写入 `/tmp` 的文件也不会保留在宿主上。当 `TMPDIR` 设为 `/tmp` 以外的绝对路径（且未被 `exclude_tmpdir_env_var` 排除）时，mare 会绑定挂载已存在的目录（无论位于 `/tmp` 之外还是 `/tmp` 之下），或在沙箱的私有 `/tmp` 内创建缺失的 `TMPDIR` 子目录，同时让 `/tmp` 的其余部分保持隔离。

## 配置

配置层按以下顺序应用，靠后的优先：选项默认值、`state.json`、用户 `init.lua`、项目 `.mare/init.lua`、下面的 `MARE_<OPTION>` 变量，以及命令行标志（`--set`、`-m`、`-e`）。

| 变量 | 效果 |
|---|---|
| `MARE_<OPTION>` | 设置同名的核心选项（大写）：`MARE_THEME`、`MARE_BORDER`、`MARE_REDUCE_MOTION`、`MARE_UPDATE_CHECK` 等。每个核心选项都有一个（见[选项](../configure/options.md)）。值按 JSON 解析，不是 JSON 时作为字符串使用：`MARE_REDUCE_MOTION=true`、`MARE_COPY='{"always_full":true}'`。以 `{`、`[` 或 `"` 开头但无法解析的值会被忽略并给出警告。 |
| `MARE_MODEL`、`MARE_EFFORT` | 本次调用的模型和推理强度。`MARE_EFFORT` 仅适用于本次调用。 |
| `MARE_TRUST_DEFAULT` | 没有任何记录时的默认项目信任：`ask`、`trust` 或 `distrust`（也接受 `always` 和 `never`）。 |
| `MARE_WATCHDOG_MS` | 从不 yield 的 Lua 代码的单个回调时间限制，单位为毫秒。默认 10000。看门狗在 `init.lua` 之前启动，所以只能在这里或用 `--set watchdog_ms=...` 设置。 |
| `MARE_LUA_MEMORY_MB` | Lua 虚拟机的内存上限（单位 MiB）。Lua 虚拟机在 `init.lua` 之前创建，所以只能在这里或用 `--set lua_memory_mb=...` 设置。 |
| `MARE_DETACHABLE` | 设为 `1` 时，交互式会话在自己的进程中运行，终端关闭后继续运行（见[可分离的会话](../use/background.md)）。会话在 `init.lua` 之前启动，所以只能在这里或用 `--set detachable=true` 设置。 |
| `MARE_APPROVAL_POLICY` | 覆盖 `approvals` 插件的 `policy` 审批策略（`ask`、`never`、`untrusted` 或细粒度 JSON）。 |
| `MARE_APPROVAL_RECONNECT_GRACE_MS` | 应答连接的传输断开后，待处理的审批或 UI 请求等待 RPC 客户端重新接入的时长（毫秒，见 [RPC](../integrate/rpc.md)）。默认 5000；`0` 关闭等待；不是整数的值按默认值处理。 |
| `MARE_WEB_SEARCH_PROVIDER`、`MARE_WEB_FETCH_PROVIDER` | 覆盖 `web` 插件的 `search_provider` 与 `fetch_provider` 选项。 |
| `MARE_MCP_CONFIG` | 额外的 MCP 配置文件的路径。其中的服务器只有在批准后才会启动（`--approve-mcps` 无需询问即可批准它们）。 |
| `MARE_DEV_PLUGINS` | 内置插件源码的目录，从磁盘加载，而不是使用嵌入二进制文件的副本。用于开发 mare 本身。 |
| `MARE_OFFLINE` | 设为真值（`1`、`true`、`yes`、`on`）时进入离线模式：禁用后台与 CLI 更新检查，并跳过远程包和插件目录的克隆（已下载的目录仍会列出）。 |
| `MARE_NO_UPDATE_CHECK` | 设为真值时禁用后台与 CLI 更新检查，而不强制进入离线模式。 |
| `MARE_UPDATE_URL`、`MARE_UPDATE_DOWNLOAD_URL` | 覆盖 `mare update` 与更新检查所使用的发布查询 API URL 及归档/校验和下载基址 URL。 |

无效的 `MARE_<OPTION>` 值会在启动时报告；`--strict-config` 会把这些警告变成拒绝启动。

## Provider 凭据

provider 按以下顺序读取密钥：`init.lua` 中的 `api_key` 选项、`mare login` 保存的凭据，然后是下面这些变量。见[模型](../use/models.md)。

| 变量 | Provider |
|---|---|
| `OPENAI_API_KEY` | OpenAI |
| `ANTHROPIC_API_KEY` | Anthropic |
| `GEMINI_API_KEY`、`GOOGLE_API_KEY` | Google（先检查 `GEMINI_API_KEY`） |
| `OPENCODE_API_KEY` | opencode Go |
| `DEEPSEEK_API_KEY` | DeepSeek |
| `MOONSHOT_API_KEY` | Moonshot（`kimi`、`kimi-cn`） |
| `KIMI_API_KEY` | Kimi Code（`kimi-code`、`kimi-code-global`） |
| `MINIMAX_API_KEY` | MiniMax（`minimax`、`minimax-cn`） |
| `ZAI_API_KEY` | Z.ai（`zai`） |
| `ZHIPU_API_KEY` | 智谱 GLM（`zhipu-cn`） |
| `XAI_API_KEY` | xAI (`xai`) |
| `OPENROUTER_API_KEY` | OpenRouter |

你定义的与 OpenAI 兼容的 provider 可以用 `api_key_env` 指定自己的变量。值为环境变量名的 `api_key` 选项，以及 `mare.provider` 中值为环境变量名的 `headers` 或 `query_params` 项，会从该变量读取。MCP 服务器配置也可以从环境中取值：字符串中的 `${VAR}`、`${env:VAR}` 和 `${VAR:-default}`，以及 `bearer_token_env_var` 和 `env_http_headers`。

## 网络与证书

| 变量 | 效果 |
|---|---|
| `HTTPS_PROXY`、`HTTP_PROXY`、`ALL_PROXY`（大小写均可） | mare 自身请求使用的 HTTP 和 HTTPS 代理，包括 OpenAI Responses WebSocket（通过 `CONNECT` 隧道）。mare 启动的命令原样继承它们，但在限制网络的沙箱中例外：那里 mare 会把代理变量设为自己的本地过滤代理，并清空 `NO_PROXY`。每个请求对 `https://` 和 `wss://` 使用 `HTTPS_PROXY`，对 `http://` 和 `ws://` 使用 `HTTP_PROXY`，未设置时用 `ALL_PROXY`，`NO_PROXY` 中的主机不走代理。不支持 SOCKS 代理和 PAC 文件：当它是为某个请求选中的代理时，该请求会报错失败，而不是直接连接。请求用不到的变量（例如与 `HTTPS_PROXY` 并存的 SOCKS `ALL_PROXY`）不会让它失败。唯一的例外是本地回环地址上的 MCP 服务器的 OAuth：它的部分发现请求无法逐个检查，所以两种协议可能读取的变量都会被检查，不管 `NO_PROXY` 怎么设置。 |
| `NO_PROXY`（大小写均可） | 绕过代理的主机。设置了代理而没有设置 `NO_PROXY` 时，mare 启动的命令会得到 `NO_PROXY=localhost,127.0.0.1,::1`。 |
| `MARE_CA_CERTIFICATE` | 额外受信任 CA 证书的 PEM 包。设置后，它是唯一的自定义来源。 |
| `SSL_CERT_FILE` | PEM 包，在未设置 `MARE_CA_CERTIFICATE` 时使用。 |
| `SSL_CERT_DIR` | PEM 或 `.crt` 文件的目录列表（以 `:` 分隔，Windows 上为 `;`），会加到上述来源之上。 |

证书会添加到系统根证书之上；mare 自己不捆绑任何证书。指定的文件无法读取或不含证书，属于错误。

当 `transport = "auto"` 时，OpenAI 官方端点的请求使用 WebSocket，并经过与 HTTP 请求相同的代理（provider 的 `proxy`，否则为 `HTTPS_PROXY` / `ALL_PROXY`，`NO_PROXY` 中的主机除外；代理 URL 中的凭据作为 `Proxy-Authorization` 发送）。代理拒绝建立隧道或 WebSocket 无法连接时，mare 对该请求改用 HTTP；连续失败两次后，mare 在一分钟内都使用 HTTP，之后再尝试 WebSocket；服务器本身拒绝升级（例如 `HTTP 404` 或 `426`）时，本会话剩余时间内都使用 HTTP。在连接 `api.openai.com` 或 `chatgpt.com` 的 WebSocket 上，如果一次请求只是在上一次的基础上追加内容，mare 只发送新增的项并带上 `previous_response_id`；把 `provider-openai` 的选项 `incremental` 设为 `false` 则每次都发送完整输入。使用自定义 `base_url` 时，以及其他使用 WebSocket 的 `wire_api = "responses"` 端点，mare 默认发送完整输入，provider 设置 `incremental = true` 后才增量发送（内置 provider 用 `providers.openai.incremental`，它优先于 `provider-openai` 的选项）；此时服务端必须支持这种 Responses WebSocket 续接。HTTP 始终发送完整输入。

## 终端与显示

| 变量 | 效果 |
|---|---|
| `NO_COLOR` | 任何非空值都会关闭颜色。 |
| `MARE_COLOR` | 强制颜色深度：`truecolor`、`256` 或 `16`。会被 `NO_COLOR` 覆盖。 |
| `COLORTERM` | `truecolor` 或 `24bit` 选择真彩色。 |
| `TERM` | 名称中含 `256` 时选择 256 色。`dumb` 将界面切换为纯逐行输出。`linux` 搭配非 UTF-8 区域设置时选择 ASCII 图标。 |
| `TERM_PROGRAM`、`TERM_PROGRAM_VERSION` | 标识终端，用于确定颜色深度、图标集、宽度规则和图像协议。 |
| `COLUMNS` | 纯文本（`TERM=dumb`）模式下的宽度后备值。 |
| `MARE_NERD_FONT`、`NERD_FONT` | `1` 选择 Nerd Font 图标集。 |
| `LC_ALL`、`LC_CTYPE`、`LANG` | 设置了的第一个决定区域设置是否为 UTF-8。 |
| `LC_ALL`、`LC_MESSAGES`、`LANG` | `locale` 选项为 `auto` 时，非空的第一个决定界面语言；三者都为空时，Windows 和 macOS 使用操作系统的界面语言（见[语言](../configure/ui.md#语言)）。 |
| `MARE_WIDTH_METHOD` | 强制字符宽度的测量方式：`unicode` 或 `wcwidth`。 |
| `MARE_NO_TERM_PROBE` | 设置后跳过所有启动时终端查询，包括背景色和能力探测。 |
| `MARE_NO_OSC11` | 设置后只跳过 OSC 11 背景色查询；其他能力探测仍会执行。 |

mare 还会根据终端设置的变量识别终端，以选择按键、图像和剪贴板行为：`KITTY_WINDOW_ID`、`GHOSTTY_RESOURCES_DIR`、`WEZTERM_EXECUTABLE`、`WEZTERM_PANE`、`ALACRITTY_WINDOW_ID`、`ALACRITTY_SOCKET`、`WT_SESSION`、`ConEmuPID`、`MSYSTEM`、`KONSOLE_VERSION`、`VTE_VERSION`、`VSCODE_INJECTION`、`ITERM_SESSION_ID`、`WARP_SESSION_ID`，以及多路复用器标记 `TMUX`、`TMUX_PANE`、`STY` 和 `ZELLIJ`。这些不需要你自己设置。剪贴板复制还会查看 `SSH_TTY`、`SSH_CONNECTION` 和 `WSL_DISTRO_NAME`，以在原生复制和 OSC 52 复制之间选择。

## 编辑器、shell 与登录

| 变量 | 效果 |
|---|---|
| `VISUAL`、`EDITOR` | 外部编辑器，在 `editor` 选项之后按此顺序使用（空值会被跳过）。均未设置时，mare 会按平台依次选择首个可用的默认编辑器（Unix 为 `vi`、`nano`、`vim`；Windows 为 `notepad`、`nano`、`vim`、`nvim`）。值中可以包含参数，例如 `code --wait`。 |
| `SHELL` | 当 `tools` 插件的 `shell` 选项未设置时，bash 工具所用的 shell：如果 `$SHELL` 是 bash 或 zsh 就用它，否则用 `bash`。 |
| `COMSPEC` | Windows 命令解释器后备值（未设置时为 `cmd.exe`），用于命令解析和外部 statusline 命令。 |
| `PATHEXT` | 在 `PATH` 上解析命令时使用的 Windows 可执行文件扩展名列表。 |
| `BROWSER` | 打开登录或 OAuth URL 时使用的浏览器命令。 |
| `SSH_CONNECTION`、`SSH_TTY` | 设置了其中任何一个时，`mare login` 会假定没有本地浏览器，并优先提供设备码流程。MCP OAuth 登录会请你粘贴重定向后的地址。 |
| `DISPLAY`、`WAYLAND_DISPLAY` | 在 Linux 上，当两者都为空时，`mare login` 会假定没有浏览器。 |

## 日志与诊断

| 变量 | 效果 |
|---|---|
| `MARE_LOG` | `<state>/log/mare.log` 的日志过滤器。可以是级别（`debug`、`trace`）或按模块的过滤器（`mare_binding=trace`）。默认 `info`。 |
| `MARE_WIRE_LOG` | 一个目录。可选启用的线路日志，发布版构建中同样有效：每个 `mare.http` 请求（包括 provider 的 HTTP 调用）连同其响应和计时追加到 `<dir>/wire-<pid>.jsonl`；在收到响应头之前中止请求的传输或授权错误也会记录。URL 和请求体中的密钥会被脱敏，只保留少数不含密钥的头，目录以私有权限创建，仍包含检测到的密钥的条目不会写入。提示词、文件内容和模型输出都会被记录，分享前请先检查该文件。OpenAI Responses WebSocket 不会被记录。 |
| `MARE_NO_HARDENING` | `1` 跳过启动时的加固：不禁止 core dump 和调试器附加，也不从 mare 及其命令中移除 `LD_*` / `DYLD_*` 变量。 |
| `MARE_FRAME_LOG` | 文件路径。TUI 运行期间，mare 每行写入一次以微秒计的渲染时间。 |
| `MARE_SANDBOX_BACKEND` | `none` 关闭操作系统沙箱后端；在 Linux 上 `landlock` 强制使用 Landlock 后端。 |
| `MARE_SANDBOX_CAPS` | 以逗号分隔的沙箱能力（例如 `fs_write,net_block`），用来收窄检测到的后端被允许声称的能力。 |
| `MARE_SANDBOX_DIR` | Windows：增强沙箱目录。默认 `%ProgramData%\mare\sandbox`。 |
| `MARE_SANDBOX_HELPER` | Windows：用作沙箱运行器的可执行文件，代替 `mare` 本身。 |
| `MARE_UPDATE_SNAPSHOTS` | 控制 `mare test` 的快照更新行为（设为 `always` 时直接更新快照文件，等价于 `--update-snapshots`）。 |
| `CI` | 设为除 `0` 和 `false` 之外的任何非空值时，将 `mare test` 默认快照模式设为 `"no"` 而非 `"new"`。 |
| `MARE_PROFILE_LUA_EVERY` | 启动性能分析时的 Lua 指令采样间隔；须为正整数，默认 `1000000`。 |
| `MARE_PROFILE_STARTUP_EXIT` | 设置后，在启动性能分析完成时立即退出。 |
| `MARE_VALIDATE_RECORDS` | 设为 `1` 时在发布构建中开启存储记录校验。 |
| `MARE_FAUX_SCRIPT` | 一个文件，内容是为 `faux` 测试 provider 编写脚本的 JSON 数组（仅在 debug 构建或启用 `faux` 特性的构建中可用；正式发布二进制不包含它）。 |
| `MARE_RECORD_CASSETTE`、`MARE_RECORD_PHASE` | debug/test 构建中用于 HTTP 录制的 cassette 文件路径与阶段标签（正式发布二进制不包含它们）。 |
| `MARE_LUA_COV_DIR` | 在启用覆盖率支持的构建中写出 Lua 覆盖率文件的目录。 |

## mare 启动的命令

由 `bash` 工具和其他工具运行的命令从你的环境启动，并有两处改动。`notify.cmd` 这类钩子命令只得到第一处改动（凭据清理），得不到下面新增的变量。

形似凭据的名称会被移除。名称中包含 `KEY`、`PASSWORD`、`SECRET` 或 `TOKEN`（不区分大小写）的变量会被丢弃，所有 `MARE_*` 变量也一样。可以用 `tools` 插件的 `env` 选项同时为 `bash` 工具和 `mare.tool.command` 声明的命令调整，`include`、`exclude` 和 `set` 对两者均生效：

```lua
mare.plugin("tools", {
  env = {
    include = { "GH_TOKEN" },   -- keep a name the scrub would drop
    exclude = { "AWS_PROFILE" }, -- drop a name it would keep
    set = { PAGER = "less" },    -- set a value for every tool command
  },
})
```

然后 mare 为工具命令添加这些变量：

| 变量 | 值 |
|---|---|
| `TERM` | `dumb` |
| `PAGER`、`GIT_PAGER`、`GH_PAGER` | `cat` |
| `NO_COLOR` | `1` |
| `LANG`、`LC_CTYPE` | `C.UTF-8`（macOS 上为 `en_US.UTF-8`），仅当 `LANG`、`LC_ALL`、`LC_CTYPE` 都未设置时。Windows 上不设置。 |
| `MARE_CWD` | 会话的工作目录。 |
| `MARE_SESSION_ID` | 会话 id。 |
| `MARE_SESSION_MODEL`、`MARE_SESSION_EFFORT` | 当前的模型引用和强度。它们命名为 `MARE_SESSION_*`，这样嵌套的 mare 不会把它们当作配置读取。 |
| `MARE_PEER_SOCKET` | 本会话的对等套接字（如果有）。`mare peer send` 会使用它。 |
| `MARE_DETACHED_PID` | 命令所在的[可分离会话](../use/background.md)的进程 id。`mare bg attach` 据此拒绝在会话内部接入该会话自己。 |

可分离的会话启动时使用 `MARE_DETACH_WORKER`，它仅供 mare 内部使用，请不要设置。

`status` 插件的命令（见[服务与事件](../extend/services-and-events.md)）还会收到 `MARE_STATE`、`MARE_MESSAGE`、`MARE_SESSION_ID`、`MARE_SESSION_PATH`、`MARE_CWD`、`MARE_SESSION_MODEL` 和 `MARE_PEER_SOCKET`。

TUI 打开期间，mare 还会为命令设置 `SUDO_ASKPASS`、`MARE_ASKPASS_SOCK` 和 `MARE_ASKPASS_TOKEN`，这样 `sudo` 的密码提示会到达 TUI 的掩码输入框，而不会因为没有终端而失败。当 shell 命令超出平台命令行长度预算时，mare 会通过临时的 `MARE_BASH_COMMAND_*` 或 `MARE_POWERSHELL_COMMAND_*` 变量传递脚本分片，shell 包装脚本会在读取后立即取消设置这些变量。
