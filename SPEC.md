# mare — Spec

个人自用的终端 coding agent harness：核心用 Rust，插件用 Lua。

名字取自 lunar mare（月海）。Lua 在葡萄牙语里是“月亮”的意思，插件层就像月面上的“海”：核心是月球本体，插件铺在它表面。CLI 命令名就叫 `mare`。

## 1. 目标与非目标

**目标**
- 快：单个二进制，启动和交互都没有 Node 冷启动的开销。
- 插件强：除了原语以外，所有功能都是插件，包括 agent loop、provider、工具和 compaction；用户插件可以替换其中任何一个。
- 自用够用：覆盖 pi 和 dsh 里 harness 的基础功能，provider 覆盖 pi-ai 的基础协议。
- 核心精简（pi / dsh 风格）：只做必要的东西。命令风险分级、长期记忆、embedding 这类功能不进核心，也不做内置插件；真的需要时再自己写插件。**例外是权限**：mare 不只自己用，别人装上第一次跑就是完全放开太危险，所以权限插件随二进制内置、默认启用（第 5.9 节）；Rust 核心里仍然没有权限逻辑，只提供沙箱原语和 `tool/before` 这些公开接口。
- UI 好看：精简的是功能，不是观感。渲染质量是硬要求（见第 6.3 节）。
- **每个核心功能都要留好扩展点**（硬要求）。新加或修改任何核心功能，都按下面五条检查，并在 SPEC 对应章节写明它的扩展点：
  1. **能替换**：功能做成服务、事件或组件；用户插件可以整个换掉，也可以包一层，只改一部分行为。内置插件只用公开接口，不走内部捷径，第三方插件能做到内置插件能做的一切。
  2. **能接入**：关键步骤前后都发事件或 hook，比如审批前后、渲染提交前后、请求发出前、命令解析后。插件可以观察、修改、拦截。
  3. **能增补**：表格类的数据都允许插件追加或覆盖，比如终端能力表、按键冲突表、预设、配色、logo 位图、命令解析规则、provider 的传输方式。
  4. **格式能演进**：会话记录、配置、RPC 消息都带版本号；读到不认识的字段时原样保留，不报错、不丢弃；新增字段不破坏旧插件。
  5. **类型和文档同步**：扩展点写进 LuaLS 类型定义（`preset/types/mare.lua`）；RPC 的变化写进 `docs/rpc.md`。

**非目标**
- 不做 Web UI，不做 client/server，是单进程。
- 不兼容 pi 的扩展 API。插件 API 自己设计，按自己顺手的方式来。
- 不做插件市场；插件通过 git 安装（包管理器见第 3.3 节），插件仓库是 `signalridge/mare-plugins`。
- 不追求覆盖所有 provider。

## 2. 技术选型

版本是 2026-11-08 在 crates.io 上查到的最新稳定版。`Cargo.toml` 里只写到次版本号（比如 `tokio = "1.54"`），靠 `Cargo.lock` 锁定具体版本。

| 用途 | 选择 | 版本 | 理由 |
|---|---|---|---|
| 语言 | Rust stable，edition 2024 | 1.99 | |
| 异步运行时 | tokio | 1.54 | |
| 插件引擎 | mlua，Lua 5.5（`lua55`、`vendored`、`async`、`serde`、`macros`、`error-send`、`userdata-wrappers` feature，和 Yazi 一致） | 0.12 | 和主要参考项目 Yazi 同一个后端，绑定代码和异步集成方式可以直接照搬；async 和 coroutine 天然对接 |
| 插件类型提示 | LuaLS 的 `---@meta` 类型定义文件 | — | 和 Yazi、Neovim 的做法一样；mare 仓库里提供一份 `types/mare.lua`，插件作者和 AI 写插件时都有补全和类型检查 |
| HTTP | reqwest（`rustls`、`stream`、`json`） | 0.13 | 流式响应和 SSE |
| 终端 | crossterm | 0.29 | 自己写行式渲染器（移植 pi-tui），不用 ratatui |
| Markdown | pulldown-cmark（开启 GFM 表格、删除线、任务列表） | 0.13 | 快，事件流式解析，适合流式渲染 |
| 代码高亮 | syntect（`fancy-regex`，纯 Rust） | 5.3 | 自带大量语法，体积可控；tree-sitter 质量更高，但每种语言都要单独打包 grammar |
| 文本宽度 | unicode-width、unicode-segmentation | 0.2、1.13 | 中文和 emoji 按显示宽度处理 |
| diff | similar | 3.2 | 展示 edit 结果、每轮改动摘要 |
| 文件遍历 | ignore、globset | 0.4 | 遵守 .gitignore，用于 `@` 补全和 glob |
| 正则 | regex | 1.13 | |
| 序列化 | serde、serde_json | 1.0 | 配置本身是 Lua，不需要 TOML |
| CLI | clap | 4.6 | |
| 错误处理 | thiserror（库）、anyhow（二进制） | 2.0、1.0 | |
| 日志 | tracing、tracing-subscriber | 0.1 | 写进 `~/.local/state/mare/log`，不打扰 TUI |
| 分配器 | mimalloc | 0.1 | 跨平台、体积小；jcode 用的是 jemalloc，性能相近 |
| git（阶段二以后） | gix | 0.90 | 纯 Rust；给 `turn-changes` 和 `undo` 插件做快照 |
| 存储 | 配置用 Lua（`init.lua`），会话用 JSONL，mare 自己写的状态用 JSON | — | 一种语言管配置和插件 |

### 2.1 仓库结构（照 Yazi）

一个 Cargo workspace，代码拆成多个 `mare-*` crate，统一放在 `crates/` 目录下（和 ripgrep、jcode 一样，让根目录只保留项目级文件）；其余写法照搬 `~/ghq/github.com/sxyazi/yazi/Cargo.toml`：

```toml
[workspace]
resolver        = "3"
members         = ["crates/*"]
default-members = ["crates/mare-cli"]

[workspace.package]   # edition 2024、rust-version、license 等统一在这里
[workspace.dependencies]  # 所有第三方依赖只在这里写版本，各 crate 用 `xxx.workspace = true`
[workspace.lints.clippy]  # lint 规则统一在这里，各 crate 写 `[lints] workspace = true`

[profile.dev]
debug = "line-tables-only"
[profile.dev.package."*"]
debug = false
[profile.release]
codegen-units = 1
lto           = true
panic         = "abort"   # panic 时由 panic hook 先写崩溃报告
strip         = true
[profile.dev-opt]         # 需要性能又要调试时用
inherits = "release"
codegen-units = 256
debug = true
incremental = true
lto = false
strip = false
```

| crate | 内容 | 对应 Yazi |
|---|---|---|
| `mare-shared` | 路径、公共工具、错误类型 | `yazi-shared` |
| `mare-macro` | 内置插件的嵌入宏（release 用 `include_bytes!`，debug 从磁盘读） | `yazi-macro` |
| `mare-config` | Lua 配置 API、state.json、项目信任 | `yazi-config` |
| `mare-kernel` | 插件内核：ctx、服务、事件、加载器、看门狗 | —（mare 独有，思路来自 Cordis） |
| `mare-binding` | 暴露给 Lua 的原语：fs、http、proc、pty、task、text、store、image、workspace、sandbox | `yazi-binding` |
| `mare-plugin` | Lua 运行时的初始化；`preset/` 下放内置 Lua 插件、UI 组件和 `types/` | `yazi-plugin`（`preset/`） |
| `mare-edit` | hashline、apply_patch、字符串替换 | — |
| `mare-store` | 会话 JSONL、格式迁移、崩溃安全的写入 | — |
| `mare-tui` | 渲染器、输入框、Markdown、高亮、diff、按键、样式、终端控制 | `yazi-tui`、`yazi-widgets`、`yazi-term` |
| `mare-pkg` | 包管理（`mare pkg`） | `yazi-cli` 的 package 部分 |
| `mare-host` | 把内核、插件和前端接起来；子代理运行器 | `yazi-core`、`yazi-boot` |
| `mare-cli` | 主程序：交互式、headless、RPC、ACP、doctor、runtime、init | `yazi-fm`、`yazi-cli` |

依赖方向只能自下而上：shared → macro / config / edit / store → binding / kernel → plugin → tui / host → cli。下层 crate 不能依赖上层。

### 2.2 平台支持：macOS、Linux、Windows

三个平台都正式支持，也支持在 WSL 里按 Linux 运行。参考：pi（`PI/coding-agent/docs/windows.md`、`src/core/tools/powershell.ts`、`src/utils/shell.ts`、`docs/terminal-setup.md`）、dsh（`DSH/sandbox/sandbox-windows-acl`、`DSH/shell/tool-pwsh`、`DSH/subprocess/win32-process`）、Codex（`CODEX/windows-sandbox-rs`）。

**平台相关的部分全部放在原语和后端里，用平台条件隔开**，插件和 Lua API 在三个平台上完全一样：

| 方面 | macOS / Linux | Windows | 参考 |
|---|---|---|---|
| shell 工具 | bash | **默认 Git Bash**，查找顺序：配置里的 `shell_path` → `%ProgramFiles%\Git\bin\bash.exe` → `%ProgramFiles(x86)%\Git\bin\bash.exe` → `PATH` 上的 `bash.exe`；都找不到时，列出查过的位置；**可选的 `powershell` 工具**（先 `pwsh.exe`，再 Windows PowerShell，用 `-NoProfile -NonInteractive -ExecutionPolicy Bypass` 启动），可以替换掉面向模型的 `bash` 工具；`!` 命令仍然用 bash | pi |
| 进程管理 | 进程组 | **Job Object**：结束时连同整个进程树一起清理 | dsh 的 `win32-process`、Codex |
| PTY | Unix PTY | ConPTY | Codex 的 `windows-sandbox-rs/conpty` |
| 沙箱 | Seatbelt、bubblewrap、Landlock | 两档：默认档照 dsh（不需要管理员）、增强档照 Codex（一次性管理员设置），见下表 | dsh 的 `sandbox-windows-acl`、Codex 的 `windows-sandbox-rs` |
| 本机通信（RPC、peers） | Unix socket | 命名管道；`mare.net.unix` 在 Windows 上对应命名管道，接口不变 | — |
| 文件锁 | `flock` | `LockFileEx`（用跨平台的锁库统一） | — |
| 信号和挂起 | SIGTERM、SIGHUP、SIGTSTP | 控制台关闭事件和 `Ctrl+Break`；**不支持 `Ctrl+Z` 挂起**（在 Windows 上这个快捷键什么都不做，并提示） | — |
| 粘贴图片 | `Ctrl+V` | `Alt+V`（照 Kimi Code） | Kimi |
| 通知 | OSC 9 / 777 / 99 | Windows Terminal 支持的序列，不支持时用系统通知 | — |
| 配置目录 | `~/.config/mare`、`~/.local/state/mare` | 默认 `%USERPROFILE%\.config\mare` 等同样的布局，方便和 dotfiles 共用；可以用 `MARE_HOME` 覆盖 | — |

**Windows 的取舍：结合 pi、dsh、Codex 三者的长处**：

| 方面 | 取谁的 | 做法 |
|---|---|---|
| shell 和终端体验 | **pi** | Git Bash 查找顺序、识别旧 WSL 启动器并用 stdin 传命令、WSL 路径转换、推荐 Windows Terminal 并检测旧 conhost、`Shift+Enter` / `Alt+Enter` 的配置提示、Windows 单独的默认快捷键、子进程不弹控制台窗口 |
| PowerShell 工具 | **pi 加 dsh** | 查找顺序和启动参数照 pi；接入后台任务照 dsh 的 `tool-pwsh`：支持 `run_in_background`，前台超时自动转成后台任务（和 bash 完全一样） |
| 进程树 | **dsh 加 Codex** | Job Object 管理整个进程树（dsh 的 `win32-process`、Codex 的 `process.rs`）；PowerShell 管道需要创建 pipe，照 Codex 给受限进程设置合适的默认 DACL，避免 ACCESS_DENIED |
| PTY | **Codex** | ConPTY 加 stdio 桥接（`windows-sandbox-rs/conpty`、`stdio_bridge.rs`） |
| 沙箱：默认档（不需要管理员权限） | **dsh** | 受限令牌加 ACL：只能写工作区和每个会话私有的临时目录；每个会话用随机的临时目录和单独的 SID，撤销后旧会话残留的权限不会被续接的会话继承；如实报告为 `partial`（硬链接、读权限不受控）；做不到就直接失败 |
| 沙箱：增强档（一次性管理员设置） | **Codex** | `mare sandbox setup` 以管理员身份运行一次：创建专用的沙箱用户，按工作区和可写目录分配 capability SID 并持久保存；给敏感路径（`~/.ssh`、凭据目录等）加**拒绝读取**的 ACL；用 **WFP**（Windows 防火墙平台）只允许沙箱进程连到 mare 的本机网络代理，从而和 macOS / Linux 一样按域名放行。增强档能管住读和网络，在这些项上报告为 `full` |
| 网络按域名放行 | **Codex 的网络代理**（功能照 Cursor） | 三个平台用同一个本机代理；Windows 上由 WFP 保证只能连代理，默认档没有 WFP 时如实报告“网络未受控” |
| 如实报告 | **dsh** | 每次调用报告 `full` / `partial`，状态里写明哪一项没有生效；区分“沙箱启动失败”和“命令被拒绝” |

**和平台无关、但必须处理好的细节**：

- **换行符**：`read` / `edit` / `apply_patch` / hashline 要保留文件原有的换行符（CRLF 或者 LF），不能把 CRLF 文件改成 LF；
- **路径**：内部统一用规范化之后的路径；Windows 上处理盘符、大小写不敏感、`\\?\` 长路径前缀；工具结果里显示用户习惯的写法；
- **文件被占用**：Windows 上打开着的文件不能删除或改名，写入用的“临时文件加 rename”要处理这种情况，失败时重试；
- **符号链接**：Windows 上创建符号链接需要权限，涉及符号链接的检查要考虑到这一点；
- **系统提示词里写明当前的操作系统和 shell**，让模型按对应平台的习惯写命令。
- **照 pi 补充的 Windows 细节**（`PI/coding-agent/docs/windows.md`、`src/utils/shell.ts`）：
  - **识别旧的 WSL 启动器**：`C:\Windows\System32\bash.exe` 是 WSL 的旧启动器，不是 Git Bash。查找 bash 时要识别出来；如果确实要用它，照 pi 的做法**通过 stdin 传命令**，避免命令行引号的问题；
  - **WSL 路径转换**：Windows 路径和 `/mnt/<盘符>/...` 之间互相转换（和 pi 一样，只认 `/mnt/<盘符>`，不支持自定义的挂载根目录）；
  - **终端兼容性**：推荐 Windows Terminal（它自带最新的 conhost）。旧的系统内置 conhost 有已知问题（输入框里出现 `;0;rgb:...` 这类碎片、每次按键都另起一行重绘），在 `mare doctor` 里检测并提示；
  - **快捷键**：Windows Terminal 默认会占用或改写一些组合键，`Shift+Enter`、`Alt+Enter` 需要在终端里配置；`mare doctor` 和首次启动时检测并给出配置方法；Windows 上的默认快捷键单独一套；
  - **进程**：Windows 上 shell 的 pid 一结束，就找不到它启动的子进程了（pi 在 `bash.ts` 里专门写了注释），所以**必须用 Job Object** 管理进程树，不能只记 pid；启动子进程时不弹出控制台窗口（`CREATE_NO_WINDOW`，照 pi 的 `windowsHide`）；
  - **pi 本身没有沙箱**，Windows 的沙箱只参考 dsh 和 Codex。

**CI 和发布**：CI 增加 `windows-latest`；发布增加 `x86_64-pc-windows-msvc` 和 `aarch64-pc-windows-msvc`。

**排期**：现在这一批先把平台相关的部分抽象好（不在核心里写死只有 Unix 才有的东西），Windows 的后端（Git Bash 查找、`powershell` 工具、Job Object、ConPTY、ACL 沙箱、命名管道）作为单独的一批，接在当前这批之后做。

## 3. 架构

```
插件（Lua）     agent-loop · provider-* · tools-* · compaction · commands · statusline · …
                 ───────────────────────────────────────────────────────────────
插件内核（Rust）  ctx · 服务注册 · inject · 生命周期/资源回收 · 配置 schema · 事件分发
                 ───────────────────────────────────────────────────────────────
原语（Rust）      proc · fs · http/sse · json · crypto · text · task · ui · store
```

### 3.1 原语（宿主只提供通用能力，不提供具体功能）

| 模块 | 能力 |
|---|---|
| `mare.proc` | spawn（异步读写 stdin/stdout）、信号、退出码、打开浏览器；PTY（阶段二，给插件仓库的 `terminal` 用） |
| `mare.fs` | 读写、遍历、glob |
| `mare.http` | request，支持流式 body 和 SSE 迭代器；一次性的本地回调监听（只给 OAuth 登录用） |
| `mare.json` | 编码和解码 |
| `mare.crypto` | sha256、随机数、base64url（够 PKCE 用） |
| `mare.text` | 正则、截断、token 估算 |
| `mare.task` | spawn、channel、select、sleep、取消令牌 |
| `mare.ui` | 组件树（`ui.Line` / `ui.Span` / `ui.Paragraph` / `ui.List` / `ui.Markdown` / `ui.Diff` …）、组件区 widget 和弹窗的注册、`invalidate`、状态栏 segment、输入框 hook、快捷键（详见第 6 节） |
| `mare.store` | 会话 JSONL 的追加和读取 |

OAuth token 照 pi 的做法存进 `~/.config/mare/auth.json`（权限 0600），不接系统钥匙串。

重活（解析、diff、渲染、网络）都在原语里做，Lua 只负责调度和决策。不提供逐 token 的插件 hook，流式输出按块回调。

### 3.2 插件内核（Cordis 式）

```lua
return {
  name = "tools-bash",
  inject = { "tools" },            -- 依赖的服务，都就绪了才激活
  provide = { },                   -- 本插件提供的服务名
  config = { timeout_ms = 120000 },-- 默认配置；用户在 init.lua 里写的同名字段覆盖它，不做 schema 校验
  apply = function(ctx, cfg)
    ctx.tools:register("bash", { ... })   -- 通过 ctx 注册的东西，卸载时自动撤销
    ctx:on("agent/turn-end", function(ev) end)
    ctx:on_dispose(function() end)
  end,
}
```

- **VM 模型**：所有插件共用**一个主 Lua VM**（和 Neovim、Yazi、WezTerm 一样），每个插件在自己的环境表里运行，互相隔离全局变量。服务在插件之间直接传 Lua table，不需要序列化。主 VM 由一个专门的 tokio 任务独占（actor 模式）；Rust 其他部分（TUI、agent 运行器）通过 channel 向它投递事件和调用，再异步等待结果。只有子代理和 codemode 才会另开新的 VM。
- **ctx**：每个插件有独立的 ctx，注册的 hook、工具、命令、UI segment、后台任务都挂在它上面，dispose 时一并回收：撤销注册、释放 Lua 回调的 `RegistryKey`、通过 ctx 的取消令牌停止它启动的后台任务。
- **错误隔离**：插件的 `apply` 或事件回调报错，只记日志并在 UI 上提示，不影响其他插件和主循环。
- **服务**：`ctx:provide(name, impl)` / `inject`。同名服务后注册的覆盖先注册的，这就是替换内置功能的方式。
- **事件分发的三种模式**：
  - `emit`：通知类事件，按顺序调用每个监听者，不关心返回值；
  - `bail`：第一个返回非 nil 的监听者生效，只用于**非安全类**的拦截；
  - `policy`：**安全类事件专用**（`tool/before` 就是这一类）：所有监听者都会执行，结果按 `deny` > `ask` > `allow` 汇总，**任意一个 deny 就拒绝**；监听者出错、超时或者返回无效结果，一律按 `deny` 处理（见第 3.6 节）；
  - `waterfall`：依次改写，用于 `request/build`、`context/transform`。
- **热重载**：`/reload [plugin]` 会 dispose 掉旧插件，在新的环境表里重新执行它的代码并 apply；依赖它提供的服务的插件也跟着依次重载。只做启动时的静态依赖解析（拓扑排序，遇到循环依赖直接报错），**不做**运行时响应式的服务替换。
- **加载顺序**：内置插件（打包进二进制）→ 已安装的包（`~/.local/share/mare/packages/*`）→ `~/.config/mare/plugins/*` → 项目里的 `.mare/plugins/*`（只有信任的项目才加载，见第 3.3 节）。同名插件后加载的覆盖先加载的。

### 3.2.1 启动流程（暂不做按需加载）

**不做 lazy.nvim 那种插件按需加载。**影响第一次请求的东西（AGENTS.md、skills、MCP 工具、provider 认证、核心插件）本来就必须在启动时就绪，按需加载对它们没有帮助；剩下的可选插件，`apply` 只做注册，加上字节码预编译以后，全部在启动时加载也只要几毫秒。按需加载的触发、重放、静态工具声明这一整套机制，带来的复杂度大于收益。等以后实测发现插件多到超出启动预算，再参考 lazy.nvim 加回来。

保留的部分：

| 阶段 | 做什么 |
|---|---|
| 0. Rust 初始化 | 解析参数、进入终端原始模式、读 `state.json`、建运行时；不发任何网络请求 |
| 1. 用户配置 | 执行 `init.lua` |
| 2. 加载插件 | 按依赖顺序加载全部插件；插件文件的顶层只能 `return { ... }`，实际逻辑放在 `apply` 里 |
| 3. 第一帧 | 画出输入框和状态栏，**到这里计为“启动到可以输入”** |
| 4. `ui/ready` | 第一帧画完、事件循环空闲后触发，用来启动**不影响第一次请求**的后台工作：预热到 provider 的连接、刷新模型目录、在后台更新 skills 和会话列表的索引（启动时先用磁盘缓存）、加载语法集 |

**“能打字”和“能发送”分开**：第一帧之前**不等网络、不等可以推迟的项目扫描**；必要的本地读取（`state.json`、`init.lua`、插件字节码）计入启动预算。默认配置下满足第 6.7 节的启动预算；第三方插件和用户配置自己的耗时由 `/profile` 如实报告，不承诺任意配置都能达到预算。画出第一帧就能打字；发送消息时才等一个就绪屏障，包括当前 provider 的认证、`direct` 级别的 MCP 工具、AGENTS.md、skills 的索引。这些工作在第一帧之后立刻在后台并行开始，通常在你打完第一句话之前就完成了；如果按下回车时还没就绪，状态栏显示正在等什么（比如“正在连接 MCP: github”），就绪后自动发送。

**真正可以推迟的工作**（都不影响功能，只是第一次用到时才做）：

| 工作 | 什么时候做 | 参考 |
|---|---|---|
| 非 `direct` 级别的 MCP server（`deferred`、`codemode`） | 第一次需要它的工具时才连接 | pi 的 `docs/mcp.md` |
| 续接长会话 | 从文件末尾往前读到最近一次 compaction 为止，只加载模型需要的那部分上下文；更早的历史在 `Ctrl+T` 或 `/tree` 打开时才读 | Codex 的 `rollout/src/reverse_jsonl_scanner.rs`；pi 的会话上下文从最近一次 compaction 开始 |
| 续接时重新显示历史 | 只渲染最近的几条消息；更早的在 `Ctrl+T` 时才渲染 | — |
| `@` 文件补全的索引 | 第一次输入 `@` 时才建立，之后靠文件变更增量更新 | — |
| `/resume` 的会话列表 | 打开选择器时才读取，只读会话索引文件（见第 6.7 节“会话列表”），第一页立刻显示 | Codex 的 `rollout/src/list.rs` |
| 少见语言的语法 | 第一次遇到时才从压缩的完整语法集里解压 | — |
| 图片解码和剪贴板访问 | 第一次粘贴图片时 | — |
| codemode 的白名单 VM、子代理的 VM | 第一次使用时才创建 | — |
| 状态栏里的 git 分支和改动统计 | 第一帧之后异步获取，每轮结束时刷新 | — |
| 模型目录刷新、更新检查 | `ui/ready` 之后在后台进行，先用磁盘缓存 | — |
| git 和包管理相关的代码 | 只在 `mare pkg` 子命令里用到 | — |

**插件的两层结构（照 Neovim 和 Yazi，不需要触发机制）**：

- **入口层，启动时加载，必须很轻**：插件的入口文件只做注册，包括命令、快捷键、事件监听、工具声明（名字、描述、参数 schema）、状态栏 segment。这些注册的处理函数里，只写一行 `require` 去加载真正的实现。对应 Neovim 里 `plugin/` 目录下的入口文件（只定义命令和快捷键，处理函数里才 `require("xxx")`），以及 Yazi 里在配置中按名字绑定插件、真正执行时才加载。
- **实现层，第一次用到时才加载**：放在插件的 `lua/` 子目录下（照 Neovim 的 `lua/` 目录约定），第一次被 `require` 时才读取和编译，结果缓存在 `package.loaded` 里。照 Yazi 的 `yazi-runner/src/loader/loader.rs`：第一次加载时编译，之后把编译结果转成字节码缓存起来（Yazi 缓存在内存里，mare 再照 Neovim 的 `vim.loader` 写进 `~/.cache/mare/luac/`，下次启动也能用）。

```lua
-- plugins/review/init.lua：入口层，启动时加载
return {
  name = "review",
  apply = function(ctx)
    ctx.commands:register("review", {
      description = "Review the current changes",
      run = function(args) return require("review.run")(ctx, args) end,  -- 第一次执行 /review 时才加载实现
    })
  end,
}
-- plugins/review/lua/review/run.lua：实现层，第一次用到时才加载
```

这样做的好处：命令、快捷键、工具从启动起就都在（补全、`/help`、工具声明都完整，请求前缀也稳定），只是实现代码推迟到第一次用的时候才加载，不需要 lazy.nvim 那种触发和重放的机制。内置插件里比较重的那些（compact、shell-mode、图片处理等）照这个结构拆分。

**不能推迟的**：核心插件、主题和快捷键（第一帧要用）、工具声明（第一次请求就要用，而且要保证前缀稳定）。

- **字节码**：内置插件在构建时由 `build.rs` 预编译成字节码嵌进二进制；用户插件和包里的插件，字节码缓存在 `~/.cache/mare/luac/`（照 Neovim 的 `vim.loader`），按修改时间、大小和 mare 的版本判断是否失效；
- **启动耗时分析**：`/profile` 按阶段和插件列出耗时；`mare --startuptime <文件>` 照 Neovim 的同名参数，把时间戳写进文件。

### 3.6 执行边界、失败语义和恢复（核心的不变量）

这一节是核心必须保证的规则，插件、RPC、测试都以它为边界。

#### 一、威胁模型

- **插件是可信的**：插件是用户自己写的、或者自己选择安装的，和用户本人同权限运行，插件自身的代码不做沙箱；
- **要防的是模型发起的工具调用**：模型让工具做的每一件事，都必须经过不可绕开的策略检查；
- 外部进程里执行的工具（MCP server、RPC 宿主注册的工具）不受本机沙箱约束，必须如实声明这一点（见下面第二部分）。

#### 二、不可绕开的策略执行层

- 每一次工具调用都在一个**工具执行上下文**里运行（核心为它打上标记，并且沿着这次调用派生出来的 task 传递下去）；
- 在这个上下文里，`mare.fs`、`mare.proc`、`mare.http`、`mare.net` 的**每一次调用**都由核心按当前的沙箱策略检查（写哪个路径、读哪个路径、连哪个域名、要不要启动进程），不依赖工具插件自觉调用检查接口；任何插件注册的工具都绕不过去。插件在工具调用之外自己做的事不受限制；
- 进程外工具（MCP、RPC 宿主的工具）在声明时标记为 `unconfined`。在 `read-only` 和 `auto` 预设下，调用它们一律需要审批；审批弹窗和状态里写明“这个工具不受本机沙箱约束”；
- **做不到所选的策略就拒绝执行**，并在状态和工具结果里写明是哪一项限制没有生效（照 dsh）。

#### 三、hook 分成两类

| 类别 | 例子 | 出错、超时、断连、返回无效结果时 |
|---|---|---|
| 观察类 | `status/changed`、`agent/turn-end`、日志、通知 | 记日志，照常继续 |
| 策略类 | `tool/before`、审批、RPC 宿主的 `canUseTool` 回调 | **一律按拒绝处理**（fail-closed） |

策略类事件用第 3.2 节的 `policy` 分发：所有监听者都执行，**任意一个拒绝就拒绝**，结果按 `deny` > `ask` > `allow` 汇总。

审批的决定照 Codex 的 `ReviewDecision` 分五种：`allow`（只允许这一次）、`allow_session`（这个会话里同一类调用都允许）、`allow_amend`（允许，并附上一条要持久化的规则 `amendment`）、`deny`（拒绝）、`abort`（拒绝并结束当前这一轮）。前三种在汇总时都算 `allow`，结果里用 `grant` 标明是哪一种；`abort` 算 `deny`，结果里带 `abort = true`。核心只负责传递和上报（`tool/approval-result`、`net/approval-result` 事件），会话内的缓存和规则的持久化由权限插件做；网络主机的会话内缓存在核心里（照 Codex `network_approval.rs` 的 `HostApprovalKey`）。被拒绝的调用绝不自动重跑。

#### 四、工具调用的状态和崩溃恢复

- 每次工具调用在会话里依次记录这几个状态：`prepared`（参数已确定）→ `started`（已经开始执行）→ `completed`（拿到结果）；
- 每个工具声明自己的副作用类型：`read`（只读）、`write`（只改本机文件）、`external`（会影响本机以外的东西，比如 `git push`、调用外部 API）；以及是否 `idempotent`（可以安全重复执行）；bash 默认按 `external` 处理；
- 续接会话时，如果发现停在 `started`、没有 `completed` 的调用：
  - 只读的：标记为“已中断”，可以重新执行；
  - 有副作用、又不是幂等的：标记为 **`outcome_unknown`（结果未知）**，交给模型的说明是“这个调用可能已经执行完了，也可能没有，重新执行之前先检查实际状态”，**绝不自动重放**；
- **落盘失败时**：继续纯对话，但在执行任何有副作用的工具之前停下来，报错并提示用户；
- **同一个会话只能被一个进程写**：打开会话时对会话文件加锁（`flock`）。已经被别的进程打开时，提示用户选择“分叉成新会话”或者“只读查看”，不允许两个进程同时写同一个会话。

#### 五、插件错误、看门狗和热重载

- **保证的范围收窄到**：普通的 Lua 错误被隔离，不影响其他插件和主循环；同步死循环或者长时间不让出的代码，由看门狗（单次回调 10 秒，可以配置）中止；中止后这个插件被标记为出错，在界面上提示；
- **取消**：取消令牌只在 `mare.*` 原语的调用点生效，不配合的纯 Lua 计算靠看门狗兜底；
- **热重载**：
  1. 先 dispose 旧插件：撤销它的注册，**取消它正在进行的工作**（包括它发起的工具调用和后台任务）；
  2. 加载新的定义；加载失败时**回滚到旧定义**，插件保持原来的状态，报告错误；
  3. 依赖它的插件按依赖顺序重载；其中某个失败时，这个插件被标记为失败并报告，其余的照常；
  4. 重载期间到达的工具调用，等重载结束后再执行。

#### 六、第一次请求和数据新鲜度

| 数据 | 第一次请求前要求 | 做不到时 |
|---|---|---|
| AGENTS.md、CLAUDE.md | 每次都重新读（文件很小） | — |
| skills 的名字和描述 | 用磁盘上的索引，但先逐个检查 SKILL.md 的修改时间；有变化的立即重新读 | 读取失败的 skill 跳过，并提示 |
| provider 的认证 | 必须有效；token 快过期时先刷新 | 等待刷新；失败就提示重新登录 |
| `direct` 级别的 MCP 工具 | 等它连上，最多 10 秒（照 pi） | 超时就不带这个 server 的工具发送，并提示 |
| 模型目录 | 用磁盘缓存，后台刷新 | — |

请求一旦开始，这一轮里的后续更新都等到下一轮才生效。

### 3.3 包管理和项目信任（核心）

- **包**就是一个 git 仓库（或者 monorepo 里的一个子目录），里面可以包含 Lua 插件、skills、提示词模板、主题；
- 在 `init.lua` 里声明要装的包，风格参考 lazy.nvim 和 WezTerm 的 `wezterm.plugin.require`：

  ```lua
  mare.packages {
    { "signalridge/mare-plugins", only = { "mcp", "subagents", "todo" } },
    { "someone/mare-foo", rev = "v1.2.0" },
  }
  ```
- `mare pkg sync` 负责安装和更新，`mare pkg upgrade` 升级，具体版本锁定在 `~/.config/mare/mare-lock.json` 里（参考 lazy.nvim 的 `lazy-lock.json` 和 Yazi 的 `ya pkg`）；lock 文件可以和 `init.lua` 一起放进 dotfiles；
- **项目信任**：第一次在某个目录运行时询问是否信任，不信任就不加载该项目的 `.mare/plugins` 和项目级 hook，决定记在 `~/.local/state/mare/trust.json`。

### 3.5 内置插件的分发、覆盖和类型定义（照 Yazi 和 Neovim 的惯例）

- **打包进二进制（照 Yazi 的 preset）**：release 构建用 `include_bytes!` 把 `plugins/*.lua` 和默认 UI 组件编进二进制，安装 mare 就带上了所有内置插件；**debug 构建自动改为从源码目录读取**，改完 `/reload` 立刻生效，不需要额外设置（参考 `YAZI/yazi-macro/src/asset.rs` 的 `plugin_preset!`）。`MARE_DEV_PLUGINS=<目录>` 保留，用来让 release 版本也从磁盘读取。
- **运行时目录（照 Neovim 的 `$VIMRUNTIME`）**：mare 启动时，如果版本变了，就把内置插件的源码和类型定义解压到 `~/.local/share/mare/runtime/`（只读副本）。这个目录只用来阅读和复制，mare 自己仍然从二进制里加载。`mare runtime` 打印这个路径。
- **覆盖（照 Yazi 和 Neovim 的 runtimepath）**：想改某个内置插件，就从运行时目录复制到 `~/.config/mare/plugins/`，改副本即可；同名插件后加载的覆盖先加载的。也可以不复制整个文件，只在 `init.lua` 里覆盖组件的某个方法（第 6.6 节）。
- **类型定义（照 Neovim 的 `runtime/lua/vim/_meta` 和 Yazi 的 `.luarc.json`）**：类型定义文件随运行时目录一起解压到 `~/.local/share/mare/runtime/types/`。用户的 `~/.config/mare/.luarc.json` 里把 `workspace.library` 指向这个目录，写 `init.lua` 和插件时就有补全和检查。`mare init` 生成一份默认的 `init.lua` 和 `.luarc.json`。

### 3.5.1 内置插件全部可以关掉或替换

内置插件只是“默认装好的插件”，和用户插件完全平等，没有任何一个是写死在核心里的。为了保证这一点，内置插件必须遵守三条规则：

1. **没有特权**：内置插件只能使用公开的 `mare.*` 和 ctx 接口（也就是 `types/mare.lua` 里有类型定义的那些），不允许调用任何内部接口。照 Yazi 的 `preset/` 组件和 Neovim 的 runtime 插件：它们用的都是普通插件也能用的 API。这样，内置插件能做到的，用户插件都能做到；
2. **单一职责，靠服务对接**：每个内置插件只做一件事；插件之间只通过服务的接口互相调用，不直接引用对方的内部。关掉或替换一个插件，不会连带弄坏别的。服务的接口写进 `types/mare.lua`，替换实现时有类型可对照；
3. **默认值全部可改**：插件里不写死常量，超时、上限、样式、快捷键都放在 `opts` 里，用户在 `init.lua` 里可以覆盖。

用户有五种定制方式，从轻到重：

| 方式 | 写法 | 参考 |
|---|---|---|
| 改配置 | `mare.plugin("jobs", { wait_timeout_ms = 60000 })` | lazy.nvim 的 `opts` |
| 覆盖局部 | 在 `init.lua` 里覆盖某个组件的方法、某个工具、某个命令或快捷键（第 6.6 节） | Neovim、Yazi |
| 关掉 | `mare.plugin("jobs", { enabled = false })`，或者一次关掉多个：`mare.builtins.disable { "jobs", "shell-mode" }` | lazy.nvim 的 `performance.rtp.disabled_plugins`、Neovim 的 `vim.g.loaded_xxx` |
| 整个替换 | 在 `~/.config/mare/plugins/` 放一个同名插件，或者注册同名服务 | Yazi、Neovim 的 runtimepath |
| 精简模式 | `mare.builtins.profile = "minimal"`：只加载最基本的几个（agent、llm、当前 provider、tools、session、context、ui、statusline、commands、theme-default），其余内置插件全部不加载，需要哪个再用 `mare.builtins.enable { ... }` 打开 | dsh 的 profile 和 bundle |

`provider-faux`（按脚本返回固定响应的假 provider）只用于测试，只在测试构建里打包，不进正式版。

另外提供 `mare --clean`（照 Neovim 的 `nvim --clean`）：不读用户配置、不加载用户插件和包，只用内置插件的默认配置启动，用来排查问题。

### 3.4 核心服务（全部是内置插件）

| 服务 | 职责 |
|---|---|
| `llm` | provider 注册表、模型目录、流式调用的统一接口 |
| `agent` | agent loop：拼请求、调用模型、分发工具调用、处理 steer 和 follow-up 队列、abort |
| `tools` | 工具注册表、参数校验、执行、结果截断 |
| `session` | 会话树（每条消息带 id 和 parent），存储在 JSONL 里，支持续接和分叉 |
| `compact` | 判断什么时候压缩、执行压缩（生成摘要后保留最近的若干轮） |
| `context` | 加载 AGENTS.md 和 CLAUDE.md，拼系统提示词 |
| `commands` | 斜杠命令 |
| `ui` | transcript、输入框、状态栏的默认实现（Lua 那一侧） |

## 4. Provider（参考 pi-ai，按协议实现，不按厂商）

四个 provider 全部内置，开箱即用：

| 插件 | 协议 | 认证 | 归属 | 阶段 |
|---|---|---|---|---|
| `provider-openai` | Responses API | ChatGPT 订阅（Codex OAuth，主力 `gpt-6.1-terra`），或者 API key | **内置** | 一 |
| `provider-anthropic` | Messages API | API key（**Claude 订阅仍然只在 Claude Code 里用**） | **内置** | 二 |
| `provider-openai-compat` | Chat Completions | API key：DeepSeek、Kimi、OpenRouter、本地模型 | **内置** | 二 |
| `provider-google` | Generative AI | API key | **内置** | 二 |

- Codex 订阅和 OpenAI API key 共用 Responses API 的请求格式，只是请求地址、认证方式和几个请求头不同，所以合成一个插件、两种认证方式（参考 pi-ai 的 `openai-responses.ts` 和 `openai-codex-responses.ts`）；
- **传输优先用 WebSocket 长连接**（照 `CODEX/codex-api/src/endpoint/responses_websocket.rs`，jcode 的 `docs/OPENAI_WEBSOCKET.md`）：会话开始时建立并预热一条 Responses WebSocket，之后每轮复用，不用每轮重新握手；连接断开时自动重连，连不上或服务端不支持时退回 HTTP 流式；`[plugins.provider-openai] transport = "auto" | "websocket" | "http"`，默认 `auto`；
- **GPT 系照 Codex 对齐的细节**（参考 `CODEX/core/src/client.rs`、`CODEX/codex-api/src/rate_limits.rs`、`CODEX/core/src/context_manager/normalize.rs`）：
  - `reasoning.summary`、`text.verbosity` 由模型元数据决定，不写死；不发 `service_tier`（不做 `/fast`）；
  - 发请求前清理历史：没有输出的调用补一条 `aborted` 结果，删掉找不到对应调用的输出，去掉不该回传的 item id；
  - 从响应头读取订阅额度（`x-codex-primary-used-percent`、窗口长度、是否触发限额等），交给状态栏显示每周额度；
  - 工具输出的截断按模型元数据走：GPT 系按 token 预算（Codex 给 gpt-5.6 系列的是 10000 token），其他模型照 pi 的 2000 行或 50KB；
- 每个 provider 都是一个 Lua 插件，建在 `mare.http` 的 SSE 原语之上；
- 模型元数据包括上下文窗口、最大输出、reasoning 等级和价格。上下文窗口要填**实测的输入上限**，不要填规格书上的数字（比如 Terra 实测大约 921000）；
- reasoning 等级允许稀疏：模型没有提供的档位，自动夹到最近的一个可用档位。

## 5. 功能清单和归属

三个层次：

- **核心 Rust**：mare 仓库里的 Rust 代码；
- **内置插件**：mare 仓库里的 Lua 插件，打包进二进制，开箱即用；
- **插件仓库**：`signalridge/mare-plugins` 里的 Lua 插件，按需通过包管理安装。

**只先开发核心**，也就是前两层。插件仓库要用到的原语和 UI 组件，由核心提前提供，在下表的“核心要提供”一列里列出。

### 5.1 核心 Rust

| 功能 | 说明 |
|---|---|
| 原语 | 第 3.1 节的全部原语 |
| 插件内核 | ctx、服务、inject、dispose、三种事件分发、热重载 |
| 包管理和项目信任 | 第 3.3 节 |
| TUI | 渲染器、组件、输入框、弹窗、组件区、主题机制、快捷键分发和配置（`/hotkeys`） |
| 会话存储格式 | JSONL 会话树（id 和 parent），支持追加、读取、分叉 |
| 运行模式 | 交互式 TUI、headless（`mare -p`）、JSON 事件流输出；RPC 模式和 ACP 服务（第二阶段）。JSON 事件流（`mare --json`）是稳定的公开契约：第一行是 `session` 记录（`id`、`path`、`cwd`、`model`，调用方据此 `mare -r` 续接）；中间只输出公开事件白名单里的事件（agent 的开始/轮次/流式/消息/工具开始更新结束/结束/错误、审批结果、重试、压缩、后台任务、统一状态、会话切换、模型和用量变化，清单和类型定义在 `mare-protocol` 的 `headless` 模块，`mare rpc schema` 一并导出），插件内部事件不外泄；失败时先输出结构化的 `turn.failed {error}`；最后一行固定是 `settled {text, usage, error}`（照 pi 的 `agent_settled` 和 Codex `exec --json` 的 turn/item 事件） |
| agent 运行器原语 | 在新的 Lua VM 和 task 里跑一个独立的 agent loop，支持等待、取消、事件流。子代理、workflow、团队都建在它上面 |
| 子会话存储 | 子代理的对话存成会话目录下 `agents/` 里的子会话，格式和普通会话相同，共用读写、flock 和索引；正在写入的子会话也能被 transcript 浮层实时打开（第 5.12 节） |
| 白名单 Lua VM | 一个独立的 Lua VM，只开放指定的函数，给 codemode 用 |
| 进程沙箱选项 | `mare.proc.spawn` 支持 macOS seatbelt 配置（第二阶段） |
| 终端输入：Kitty 键盘协议 | 在 Ghostty、kitty、WezTerm 里启用增强的键盘协议，Shift+Enter 等组合键可用；不支持的终端自动退回（pi） |
| 终端能力表和自动降级 | 照 jcode 的 `docs/TERMINAL_CAPABILITIES.md`：按终端记录是否支持真彩色、256 色、emoji 宽度、Kitty 键盘协议、bracketed paste、同步输出，以及已知的怪毛病（比如 macOS Terminal.app 在 Tahoe 之前不支持真彩色、emoji 只占 1 格）；启动时先查表，再用运行时查询（DA1、OSC 11、`CSI ? u`）核对，结果决定颜色、图标和键盘协议的降级；`mare doctor` 报告当前终端的情况 |
| 按键冲突提示 | 照 jcode 的 `docs/KEYMAP_CONFLICTS.md`：已知会被终端或系统抢走的组合键写成表（比如 Ghostty 的 `Ctrl+Tab`、macOS 的 `Cmd+Space`），用户绑定的键和表冲突时，启动时提示一次，`mare doctor` 和 `?` 按键菜单里标出来，给出改绑或改终端配置的办法 |
| 图片输入原语 | 读取剪贴板里的图片、识别拖入的图片路径、缩放和编码；输入框里显示为附件标签（pi、dsh、Kimi、Codex） |
| 外部编辑器 | 暂停 TUI，用 `$EDITOR` 打开当前输入，保存退出后回填（pi、Kimi、Codex），默认绑定 Ctrl+G |
| 终端通知原语 | 发送 OSC 9 或响铃；跟踪终端是否失焦，可以设成只在失焦时通知（Codex、Kimi） |
| CLI 参数和管道输入 | `--model`、`--thinking`、`-c`（续接最近的会话）、`-r`（选择会话续接）、`--tools`、`--append-system-prompt`、`--no-session`；管道输入作为提示，输出不是终端时自动切到 headless，`@文件` 作为附件（pi） |
| `mare doctor` | 检查配置、登录状态、provider 连通性和插件加载错误；插件可以通过 `doctor` 事件补充自己的检查项（Kimi、jcode） |
| `mare runtime`、`mare init` | 打印运行时目录；生成默认的 `init.lua` 和 `.luarc.json`（第 3.5 节） |
| 注入环境变量 | 工具和 hook 运行时自动带上 `MARE_SESSION_ID`、`MARE_MODEL`、`MARE_EFFORT`、`MARE_CWD`（pi） |
| 会话格式版本和迁移 | 会话文件带格式版本号；读到旧版本时按迁移链升级，迁移前先备份（dsh） |
| 崩溃安全的存储 | 模型请求和有副作用的工具调用之前，会话先落盘（追加写入加 fsync）；崩溃或被杀后用 `-c` 可以接着这一轮继续（dsh） |
| 工作区目录列表 | 核心维护当前会话的工作区目录（默认只有 cwd），`@` 补全、项目信任和工具的路径提示都以它为准，供 `/add-dir` 使用（Kimi、Codex） |
| 日志和崩溃记录 | 日志写进 `~/.local/state/mare/log`；panic 时保存崩溃报告（版本、最近的事件、堆栈）（pi） |

### 5.2 内置插件（mare 仓库，打包进二进制）

| 插件 | 来源 | 阶段 |
|---|---|---|
| `agent`：agent loop、steer 和 follow-up 队列、abort | pi、dsh | 一 |
| `llm`：provider 注册表、模型目录、thinking 等级、请求重试 | pi-ai、dsh | 一 |
| `provider-openai`：Responses API，ChatGPT 订阅 OAuth 或 API key | pi-ai | 一 |
| `provider-anthropic`：Messages API，API key | pi-ai | 二 |
| `provider-openai-compat`：Chat Completions（DeepSeek、Kimi、OpenRouter、本地模型） | pi-ai | 二 |
| `provider-google`：Generative AI，API key | pi-ai | 二 |
| `tools`：read、write、edit（hashline，见第 5.4 节）、bash、ls，工具超时（不做“先读后改”保护，和 pi、Codex 一致）。grep、find 不内置，由用户自己注册（见第 5.6 节） | pi、dsh、oh-my-pi | 一 |
| `tools-apply-patch`：Codex 的 `apply_patch` 格式，GPT 系模型默认使用。照 Codex 声明成 freeform 自定义工具（`type: "custom"`，带 lark 语法，补丁原文直接写，不套 JSON；参考 `CODEX/core/src/tools/handlers/apply_patch_spec.rs` 和 `apply_patch.lark`），provider 要支持 `custom_tool_call` | Codex | 一 |
| `session`：保存、续接、`/tree`、`/fork`、`/clone`、`/new`、`/resume`、`/name` | pi | 一 |
| `context`：AGENTS.md、CLAUDE.md、skills | pi、dsh | 一 |
| `file-ref`：输入框里 `@` 补全文件 | dsh | 一 |
| `compact`：自动和 `/compact` 手动压缩、超长工具输出裁剪 | pi、dsh | 二 |
| `usage`：token 和费用统计 | pi、dsh | 一 |
| `statusline`：模型、effort、上下文用量、git 分支、费用 | — | 一 |
| `commands`：`/model`、`/thinking`、`/reload`、`/hotkeys`、`/quit` 等基础命令 | pi | 一 |
| 默认主题 | — | 一 |
| `shell-mode`：输入框里 `!命令` 直接执行；`!!命令` 执行但不把输出放进上下文 | pi、Kimi、Codex、jcode | 一 |
| `tools` 增补：命令前置准备（shell 路径、每条命令前执行的准备命令，比如激活 mise、direnv，对 bash 和 `!` 都生效）；工具并行执行（每个工具声明自己是只读还是写入，只读的并行，写入的串行，同一文件的修改排队） | pi、dsh | 一 |
| `agent` 增补：`agent/turn-stopping` 事件（bail 模式），插件可以阻止本轮结束、让 agent 继续，goal 和 Ralph 循环依赖它 | dsh | 一 |
| `llm` 增补：在 `init.lua` 里定义模型，`mare.model{...}` 新增或覆盖模型参数，`mare.provider(name, { base_url = ... })` 只改地址走代理；API key 可以写成环境变量或命令（比如 `{ cmd = { "gopass", "show", "-o", "..." } }`） | pi | 一 |
| `notify`：一轮结束或需要你回应时发终端通知 | Codex、Kimi | 一 |
| 图片输入：Ctrl+V 粘贴图片、拖入图片，`read` 读取图片文件，provider 按各自的格式发送 | pi、dsh、Kimi、Codex | 一 |
| `session` 增补：放弃分支时自动总结（用 `/tree` 切走时把被放弃的那一支总结后带过去）；`/archive`、`/delete`、`/label`（给会话树节点打标签） | pi、Codex、jcode | 二 |
| `/add-dir`：把另一个目录加入工作区 | Kimi、Codex | 二 |
| `jobs`：后台任务，照 dsh 的 `jobs/jobs`、`jobs/tool-jobs`、`shell/tool-bash` 实现，设计见第 5.7 节 | dsh | 二 |
| `/debug`：查看日志和最近的崩溃记录 | pi | 二 |
| `status`：统一的 agent 状态，以及 Lua、shell、RPC 三种回调，设计见第 5.10 节 | herdr、Claude Code 的 hook | 二 |

### 5.3 插件仓库（mare-plugins，之后再开发）

| 插件 | 来源 | 核心要提供 |
|---|---|---|
| `mcp`：stdio 和 HTTP、`/mcp` 管理 | pi、dsh | http/sse、proc、一次性本地回调监听 |
| `hooks`：兼容 Claude Code / Codex 格式的 shell hook（复用 herdr 状态 hook） | dsh | proc、事件 |
| `subagents`、`subagents-fork` | dsh | agent 运行器原语 |
| `workflow`：多代理编排。模型写 Lua 编排脚本（agent / parallel / pipeline / phase），运行时确定性执行；单层扇出也用它写，不另做 swarm 工具或命令。设计见第 5.12 节 | dsh（机制、接口、记录）、Kimi（终端进度面板） | agent 运行器原语、白名单 VM、组件区可用高度、子会话存储 |
| `team`：子代理之间共享的任务板 | dsh | agent 运行器原语 |
| `codemode`：模型写 Lua 脚本批量调用工具 | pi、dsh | 白名单 VM |
| `todo`、`plan-mode`、`ask-user`、`goal` | dsh | 组件区、弹窗和选择列表组件 |
| `bash-persistent`：照 dsh 的 `shell/tool-bash-persistent`，基于 `terminal` 服务开一个持久的交互式 bash，cwd、环境变量、函数在多次调用之间保留；每个 agent 各自一个 shell，命令按顺序执行 | dsh | PTY、`terminal` 服务 |
| `web`：搜索和抓取 | dsh | http |
| `lsp` | dsh | proc（JSON-RPC over stdio） |
| `repeat-guard`：重复调用提醒 | dsh | 事件 |
| `spill`：超长输出存成文件、按需读取 | dsh | fs |
| `image-offload` | dsh | 事件 |
| `turn-changes`、`undo`：每轮改动摘要和撤销（基于 git 快照） | dsh、Codewhale | proc |
| `permissions`：沙箱加审批两层，预设 `read-only` / `auto` / `full-access`，照 dsh 和 Codex，设计见第 5.9 节（内置插件，默认启用） | dsh、Codex | 进程沙箱选项、`tool/before`（bail）、`ui.confirm`、RPC 回调 |
| `session-title`：自动标题 | dsh | llm |
| `session-export`：`/export`、`/copy`、`/import` | pi | fs |
| `session-search` | dsh | store |
| `prompt-templates` | pi | commands |
| `time-context` | dsh | 事件 |
| `model-router`：虚拟模型 | pi | llm |
| `model-cycle`：常用模型快捷切换 | pi | 快捷键 |
| `presets`：系统提示词、模型、工具的预设组合 | dsh | — |
| `btw`：不打断主任务的旁支提问 | dsh、pi-btw | llm、弹窗 |
| `schedule`：定时任务（mare 运行期间有效） | dsh | task 定时器 |
| 其他主题 | pi | 主题机制 |
| `peers`：会话之间发消息、查看忙闲、空闲通知，设计见第 5.11 节 | Claude Code、jcode、dsh | RPC 通过本机 socket 提供、`mare.net.unix.listen`、`status` |
| `compact-remote`：用 OpenAI provider 时，先调用 `/responses/compact` 做服务端压缩，失败再交回内置的本地摘要（参考 `CODEX/core/src/compact_remote.rs`、`CODEX/codex-api/src/endpoint/compact.rs`）；作为插件覆盖内置的 `compact` 服务 | Codex | http/sse |
| `terminal`：照 dsh 的 `terminal/terminal`（服务）、`terminal/terminal-bash`（后端）、`experimental/tool-terminal`（工具）。会话只属于创建它的 agent。六个工具：`terminal_open`、`terminal_send`（写入文字，可以带回车；等到输出稳定再返回，或者转成后台任务）、`terminal_read`（分页读取已有输出，不发送输入）、`terminal_signal`、`terminal_close`、`terminal_list`。用来操作 REPL、调试器这类交互式程序 | dsh | proc（PTY） |
| `review`：`/review` 开一个只读的一次性会话，审查当前改动或某个提交 | Codex、jcode | agent 运行器原语 |
| `terminal-image`：在终端里显示图片和 Mermaid 流程图（kitty、iTerm2、sixel 协议，不支持时只显示路径），插件仓库以后再做 | jcode（`jcode-terminal-image`、`jcode-tui-mermaid`） | 终端能力表、组件 `render` |
| `diff`：`/diff` 显示整个工作区的 git diff（含未跟踪文件） | Codex | proc |
| `init-agents-md`：`/init` 分析代码库，生成 AGENTS.md | Kimi、Codex | llm |
| `ralph`：照 dsh 的 `tool-ralph`，做成一个工具，参数是固定的目标和最大轮数（默认 256）。每轮新开一个不继承任何上下文的子 agent，它只能看到目标、当前轮次和上一轮的结构化交接报告（状态是继续、完成或受阻，加上摘要、证据、下一步、受阻原因，大小有上限），工作区本身就是跨轮次的记忆；状态为完成、受阻，或者达到轮数上限时停止。用一段固定的 workflow 脚本实现，模型只提供数据，改不了循环本身；只在用户明确要求时使用 | dsh | agent 运行器原语、`workflow` 插件 |
| `update-check`：启动时检查有没有新版本 | pi、Kimi、Codex | http |

不做：分享链接（`/share`）、Web UI，以及 dsh 里所有 Web、客户端、桌面端相关的插件。第二次调查时也决定不做：续接时恢复原来的目录和模型、缓存预热、`/fast` 服务层级、按 thinking 等级调采样参数、委托给 Claude Code 或 Codex 的子代理、每个会话一个 worktree、从 Claude Code 或 Codex 导入。

### 5.4 编辑方式：hashline 加按模型选择

**hashline**（Can Bölük 的“The Harness Problem”，2026 年 2 月，最早在 oh-my-pi 里实现）：

- `read` 返回的每一行带一个很短的内容哈希作为锚点，比如 `12:a3|    let x = 1;`；
- `edit` 不需要模型原样复述旧文本，只要引用锚点：“把 `12:a3` 到 `15:f0` 换成……”，或者“在 `20:9c` 之后插入……”；
- 执行前校验锚点的哈希。不匹配说明文件在读取之后被改过，直接拒绝并要求重读。这是 edit 自己的校验，不需要另外的“先读后改”保护；
- 公开测试里，16 个模型中有 14 个用 hashline 比用 patch 格式成功率更高，大多数模型持平或优于字符串替换，输出 token 也普遍减少（因为不用再复述旧文本、少了失败重试）。

**按模型选择编辑工具**：

| 模型 | 默认编辑工具 | 理由 |
|---|---|---|
| GPT 系（包括 Terra） | `apply_patch` | 这些模型专门针对 `apply_patch` 格式训练过；在同一测试里，GPT 的 Codex 模型用 hashline 只比 patch 略好，token 反而更多 |
| 其他模型 | hashline `edit` | 对通用模型提升最明显 |

两种工具都是插件，`[plugins.tools] edit_mode = "auto" | "hashline" | "apply_patch" | "replace"` 可以手动指定。实测哪个更好，就按哪个调整默认值。

### 5.5 上下文和 token 节省（照 pi 的做法）

pi 每轮发出去的上下文明显比 Claude Code、Codex 少，靠的是下面这些做法，mare 全部照搬：

| 做法 | 具体规则 | 归属 |
|---|---|---|
| **精简的系统提示词** | **组装机制照 dsh**：系统提示词由各插件贡献的“段落”按顺序拼成，每段带一个顺序号，可以按 agent 覆盖，也可以整体替换（参考 `DSH/core/system-prompt`）。**内容照 pi**：基础段落只写必要的规则，不堆示例和长篇说明，工具描述保持简短（参考 `PI/coding-agent/src/core/system-prompt.ts`）。会变化的运行时信息（时间、git 状态等）放在最后，或者作为消息追加，不插在稳定内容的中间。允许按模型族追加专门的段落（比如 GPT 系加上 `apply_patch` 的用法说明） | 内置 `context` |
| **工具精而不缺** | 内置 5 个工具（read、write、edit、bash、ls），每个描述控制在几行以内；grep、find 由用户自己注册，其余工具（web、todo、子代理、MCP 等）由插件按需加入。工具声明在会话中途保持不变，能命中缓存，所以数量适中的代价很小；真正省 token 的是输出截断，而不是把工具砍到最少 | 内置 `tools` |
| **工具输出截断** | 默认最多 2000 行或 50KB，超出部分保留开头和结尾，中间标注省略了多少；单行搜索结果最长 500 字符（参考 `PI/coding-agent/src/core/tools/truncate.ts`） | 内置 `tools` |
| **完整输出可以按需取回** | 被截断的完整输出存成文件，只给模型一个路径，需要时再读 | 插件 `spill` |
| **skills 按需加载** | 系统提示词里只放每个 skill 的名字和一句描述，模型判断需要时才读取完整的 SKILL.md；`/skill:名字` 可以强制加载 | 内置 `context` |
| **MCP 工具分级暴露** | 每个 server 设一个暴露级别：`direct`（像内置工具一样声明）、`deferred`（先不声明，用 `tool_search` 找到后才加入）、`codemode`（默认，只能在 codemode 脚本里调用，不占工具声明）、`hidden`（不可用）；系统提示词里每个 server 只占一行描述（参考 `PI/coding-agent/docs/mcp.md` 的 “Control tool exposure”） | 插件 `mcp` |
| **对缓存友好** | 会话中途尽量不改系统提示词和工具声明，保持请求前缀稳定，提高 prompt cache 命中率；**不承诺永远不变**：工具列表确实需要变化时（比如 `deferred` 级别的 MCP 工具被加载），只在两轮之间生效，接受缓存失效一次，并记进 `/profile`；需要补充的信息（比如新连上的 MCP server）作为一条新消息追加，不改动之前的内容；compaction 的摘要请求不写缓存 | 内核约定，所有插件遵守 |
| **分叉代替压缩** | 走偏了就用 `/tree`、`/fork` 从之前的某条消息分出新分支，而不是把错误的尝试留在上下文里再压缩 | 内置 `session` |
| **hashline 编辑** | 不需要模型复述旧代码，省输出 token，也少了失败重试 | 内置 `tools` |
| **codemode** | 批量调用工具时只把脚本的最终输出交给模型，中间结果不进上下文 | 插件 `codemode` |
| **结构化 compaction** | 摘要用固定的结构，累计记录读过和改过的文件；一轮对话在中途被截断时，单独处理这一轮的前半部分（参考 `PI/coding-agent/docs/compaction.md`） | 内置 `compact` |

### 5.6 用户自定义工具

内置工具只有 read、write、edit、bash、ls。其余工具（包括 grep、find）由用户在 Lua 里自己注册，有两种写法：

**写法一：`mare.tool.command`**，用来包一层现成的命令，几行就写完。调用时按参数填好命令模板并执行，输出走统一的截断规则：

```lua
mare.tool.command {
  name = "grep",
  description = "Search file contents with ripgrep. Returns matches with hashline anchors.",
  command = { "rg", "--line-number", "--no-heading", "--max-columns=500", "{pattern}", "{path}" },
  params = { pattern = { type = "string", required = true }, path = { type = "string", default = "." } },
  anchors = true,  -- 把 path:line 形式的结果转成带 hashline 锚点的行，模型可以直接拿去 edit
}

mare.tool.command {
  name = "find",
  description = "Find files by name with fd.",
  command = { "fd", "--type", "f", "{pattern}", "{path}" },
  params = { pattern = { type = "string", required = true }, path = { type = "string", default = "." } },
}
```

**写法二：`ctx.tools:register`**，写在插件里，适合需要自定义逻辑的工具。宿主提供 `mare.text.hashline_anchor(path, line)` 等原语，自己写的工具也能输出 hashline 锚点。

两种写法注册的工具和内置工具完全平等：同样有超时、截断、UI 显示。同名注册会覆盖内置工具，`mare.tools.disable { "ls" }` 可以关掉某个内置工具。

### 5.7 后台任务（内置，照 dsh）

**分工**：进程和输出缓冲是 I/O 密集的部分，放在 Rust 原语里；任务的归属、编号、工具、完成通知这些功能逻辑，放在内置的 Lua 插件 `jobs` 里。输出不会逐块进入 Lua。

**Rust 原语（扩展 `mare.proc`）**：
- 启动进程时附带一个有上限的环形缓冲（默认每个任务 1MB），stdout 和 stderr 分块存放，每一块记录绝对字节偏移；
- 两种读法：带游标的读取（读过的不再返回，给模型用）和不消耗游标的读取（给 UI 实时显示用），照 dsh 的 `readAt`；
- 等待结束（带超时和取消令牌）、按进程组结束进程、查询状态；
- 输出被环形缓冲挤掉时，下一次读取要提示“有多少字节已经丢弃”。

**内置插件 `jobs`**（照 `DSH/jobs/jobs` 和 `DSH/jobs/tool-jobs`）：
- 任务 id 是 `<类型>-<16 位十六进制>`，比如 `bash-3f9c…`；任务只属于启动它的 agent，别的 agent（包括子代理）不能读也不能停；每个 agent 同时运行的任务数有上限；
- 三个工具，名字、参数和行为照抄 dsh：
  - `job_output(job_id, wait?, timeout_ms?)`：只返回上次读取之后的新输出，最后一行是 `[status: ...]`；默认不阻塞；`wait = true` 时最多等 `timeout_ms`（默认 30 秒，上限 600 秒），**用户一插话就提前返回**，任务继续运行；
  - `job_list()`：每行一个任务，格式是 `<id> [<类型>] <状态> — <说明>`；
  - `job_kill(job_id, reason?)`：请求结束，进程真正停下后状态变为 `killed`；
- **完成通知**：任务结束时，给所属 agent 发一条“后台任务 <id> 已结束”的通知。输出不超过 2KB 就直接附在通知里，否则提示用 `job_output` 读取。agent 正忙时，通知插进它的下一步，几个任务同时结束只占一步；agent 空闲时，**唤醒它开始新的一轮**。模型已经自己读到结果、或者是模型自己 kill 掉的任务，不再重复通知。连续唤醒次数的上限默认不设（和 dsh 一致），可以在 `init.lua` 里设置；
- 任务的开始和结束都记进会话；mare 退出时，后台进程随进程组一起结束；续接会话时，没结束的任务标记为“已中断”。

**内置的 bash 接入 `jobs`**（照 `DSH/shell/tool-bash`）：
- 每条命令从开始就登记成一个任务；
- 新增参数 `run_in_background`：立即返回任务 id；
- 前台命令最多等 `timeout_ms`（默认 120 秒，上限 600 秒）。**超时不杀进程，而是转成后台任务**，返回 `[still running after <N>ms; moved to background job <id>]`，再附上到目前为止的输出；之后用 `job_output` 接着读；
- 工具调用本身被取消（按 Esc）时，结束这个任务；被用户从界面上停掉时，结果里写明 `[stopped: <原因>]`；
- 参数里的 `description`（5 到 10 个词的动宾短语）放在 `command` 前面，用于界面上的显示。

**UI**（照 Claude Code 和 Kimi Code）：有后台任务在运行时，输入框上方显示一个任务组件（数量、名称、已运行时长）；`/jobs` 打开任务列表，可以查看输出或结束任务。

**以后复用**：插件仓库里的子代理、`terminal` 也登记成任务，共用这套 id、归属和完成通知（dsh 就是这样）。

### 5.8 双向 RPC（让其他语言和程序拥有 SDK 同等的能力）

不提供任何语言的 SDK，**RPC 就是 mare 对外的唯一编程接口**。参考 pi 的 `PI/coding-agent/docs/rpc.md`、`rpc-commands.md`、`rpc-extension-ui.md`，Codex 的 `CODEX/app-server-protocol`，以及 Kimi Code 的 `KIMI/apps/kimi-code/src/tui/reverse-rpc`。MCP server 模式暂时不做，以后需要时建在这套 RPC 之上。

**传输**：`mare --rpc` 启动后，通过 stdin/stdout 收发 JSONL，每行一条 JSON-RPC 2.0 消息（请求、响应、通知）。只与启动它的父进程通信，不开端口，不需要额外的授权配置。日志写进日志文件，绝不写到 stdout。

**一、宿主调用 mare**

| 方法 | 作用 |
|---|---|
| `initialize` | 握手：交换协议版本和能力列表；宿主声明自己支持哪些回调（工具、hook、界面） |
| `session.new` / `session.resume` / `session.fork` / `session.list` | 会话管理 |
| `prompt` | 发送一条消息，支持附件（文件、图片）；返回这一轮的 `turnId` |
| `session.messages` / `session.entries` / `models.list` | 读取当前对话、会话的全部条目（树）和当前叶子、可用模型 |
| `steer` / `follow_up` / `abort` | 插话、排队、中断 |
| `options.get` / `options.set` | 读写选项（相当于 `mare.o.xxx`），包括模型和 effort |
| `command.run` | 执行斜杠命令 |
| `state.get` | 当前状态：会话、模型、用量、是否正在运行、后台任务 |
| `compact` | 触发上下文压缩 |
| `shutdown` | 正常退出 |

**二、mare 推送给宿主的通知**：事件流，格式和 headless 模式的 JSON 事件完全一致，包括会话和轮次的开始与结束、流式文本、reasoning 摘要、工具调用的开始、更新和结束、后台任务、用量、错误。宿主可以用 `events.subscribe` 只订阅自己关心的事件类型。每条事件都带 `sessionId`、`turnId`（和 `prompt` 返回的一致）和按连接严格递增的 `seq`。

**三、mare 回调宿主（这是 SDK 能力的关键）**

| 回调 | 作用 | 对应的 SDK 能力 |
|---|---|---|
| `tools.register`（宿主调用）加 `tool.call`（mare 回调） | 宿主用自己的语言定义工具：先注册名字、描述和 schema，模型调用时 mare 转发给宿主执行、等结果。和内置工具完全平等 | Claude Agent SDK 的自定义工具 |
| `hooks.subscribe`（宿主调用）加 `hook.call`（mare 回调） | 宿主订阅内核的事件（比如 `tool/before`、`request/build`、`agent/turn-stopping`），mare 按插件内核同样的规则等待宿主的结果：bail 是第一个返回值生效，waterfall 是依次改写 | Claude Agent SDK 的 hooks |
| `approval.request`（mare 回调） | 工具调用或网络主机需要审批时发给宿主（宿主在 `initialize` 声明 `capabilities.approvals`，只限主连接）：带调用 id、工具、命令或 diff、主机、工作目录、理由；宿主回答上面五种决定之一；超时、断连、无效回答都算拒绝 | Codex 的 `item/*/requestApproval`、dsh 的 `approval/request` |
| `ui.select` / `ui.input` / `ui.confirm` / `ui.notify`（mare 回调） | 插件或 agent 需要交互时，转发给宿主显示 | pi 的 `rpc-extension-ui`、Kimi 的 reverse-rpc |

- 回调都有超时（默认 30 秒，可以用选项调整）；宿主没响应、或者没有声明支持某种回调时，按默认行为处理：工具返回错误，hook 视为不干预，界面类调用取消；
- 宿主注册的工具和 hook 归属于这次 RPC 连接，断开时自动撤销（复用插件内核的 ctx 和 dispose）。

**四、协议定义和兼容**

- 照 Codex 的 `app-server-protocol`：协议的所有类型集中在一个 crate 里（`mare-protocol`），从 Rust 类型自动导出 JSON Schema；
- 协议带版本号，`initialize` 时协商；只做向后兼容的改动：新增字段和方法可以，删除或者改名必须升主版本；
- schema 做快照测试，协议被悄悄改动时测试失败；
- `mare rpc schema` 打印当前协议的 JSON Schema，其他语言可以照着写客户端，或者自动生成。

**五、测试**：一个最小的 Python 示例客户端放进测试目录，覆盖启动、发消息、收事件、注册工具并被调用、hook 拦截、中断这几步，同时当作集成测试。

### 5.9 权限插件 `permissions`（内置插件，默认启用；两层：沙箱加审批；沙箱实现照 dsh，功能照 dsh 和 Cursor CLI）

Rust 核心里没有权限逻辑，权限是一个 Lua 插件，但**随二进制内置、默认启用**，默认预设 `auto`（第 1 节的例外）。可以在 `init.lua` 里禁用或替换；禁用后 mare 的行为等于 `full-access`，状态栏胶囊显示 `FULL`，每次启动提示一次。插件只用公开接口实现：进程沙箱选项（核心原语）、`tool/before`（bail）、`ui.confirm`、RPC 回调、会话记录。原来单独的 `sandbox` 插件并进这里。

#### 一、两层

1. **沙箱**，实现照 dsh（`DSH/sandbox/sandbox`、`sandbox-local`、`sandbox-policy`、`fs-sandbox`、`bash-sandbox`）：
   - **后端**照 `sandbox-local`：Linux 依次尝试 bubblewrap 和 Landlock，有多个可用时各探测一次，选第一个能用的并缓存结果；macOS 用 Seatbelt，配置是“默认允许，`deny file-write*`，再按白名单放开写入”，所有路径先解析成真实路径（Seatbelt 按真实路径匹配，`/tmp` 实际是 `/private/tmp`）；bubblewrap 的配置是只读的宿主根目录、新的 `/dev`、私有 PID 命名空间里的 `/proc`，`workspace-write` 下再加一个临时的 `/tmp` 和可写目录的绑定；
   - **没有可用的后端就直接失败**（`SANDBOX_UNAVAILABLE`），命令绝不在没有沙箱的情况下悄悄执行；
   - **每次调用如实报告执行情况**：`full` 表示承诺的限制全部生效，`partial` 表示只生效了一部分（比如较旧内核上的 Landlock）；**区分“沙箱本身启动失败”和“命令被沙箱拒绝”**，两者的错误标记不同，不会把坏掉的沙箱当成被拒的命令；
   - **策略跟着每次调用走**，不是全局固定的：越出沙箱后重试，是一次新的调用，带着更宽的策略，只对这一次生效；
   - 额外的可写目录必须是真实存在的绝对路径；不存在的路径、文件、符号链接（包括两次调用之间被换成符号链接的目录）都拒绝；
   - **授予 `.git` 目录写权限要谨慎**（照 dsh 的提醒）：这等于允许修改 git hooks 和配置，而它们之后会在沙箱外被 git 执行；
   - bash、文件工具、终端共用同一个档位；每个会话可以单独切换档位，切换记进会话日志，从下一次调用开始生效，重启和续接后保留；
   - **网络**：dsh 的沙箱只管文件，不管网络。网络按域名放行的功能照 Cursor CLI 的 `sandbox.json`，实现参考 Codex 的 `network-proxy`（见第四部分）；
2. **审批**（dsh 的 `user-approval`；Codex 的 `approval_policy`）：只在越出沙箱时问你。

#### 二、三个预设（照 dsh 的 `permission-presets`；名字照 Codex 的 `approval-presets`：`read-only` / `auto` / `full-access`，对应 dsh 的 `read-only` / `workspace-write` / `danger-full-access`）

| 预设 | 沙箱 | 什么时候问 |
|---|---|---|
| `read-only`（胶囊 `READ`） | 只能读 | 写文件、联网都要问 |
| `auto`（默认值，胶囊 `AUTO`） | 只能写工作区目录和临时目录，可以联网（网络可以单独关掉，照 Codex 的 `network_access`） | 只在模型申请越出沙箱时问 |
| `full-access`（胶囊 `FULL`） | 不限制 | 从不问（等于 Codex 的 `full-access`、Claude Code 的 `--dangerously-skip-permissions`） |

- **`custom`**（照 dsh）：用户在 `init.lua` 里单独调了沙箱或审批、和三个预设都对不上时，胶囊显示 `CUSTOM`，`/permission` 里标出当前不属于任何预设；可以从 `custom` 切到预设，但不能选择 `custom`。
- **不信任的项目默认 `read-only`**：在没有被信任的目录里（第 3.3 节的项目信任），会话的初始预设是 `read-only`，不管配置的默认值是什么；信任之后下一个会话按配置的默认值。防止陌生仓库里的内容诱导 agent 改文件。
- **首次使用说明**：第一次启动时用一行提示当前预设和 `/permission` 的用法；第一次切到 `full-access` 时确认一次。

切换：`/permission` 选择，命令行 `--permission <预设>`，`--yolo` 是 `--permission full-access` 的简写（会话里 `/yolo` 同理），RPC `options.set`（照 Cursor CLI：权限和模式切换分开，`Shift+Tab` 留给 plan 模式插件）；连续批准三次同类申请时，提示要不要切到更宽松的预设（照 Cursor CLI）；审批弹窗里可以直接把某个 MCP 工具加进白名单（照 Cursor CLI）；状态栏显示当前预设的徽标（照 Kimi Code）。预设名不用 `safe`（只读不等于没有风险）和 `yolo`（俚语，给别人用不够清楚），也不用 `plan`（会和 plan 模式重名）。

#### 二点五、告诉模型当前的沙箱（照 dsh 的 `sandbox-policy`）

在系统提示词的运行时信息里写明当前档位和可写目录，并且**明确告诉模型：不要因为沙箱的限制就放弃一个必要的修改，先正常调用工具，被拒绝时再按提示申请**。dsh 实测过，如果只说“当前是只读”，有相当一部分任务里模型连一次工具都不调用（dsh 记录的是 12 次里有 5 次）。改动这段提示词的措辞后，要用“先被拒绝、再申请”的任务实测一遍。

#### 三、申请越出沙箱（流程照 dsh 的 `bash-sandbox`，粒度照 Cursor CLI）

- **允许在执行之前申请**：模型预判一条命令需要更多权限时（比如 `git push` 需要联网），可以在调用时直接带上申请的范围和理由，先问用户，批准后再执行；
- **申请的范围按需要分开**（照 Cursor CLI 的 `required_permissions`）：`network`（只联网，可以再指定域名）、`write:<路径>`（只写某个路径）、`all`（完全不受限）；批准时**只放宽申请的那一项**；
- **档位只能往更宽的方向申请**（照 dsh 的 `escalation.ts`）：`read-only` 可以申请到 `workspace-write` 或者 `danger-full-access`，`workspace-write` 只能申请到 `danger-full-access`；申请和当前相同的档位直接执行，不用审批；申请更窄的档位视为无效；模型用 `sandbox_permissions` 加 `justification` 两个参数提出申请，缺一个就无效；
- **被拒绝时的标记**（照 dsh）：工具结果里写 `[sandbox: file access denied under <档位> mode]`，只有当前组合支持越出沙箱时，才附上申请的提示；
- **执行之后的提示要有证据**：只有拿到可靠的拒绝证据时（核心策略层记录的被拒路径、网络代理记录的被拒域名），才在结果里给出针对性的提示，附上被拒的路径或者域名；拿不到证据的失败（比如命令自己报了 permission denied），只说明“可能和沙箱有关，原因不确定”。不在每次失败后都提示，避免模型养成一上来就申请 `all` 的习惯（Cursor CLI 的教训）；
- **绝不自动重试**：被拒之后由模型决定是否申请、重跑；重跑之前提醒模型“这条命令可能已经执行了一部分，先检查实际状态”；
- 弹窗显示命令、申请的范围、理由、工作目录。选项：`y` 允许这一次 / `a` 这个会话里同一类调用不再问 / `A` 以后都不问 / `n` 拒绝，可以附一句原因，原因会交给模型；还可以“拒绝并结束这一轮”。这几个选项对应核心的审批决定 `allow` / `allow_session` / `allow_amend` / `deny` / `abort`（第 3.6 节第三部分）；
- 谁来回答：TUI 弹窗 → RPC 宿主（`ui.confirm` 回调）→ 都没有时拒绝（照 dsh：没人能回答就拒绝）；回调超时、断连、返回无效结果都按拒绝处理（第 3.6 节第三部分）；headless 模式下默认拒绝，除非用 `--permission full-access`（或 `--yolo`）；
- 等待审批时发终端通知（照 Codex、Kimi、Claude Code）；连续批准三次同类申请时，提示要不要切到更宽松的预设（照 Cursor CLI）。

#### 四、沙箱的细节配置

```lua
mare.plugin("permissions", {
  preset = "auto",
  -- 额外的可写目录（照 Codex 的 writable_roots）：避免 cargo build、npm install 这类正常操作也要问
  writable = { "~/.cache", "~/.cargo", "~/.npm", "~/.local/share/mise" },
  -- 额外的只读目录（照 Cursor CLI 的 additionalReadonlyPaths）：工作区以外、需要读但不该写的地方
  readable = { "~/.m2", "~/go/pkg" },
  -- 网络按域名放行（照 Codex 的 network-proxy 和 Cursor CLI 的 sandbox.json）
  network = {
    default = "deny",
    allow = { "github.com", "*.github.com", "registry.npmjs.org", "crates.io", "*.crates.io" },
    deny = {},
    allow_local = false,   -- 默认禁止访问本机和内网地址，需要时显式放行
  },
})
```

- **网络的实现照 Codex 的 `CODEX/network-proxy`**：mare 在本机起一个 HTTP 加 SOCKS5 代理，沙箱里的命令只能连到这个代理，代理按域名白名单放行；域名支持 `*.example.com` 这种通配符，但不允许单独写 `*`；指向本机或内网的域名默认也拦下；
- **只读路径**：工作区以外默认可以读（照 dsh 的 `fs-sandbox`：读不受限制），`readable` 用于 `read-only` 预设或者以后收紧读权限时显式放行；
- **执行情况如实报告**（照 dsh）：如果某一项限制在当前平台上没能真正生效（比如网络过滤不可用），在状态栏和工具结果里写明，不假装已经生效。

#### 五、命令授权规则（可选，默认为空）

照 Codex 的 `execpolicy`：**先把命令解析成参数列表再匹配**，不按文本前缀匹配。

```lua
{ argv = { "git", "push" }, decision = "allow" | "prompt" | "forbidden",
  scope = "network",            -- allow 时放宽的范围：network / write:<路径> / all
  cwd = "~/ghq/**",              -- 只在这些目录下生效
  expires = "session" | "never",
  justification = "..." }
```

- **命令先解析再匹配**（照 Codex 的 `CODEX/shell-command/src`：`bash.rs` 用 tree-sitter-bash，`powershell.rs` 加 `command_safety/powershell_parser.rs` 处理 PowerShell，`parse_command.rs`、`command_safety/is_safe_command.rs`）：
  - 用 Rust 的 `tree-sitter` 和 `tree-sitter-bash` 把命令解析成语法树，**限制解析时间和节点数**（照 Kimi 的 `packages/tree-sitter-bash`：超出预算就中止）；解析中止、语法有错、或者遇到不认识的节点时，一律当作“无法分析”，按正常流程判断，**绝不猜**；
  - 只由普通单词组成的命令，用 `&&`、`||`、`;`、`|` 连起来时，拆成一串简单命令，**每一段都匹配上规则**才算匹配（`cd x && rm -rf y` 不会因为 `cd` 被允许就放行）；
  - 含 `$()`、反引号、进程替换、子 shell、变量展开、重定向（只有写进 `/dev/null` 这类固定目标的例外，照 Codex）、`eval` 和 `sh -c` 这类再解释一层的，**不能套用授权规则**，每次都按正常流程判断；
  - `bash -lc "..."`、`sh -c "..."` 先取出里面的脚本再解析（照 Codex 的 `extract_bash_command`）；Windows 上 PowerShell 命令走 PowerShell 的解析器；
  - 解析结果同时给审批弹窗用：把命令拆成几段显示，标出哪一段没有匹配上规则；
- **`allow` 只放宽规则里写的范围**（比如 `git push` 只放开网络），不默认让命令完全脱离沙箱；确实需要 `all` 时要在规则里写明；
- 批准弹窗里选“以后都不问”时，生成的规则记录：可执行文件和参数、工作目录、范围、有效期；
- 有些命令即使匹配也可能执行别的程序（比如 `git` 会运行 hooks、读取 `-c` 配置），规则里可以用 `deny_args = { "-c", "--exec" }` 排除这类参数；
- `prompt`：即使在沙箱里也先问；`forbidden`：直接拒绝，把理由和替代做法交给模型（照 Codex）。

#### 六、其他

- 子代理继承父 agent 的预设，只能更严、不能更松；子代理的审批请求冒泡到主界面，标明来源；
- plan 模式插件优先：plan 模式下，除了计划文件，所有写操作都被拦下；
- 每一次越出沙箱的申请和结果都写进会话，`/permission log` 查看；
- 每个会话可以单独切换预设，切换结果在重启和续接后保留（照 dsh 的 `sandbox-policy`）；
- 预设、可写和只读目录、网络白名单、前缀规则都能在 `init.lua` 里配置；两层都可以换成自己的实现。
- **实现接口**（`crates/mare-plugin/preset/plugins/permissions.lua`）：服务 `permissions`（`preset()`、`set(name, {confirm})`、`presets()`、`rules()`、`check(call, info)`），事件 `permission/changed {preset, label}`；选项 `mare.o.permission`（RPC `options.set` 同样生效）；命令行 `--permission <预设>` / `--yolo`；shell 工具的申请参数 `sandbox_permissions`（`network`、`network:<域名>`、`write:<路径>`、`all`，或者 dsh 的档位名）加 `justification`；“以后都不问”的规则存在 `~/.local/state/mare/permissions.json`，其中 `{ tool = "<名字>", decision = "allow" }` 用来把不受沙箱约束的工具（MCP、RPC 宿主的工具）加进白名单；命令解析用核心原语 `mare.text.shell_parse(cmd, {shell = "bash"|"powershell", budget_ms, max_nodes})`，返回 `{analyzable, reason, segments = {{argv, op}}, script}`：bash 用 tree-sitter-bash，带时间和节点数预算；PowerShell 在各平台都用一个保守的词法分析（只接受普通单词和 `|`、`;`，不像 Codex 那样启动 pwsh 子进程调用它的 AST 解析器），无法分析就走正常审批；`mare.text.shell_split` 保留，只做 POSIX 分词。

### 5.10 通用状态报告和回调（内置插件 `status`）

不为任何外部工具写专门的集成。核心统一维护一份 agent 状态，外部工具通过回调接入；herdr、tmux 状态栏、手机推送、自己的脚本都用同一套机制。

#### 一、统一的状态

内置插件 `status` 监听公开事件（`agent/*`、`ui/wait-*`、`jobs/changed`、`session/*`），合成一份状态，这是唯一的数据来源：

```lua
{
  state   = "idle" | "working" | "blocked",
  message = "正在运行 cargo test",          -- 或者 "等待批准：git push"
  session = { id = "...", path = ".../xxx.jsonl", resume = { "mare", "-r", "<id>" } },
  cwd = "...", model = "openai/gpt-6.1-terra",
  pid = 12345, seq = 1730000000000000000,   -- seq 单调递增，用来防止乱序
}
```

- `working`：一轮正在进行，或者有后台任务、子代理在跑；`message` 来自当前的工具调用（工具名加参数摘要）；
- `blocked`：在等用户回应：审批、`ui.select` / `ui.input` / `ui.confirm`、确认计划、sudo（`ui/wait-*` 事件）；`message` 写在等什么；
- `idle`：没有任何工作在进行；
- 状态栏、终端通知、终端标题（OSC 0/2）、RPC 都读这一份状态，不各自重复判断。

#### 二、回调

| 方式 | 写法 | 适合 |
|---|---|---|
| Lua | `mare.on("status/changed", function(s) ... end)`，另有 `status/session`（会话开始、续接、分叉、切换时触发）和 `status/exit`（退出时触发） | 插件 |
| shell 命令 | `mare.status.hook { on = { "status", "session", "exit" }, cmd = { ... } 或者 function(s) return { ... } end, throttle_ms = 200, timeout_ms = 2000 }`：触发时执行这条命令，完整状态以 JSON 写进 stdin，同时设置 `MARE_STATE`、`MARE_MESSAGE`、`MARE_SESSION_ID`、`MARE_SESSION_PATH`、`MARE_CWD`、`MARE_MODEL` 等环境变量 | herdr 这类外部工具，不用写插件 |
| RPC | 宿主收到 `status/changed` 通知 | 自己写的程序 |

- **shell 回调的执行规则**：放在后台运行，不阻塞 agent；同一个 hook 的多次触发会合并，最多每 `throttle_ms` 执行一次，而且只执行最新的状态；状态和 `message` 都没变时不触发；超时就结束进程；失败只记日志；
- **`exit` 一定会触发**：`/quit`、`Ctrl+D`、按两次 `Ctrl+C`、headless 跑完、收到 SIGTERM 或 SIGHUP 时都触发，并且会等 `exit` 回调执行完（有超时）再退出；
- 回调都在 `init.lua` 里配置，可以用 Lua 写条件，比如只在 herdr 里启用。

#### 三、例子：接入 herdr（只需要配置，不需要插件）

herdr 的命令行本身就能报告状态（`herdr pane report-agent`、`report-agent-session`、`release-agent`）：

```lua
-- init.lua
if os.getenv("HERDR_ENV") == "1" then
  local pane = os.getenv("HERDR_PANE_ID")
  mare.status.hook {
    on = { "status" },
    cmd = function(s)
      return { "herdr", "pane", "report-agent", "--source", "mare", "--agent", "mare",
               "--state", s.state, "--message", s.message or "", "--seq", tostring(s.seq),
               pane, "--", table.unpack(s.session.resume) }
    end,
  }
  mare.status.hook {
    on = { "session" },
    cmd = function(s) return { "herdr", "pane", "report-agent-session", "--source", "mare", "--agent", "mare", pane } end,
  }
  mare.status.hook { on = { "exit" }, cmd = { "herdr", "pane", "release-agent", pane } }
end
```

（`report-agent-session` 的具体参数以本机 `herdr pane report-agent-session --help` 为准。）想要更快的话，可以另写一个插件，用 `mare.net.unix` 直接连 herdr 的 socket，省掉每次启动命令的开销；这不是必需的。

### 5.11 会话之间的交互（插件仓库的 `peers` 插件，照 Claude Code 的跨会话消息）

**参考**：Claude Code 的跨会话消息（每个会话一个本机 socket、列出会话、发消息、对方空闲时通知、权限模式不同时扣住等待确认）；jcode 的多 agent 私聊、群发、文件被改通知；dsh 的 `agent-team` 任务板；herdr 的 `agent prompt` / `agent wait` / `agent read`（终端层面的跨窗格交互，不需要 mare 做任何事就能用）。

**核心需要提供的**：

- **RPC 也能通过本机 Unix socket 提供**：每个交互式的 mare 会话，在 `~/.local/state/mare/peers/<pid>.sock` 上提供和 stdio 完全相同的双向 RPC（第 5.8 节），权限 0600，只有当前用户能连；
- **socket 连接是次级连接**：socket 上的连接不接管会话的 UI 回调（`callbacks.ui = false`），弹窗、选择、确认仍然由会话自己的界面处理。对这种连接发 `shutdown`，只断开这一条连接，不退出对方会话，免得任意一个 peer 都能关掉别人的 TUI。连接断开时，它注册过的东西全部撤销；
- **开关**：TUI 会话默认登记；headless 和 `--rpc` 模式加 `--peer` 才登记。`mare.o.peer = false` 关闭，`mare.o.peer = { name = "..." }` 自定义名字；Lua 侧有 `mare.peers.list()`、`mare.peers.self()`、`mare.peers.dir()`；
- **`mare.net.unix` 增加监听**：`mare.net.unix.listen(path, handler)`，作为服务端接受连接；
- **会话登记**：启动时在 `~/.local/state/mare/peers/<pid>.json` 写一份登记信息，包括名字（默认是“目录名加短 id”，比如 `mare-08`）、pid、工作目录、socket 路径、当前状态（来自第 5.10 节的统一状态）；退出时删除；列出会话时顺手清理已经不存在的进程。

**插件 `peers`**：

- **给模型的工具**：
  - `peer_list()`：列出本机其他 mare 会话，显示名字、工作目录、忙还是闲；
  - `peer_send(to, message, notify_when_idle?)`：给另一个会话发消息；`notify_when_idle = true` 时，对方下一次变成空闲，就通知回来（一次性）。
- **收到消息时**：作为一条排队消息交给 agent，明确标出“来自会话 X”。对方正忙时先排队，等它空下来再处理；**这类消息只是参考信息，不能代替用户批准任何操作**（照 Claude Code 的规则）。
- **安全**：发送方的权限比接收方宽松时（比如发送方是 `full-access`，接收方是 `read-only`），消息先扣住，在接收方的界面上请用户确认后才交给 agent；扣住、放行、拒绝都会通知发送方。
- **命令**：`/peers` 查看本机的会话，可以给某个会话发消息，或者订阅它的空闲通知（不用 `/sessions` 这个名字，免得和续接会话混淆）。
- **事件**：`peer/message`、`peer/held`、`peer/released`，其他插件可以监听。

### 5.12 多代理编排：`workflow` 插件（插件仓库；照 dsh 的 `workflow`、`workflow-ptc`、`tool-workflow`，脚本语言换成 Lua；终端界面照 Kimi）

#### 一、定位和开启（照 dsh）

- **只做一套机制**：模型写一段 Lua 编排脚本，引擎按脚本执行，把工作扇出给很多子代理，最后返回脚本的返回值。Kimi 的 swarm（一个模板配 N 个 item）用 `parallel` 就能写，不另做工具，也不做 `/swarm` 命令。一两个委派仍然用 `subagents` 插件的普通 `agent` 工具。
- **开关**：用 `/workflow on|off` 切换，默认关闭，不靠提示词里的关键词触发。初始值来自 `init.lua` 的 `mare.plugin("workflow", { enabled = false })`；运行时切换的结果写进 `state.json`，`init.lua` 不会被改写（第 9 节）。打开时，`workflow` 工具出现在工具列表里，状态栏显示 `workflow` 标记；关闭时，工具和系统提示里那一句都会去掉。切换在两轮之间生效，代价最多是一次缓存未命中（第 5.5 节）。打开后，模型的使用规则照 dsh：系统提示里只加一句“只在用户明确要求 workflow 或大规模多代理编排时使用；一两个委派用普通子代理”。
- **用户不用写脚本**：脚本由模型写，写完的脚本、meta 和 args 都完整地留在会话的工具调用里，可以回看。

#### 二、工具和脚本接口（照 dsh 的 `workflow` 工具）

工具参数：

| 参数 | 说明 |
|---|---|
| `script` | Lua 脚本体，以 `return <值>` 结尾，返回值必须能序列化成 JSON，它就是工具结果 |
| `meta` | 普通 JSON 数据，不是代码：`name`（短的 kebab-case 名字）、`description`（一句话）、可选的 `when_to_use`、`phases`（每项有 `title`，可选 `detail`、`provider`、`model`）。引擎先校验 `meta` 再执行脚本 |
| `args` | 可选的 JSON 对象，原样作为脚本里的 `args` |
| `run_in_background` | 后台运行：立即返回任务 id，登记成一个 `workflow` 类型的后台任务（第 5.7 节），返回值随完成通知送回 |

脚本里能用的函数：

```lua
phase("Review")
local reviews = parallel({
  function() return agent("审查 src/a.rs 的正确性", { label = "review:a" }) end,
  function() return agent("审查 src/b.rs 的正确性", { label = "review:b" }) end,
})
local verified = pipeline(found,
  function(f) return agent("尝试推翻：" .. f.title, { phase = "Verify", schema = VERDICT }) end,
  function(v, f) if v and not v.refuted then return f end end)
log(("%d 条确认"):format(#verified))
return { reviewed = #reviews, confirmed = verified }
```

- `agent(prompt, opts)`：运行一个子代理直到完成。不传 schema 时返回它的最终文本；传了 schema 时返回通过校验的 table。schema 的根必须是对象，并且只能用 type、properties、required、additionalProperties、items、enum、const、oneOf。子代理失败时返回 nil。其他选项有 `label`（显示名）、`phase`（进度分组），以及互相独立的 `provider` 和 `model`。
- `pipeline(items, stage1, stage2, ...)`：每个 item 各自走完所有阶段，阶段之间没有屏障，多阶段工作优先用它。每个阶段接收 `(上一阶段结果, item, 序号)`。某个阶段出错，只把这个 item 变成 nil，并跳过它剩下的阶段。
- `parallel(fns)`：并发运行一组无参函数，等全部完成才返回，是屏障，只在确实需要汇总全部结果时用。出错的函数对应结果是 nil。
- `phase(title)` 开始一个进度阶段，`log(msg)` 说明进度，`args` 就是工具参数里的 `args`。
- **失败纪律**：参数写错、未知选项、不支持的 schema、超出上限，都直接终止整个脚本，不会变成 nil。只有子代理本身失败才是 nil，由脚本决定怎么处理。
- **执行环境**：和 codemode 共用白名单 VM，没有文件、网络、定时器和进程接口，具体的事情都交给子代理做。
- **限制**（照 dsh `workflow-ptc` 的配置）：
  - 同时运行的子代理数默认是 min(16, max(1, CPU 核数 − 2))；
  - 一次运行最多启动 1000 个子代理，防止失控循环；
  - 一次 `parallel` 或 `pipeline` 最多 4096 个 item；
  - 脚本开头那段同步代码最多跑 5 秒；
  - 子代理用哪个运行器可以配置，默认 spawn。
- **权限**：子代理继承父 agent 的预设，只能更严，不能更松（第 5.9 节）。审批请求冒泡到主界面，并标明来自哪次运行的哪个成员。
- **工具结果**（照 dsh 的固定格式）：
  - 前台运行成功时是 `workflow "<name>" completed (<N> agents).`，换行，`Return value:`，再换行，后面是格式化的 JSON；超过 50000 字符就截断，并注明省略了多少。
  - 后台运行时是 `workflow "<name>" started in the background as job <id>. …`。
  - 取消或失败时是 `Error: workflow run was cancelled` 或 `Error: workflow run failed: <原因>`。
  - 模型只能看到最终结果，看不到子代理中间的消息。

#### 三、记录和事件（照 dsh）

- **会话记录**：父会话的 JSONL 里写 `workflow/run-start`，每个成员的 `agent-start` 和 `agent-end` 按 seq 配对，结果拿到、资源全部清理完之后才写 `run-end`。规则是：每次运行只有一个 start；成员 seq 唯一；还有成员没结束时，不能写运行结束。日志尾部缺少 end，表示运行被中断，不算文件损坏。第一次写入失败后，这次运行就不再写记录，保证日志要么为空，要么是一段合法的前缀。
- **子代理对话**：每个子代理的完整对话存成子会话，路径是 `<会话目录>/agents/<run-id>/<seq>-<label>.jsonl`，可以单独打开。
- **不做恢复，不做已保存的 workflow，不做 token 预算**：dsh 也把这三项列为暂缓。进程重启后，运行不会继续，只会显示为已中断。
- **事件**：`workflow/start`、`workflow/phase`、`workflow/log`、`workflow/agent-start`、`workflow/agent-end`、`workflow/end`，都是只读快照，监听器拿不到取消的权限；每个监听器各自隔离，出错只记日志。`status` 插件根据这些事件把状态设为 working，message 写成 `workflow 3/7`。

#### 四、在哪里看子代理（三层，由近到远）

**1. 运行时：输入框上方的实时面板**（照 Kimi 的 Agent Swarm 面板，标题换成 workflow 的 name）

```
─ ui-audit ─ UI/UX audit across 7 app areas ─ gpt-5.6 · high ──────────────────
 Review
  001 [⣿⣿⣿⣤⣀⣀⣀⣀] Let me systematically audit…   002 [⣿⣿⣀⣀⣀⣀⣀⣀] Reading src/app…
  003 ✓ Completed  1m12s                         004 ✗ Rate limited
 Verify
  005 [⣶⣀⣀⣀⣀⣀⣀⣀] Trying to refute #3…
 ◐ Working…  ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━  5/9 · 3m04s   ↓ 查看
```

- **标题行**：渐变色的 workflow name，后面是 description、模型和 effort。
- **按阶段分组**：每个阶段一个小标题，下面是成员网格。每格显示编号或 label、braille 进度条，以及最新一句输出或当前状态（✓ 完成加耗时、✗ 失败原因、⊘ 已取消、排队中）。进度条按工具调用次数估算，照 Kimi 的 estimator。
- **自适应**：列数随终端宽度变化，每格首选 30 列宽。可用高度不够时按顺序压缩：先把已完成的成员合成一行 `✓ 6 completed`，再把格子缩成只有进度条，最后折叠成 `+N more`。面板最多占终端高度的 1/3，可以配置。
- **底部状态行**：总状态（Orchestrating… / Working… / Completed. / Failed. / Aborted.）、总进度条、完成数和总数、已用时间，以及“↓ 查看”提示。
- **动画**：80ms 一帧，只在运行时开。全部结束后进度条填满（约 360ms），面板收起，往滚动历史里提交一条摘要（见第 2 层）。
- **少量子代理**：只有 1 到 3 个普通 `agent` 调用时不用网格，改用 Kimi 的 Agent 分组：每个子代理一行，例如 `⠋ explore  正在读 src/tui/…  42s`。
- **后台运行**（`run_in_background`，照 dsh）：不占输入框上方的面板，只在后台任务列表里占一行，进度显示当前阶段；`phase`、`log` 和成员的开始、结束都写进这个任务的输出，可以用 `job_output` 查看，用 `job_kill` 或列表里的停止键取消。

**2. 滚动历史：一条可以展开的摘要**（照 dsh 的 workflow-run 节点，配合第 6 章的 Ctrl+O 规则）

- 精简版只占一行：`✓ ui-audit · UI/UX audit · 7 agents · 6 ✓ 1 ✗ · 4m12s`。
- 展开版（Ctrl+O，或在 Ctrl+T 浮层里看）：按阶段分组，每个成员一行，显示 label、状态、耗时、token 用量，以及结果的第一行。被中断的成员标成 `interrupted`。
- `/resume` 之后照样能看到，内容从第三部分的记录重建。

**3. 查看单个子代理：Agents 浮层**

- **打开方式**：输入框为空时按 `↓`（照 Claude Code 的 “↓ to manage”），或者 `/agents`。
- **布局**：左边是一棵树，层级是“运行 → 阶段 → 成员”，后台任务（jobs）也放在这个列表里（第 6.8 节）；右边是选中成员的预览，显示它最新的几行输出。
- **查看对话**：`Enter` 打开该子代理的对话视图。它和 `Ctrl+T` 的 transcript 浮层是同一个组件，只读，实时追加输出，支持 `/` 搜索；`Esc` 返回上一层。
- **其他按键**：`x` 取消选中的成员，`X` 取消整个运行，`Tab` 在“运行中”和“全部”之间切换。
- 运行结束后照样能打开，内容读自子会话文件。

#### 五、可定制（照第 6.6 节）

```lua
mare.plugin("workflow", {
  enabled = false,                   -- 默认关闭；/workflow on|off 切换，结果写进 state.json
  tool_name = "workflow",            -- 工具名可以改（照 dsh 的 toolName）
  max_result_chars = 50000,
  max_concurrent_agents = 0,         -- 0 表示自动：min(16, max(1, 核数 − 2))
  max_total_agents = 1000,
  max_items_per_call = 4096,
  sync_timeout_ms = 5000,
  provider = "spawn",
  panel = { layout = "grid", max_height = 0.33, cell_width = 30, bar = "braille", collapse_done = true },
})
mare.ui.style.workflow = { title = { fg = "blue", bold = true }, bar_done = { fg = "green" }, failed = { fg = "red" } }
mare.ui.renderer("workflow/panel", function(run, width, max_height) --[[ 整块替换面板 ]] end)
```

- `layout`：`grid`（Kimi 风格）或 `list`（每个成员一行，Claude Code 风格）。
- `bar`：`braille`，或者 `block`（给不支持 braille 的字体）。终端不是 UTF-8 时自动改用 ASCII。

#### 六、核心要提供

- agent 运行器原语、白名单 VM：已有。
- **组件区可用高度**：widget 的 `render` 改成接收 `(width, max_height)`。
- **子会话存储**：第 5.1 节。
- **transcript 浮层可以打开任意会话**，包括正在写入的会话。

## 6. UI

### 6.1 模式：主屏幕（和 Claude Code、Kimi Code 默认模式相同）

- **已经结束的内容写进终端原生的滚动历史**，所以终端的搜索、滚动、复制全部可用；
- **底部维护一块活动区**：正在流式输出的消息、输入框上方的组件区、输入框、状态栏都在这里，用差量渲染加同步输出（CSI 2026）更新，避免闪烁；
- **弹窗、选择框、浮层叠加在活动区上合成**，需要时可以临时撑高（pi-tui 的 `showOverlay` 就是这么做的）；
- **折叠和展开**：写进历史的是精简版（连续的读文件和搜索合并成一组，长输出截断），完整内容保存在内存和会话里；按 `Ctrl+T` 临时进入 alternate screen，打开展开版的 transcript 浮层，Esc 退出；
- **只做主屏幕模式，不做全屏模式**。组件和渲染器仍然保持解耦（参考 Kimi Code），这样组件代码不会和具体的渲染方式绑死。

### 6.2 分工：核心负责“怎么画”，插件负责“画什么”

判断标准：每一帧或每个 token 都要执行的、和具体功能无关的通用能力，放核心；其余放插件。

| 核心（Rust） | 插件（Lua） |
|---|---|
| 渲染器（差量更新、同步输出、提交到滚动历史、浮层合成） | 每种工具调用的显示方式，包括精简版和展开版（核心只提供兜底样式） |
| 流式 Markdown、代码高亮、diff 渲染（edit 结果的展示） | 每种消息块的显示样式 |
| 输入框：多行编辑、中文输入法、bracketed paste、大段粘贴折叠 | 输入框的补全、前缀、历史记录 |
| 选择列表组件 | `/model`、`/resume` 等命令里的选择 |
| 输入框上方的组件区（widget 槽位） | 组件区里的内容（子代理进度、todo、后台任务、文件列表） |
| 状态栏区域 | 每个状态栏 segment |
| `Ctrl+T` transcript 浮层 | 插件可以给自己的消息块提供展开版内容 |
| 主题机制、spinner 组件 | 主题本身 |
| 快捷键分发 | 快捷键绑定 |

**组件模型（照搬 pi-tui）**：组件只有一个方法 `render(width) -> 行列表`，每一行是带样式的 span 序列。渲染器比较新旧两份行列表，只重写变化的行；内容稳定后提交进滚动历史。弹窗是在活动区的行上合成出来的。不用 ratatui：它的 inline viewport 是为固定高度区域设计的，和“活动区高度随内容变化、持续把内容提交进历史”这个模型配合得不好。pi-tui 的 TypeScript 源码约 1.4 万行，去掉全屏、图片、LaTeX 这些用不上的部分，需要移植的核心（`tui.ts`、`tui-main-screen.ts`、editor、markdown、select-list、loader、autocomplete、keys、paste 处理）规模小得多。

**插件不会在每一帧都被调用**：插件的 `render` 只在 `ctx.ui:invalidate(id)` 之后调用一次，返回一棵组件树，由核心缓存起来，每一帧直接渲染缓存。热路径（流式输出、按键）完全不进 Lua。

```lua
ctx.ui:widget("subagents", {
  slot = "above-editor",
  render = function(width, max_height)  -- max_height：组件区当前还能用的行数
    local lines = {}
    for _, a in ipairs(state.agents) do
      lines[#lines + 1] = ui.Line { ui.Span(a.icon), " ", a.name, "  ", a.status }
    end
    return ui.Lines(lines)
  end,
})
ctx:on("agent/progress", function(ev) update(state, ev); ctx.ui:invalidate("subagents") end)
```

### 6.3 视觉风格：对标 Claude Code、Kimi Code 和 jcode

三者并列参考。jcode 是全屏应用，只取它的视觉（配色、Markdown 和代码块的排版、工具调用的展示、动效的节奏），不取它的全屏布局。

- 对话内容（消息、工具调用、思考）不用边框框住，靠留白、缩进和颜色深浅来分层；浮层、面板、选择列表这些“界面外壳”用边框，照 Yazi 和 lazygit（第 6.3.1 节）；
- 每条消息左侧一个小标记（比如 `●`），工具调用的结果用 `⎿` 缩进挂在调用下面，颜色调暗；
- 工具调用默认显示一行摘要（工具名加关键参数，比如 `Read(src/main.rs)`），结果截断成几行，并提示还有多少行；
- 思考过程和长输出默认折叠；
- 等待时显示一行状态：spinner、动词、已用时间、token 数，以及“Esc 中断”的提示；
- diff 用增删行的背景色显示，带行号；
- 输入框是简洁的圆角框，前面一个 `>` 提示符，下面一行灰色的状态和快捷键提示；
- todo 和计划用勾选框列表显示；
- 颜色克制：大部分是默认前景色加暗灰色，只有一个强调色。

渲染质量的硬要求（这些在核心里做好，不靠插件）：

- 宽字符正确：中文、emoji 按显示宽度计算换行和截断（`unicode-width`）；
- Markdown 渲染完整：标题、列表、引用、表格、行内代码、代码块，流式输出时不会跳动；
- 代码块有语法高亮（syntect）：常用语言的语法直接嵌入；完整的语法集压缩后也嵌进二进制，遇到少见的语言时再解压加载。不为了控制体积牺牲高亮；
- truecolor 优先，终端不支持时退回 256 色；
- 不闪烁：差量渲染加同步输出（CSI 2026），窗口缩放时重新排版活动区；
- 动效克制：spinner 平滑，不做其他动画。

### 6.3.1 界面外壳：照 Yazi 和 lazygit

分工：对话内容照 Claude Code 和 Kimi Code，保持无边框、安静；**浮层、面板、选择列表、状态栏、通知、确认框这些“界面外壳”照 Yazi 和 lazygit**，做得精致、统一、信息清楚。

- **边框**：所有浮层统一用圆角边框，标题嵌在上边框里（`╭─ Agents ─────╮`）。有焦点的面板边框用强调色加粗，没有焦点的用暗灰；在面板里搜索时，边框换成撞色 `accent2`（照 lazygit 的 `activeBorderColor`、`inactiveBorderColor`、`searchingActiveBorderColor`）。边框样式可选 rounded、single、double、thick、hidden（照 lazygit 的 `border` 和 Yazi 的 `border_set`）。
- **列表**：选中行整行加背景色，面板失去焦点时只加粗（照 lazygit 的 `selectedLineBgColor`、`inactiveViewSelectedLineBgColor`）。下边框右侧显示 `3 of 42`（照 lazygit 的 list footer），内容超出时右边框上显示细滚动条。`/` 在列表里搜索，匹配的部分高亮。
- **多面板浮层**（Agents、`/resume`、`/config`、`/model`）：左边列表，右边预览，照 lazygit 的主面板加侧面板。同一个面板里的几个视图放成标签，标签名嵌在边框标题里，比如 `Running │ All`，用 `[` `]` 或 `Tab` 切换（照 lazygit）。终端宽度小于 84 列时，左右布局自动改成上下布局（照 lazygit 的 `portraitMode`）。
- **按键提示行**：浮层打开时，状态栏换成当前上下文的按键提示，比如 `Enter 打开 │ x 取消 │ / 搜索 │ ? 全部按键`，按键用强调色（照 lazygit 的 options bar 和 `optionsTextColor`）。按 `?` 弹出当前上下文的全部按键列表，可以搜索，选中直接执行（照 lazygit 的 keybindings 菜单和 Yazi 的 help）。
- **which-key**：按下前缀键（比如 leader）后，在输入框上方弹出接下来能按的键和说明（照 Yazi 的 `which`）。
- **状态栏**：照 Yazi 的 status 组件。
  - **左边是模式胶囊**，显示当前权限预设：`READ`、`AUTO`、`FULL`、`CUSTOM` 各一种颜色，`FULL` 用醒目的红色，作用类似 Yazi 的 normal、select、unset 模式块。后面依次跟 workflow 标记和后台任务数。
  - **右边**是模型和 effort、上下文用量（带一个小进度条）、git 分支。
  - **分段之间**用 Powerline 半圆分隔符 ``（照 Yazi 的 `sep_left`、`sep_right`）。没有 Nerd Font 时，退回到空格加背景色。
- **通知**：圆角卡片，显示在活动区右侧，标题按级别着色，带图标（info 绿、warn 黄、error 红），几秒后自动消失，可以叠放好几条（照 Yazi 的 `notify`）。
- **确认框和输入框**：确认框居中显示，圆角，带标题，按钮写成 `[Y]es` `[N]o`，当前选中的按钮反色（照 Yazi 的 `confirm` 和 `input`）。权限审批用的也是这个确认框。
- **补全弹窗**：`@` 文件补全和 `/` 命令补全都用圆角弹窗，每项前面带图标，区分文件、目录和命令（照 Yazi 的 `cmp`）。文件名按类型着色（照 Yazi 的 `filetype`），`read`、`edit` 工具摘要里的路径也用同样的颜色。
- **图标**：`mare.o.icons = "nerd" | "unicode" | "ascii"`，默认值自动检测（照 lazygit 的 `nerdFontsVersion` 和 Yazi 的 `icon`）。
- **主题包（flavor）**：主题包的结构照 Yazi 的 flavor，一个包里有 dark 和 light 两套，启动时用 OSC 11 查询终端背景色，自动选择其中一套。内置一套默认主题，其余主题通过包管理安装。
- **新增的命名样式**（第 6.6 节）：`MareBorder`、`MareBorderActive`、`MareBorderSearch`、`MareTitle`、`MareSelection`、`MareSelectionInactive`、`MareKeyHint`、`MareModeReadOnly`、`MareModeAuto`、`MareModeFull`、`MareModeCustom`、`MareNotifyInfo`、`MareNotifyWarn`、`MareNotifyError`、`MareScrollbar`。
- **都是 Lua 组件**：边框、标签、列表、按键提示行、状态栏分段都是默认 `ui` 插件里的 Lua 组件，可以覆盖、包装和替换（第 6.6 节）。核心只负责“怎么画”：边框字符集、浮层合成、列表的虚拟滚动。

### 6.3.2 品牌：默认配色、启动 logo、提示符

默认外观不和 Claude Code 撞（它的标志色是橙色，标记符号是 `✻`）。这些都只是默认值，用户可以用主题包、命名样式和 `mare.o` 改掉。

**默认配色「薄暮」：灰色骨架用 Catppuccin，主色和撞色是 mare 自己的**（Mocha 对应 dark，Latte 对应 light，照 Yazi flavor 一包两套，按 OSC 11 自动选择，第 6.3.1 节）。主色是蓝紫，撞色是粉橙，像黄昏的海面；边框和选中行带一点主色的色调，整套颜色更统一；状态色重新调过，和主色搭配。

**不设置终端背景色和正文颜色**：主屏幕模式下背景和正文用终端自己的（`MareText` 保持为空），配色只管强调色、灰色、边框和几处局部底色。

局部底色（代码块、选中行、diff 行和改动的词）不写死：启动时 OSC 11 查到终端背景色后，按下表的比例混进**实际的背景色**算出来，换任何终端背景都不会有色差；背景色变化时（`ui/background`）重新计算；查询不到时用表里的值（按 Catppuccin 的背景色 `#1e1e2e` / `#eff1f5` 算好的）。`theme-default` 插件的取值：

| 键 | dark | light | 用在哪 |
|---|---|---|---|
| `accent` 主色 | `#a0a4ff` | `#5558d6` | 标记、spinner、标题、有焦点的边框、按键提示、提示符 |
| `accent2` 撞色 | `#ffa38f` | `#d8604c` | logo 阴影、行内代码、搜索时的边框（替代原来的 `cyan`、`purple`） |
| `text` | `#cdd6f4` | `#4c4f69` | 只用于需要明确前景色的地方，正文用终端默认色 |
| `muted` | `#9a9cc0` | `#6c6f85` | |
| `dim` | `#6f7194` | `#9ca0b0` | |
| `subtle` | `#585b70` | `#bcc0cc` | |
| `border` | `#51517e` | `#c4c5e3` | 没有焦点的边框 |
| `green` / `yellow` / `red` / `blue` | `#9cd8b0` / `#f0d38f` / `#f57fa0` / `#85c1f5` | `#2f8a5c` / `#a0780f` / `#c8406a` / `#2675c4` | 状态色；模式胶囊 READ 绿、AUTO 蓝、FULL 红、CUSTOM 黄 |
| `on_color` | `#141626` | `#ffffff` | 胶囊上的文字 |
| `selection` | `#2e2e47` | `#dddff1` | 选中行：背景色混入 12% 的 `accent` |
| `code_bg` | `#181825` | `#e5e7eb` | 代码块：背景色变暗，dark 20%、light 4% |
| `add_bg` / `del_bg` | `#323c43` / `#402e40` | `#d0e1dd` / `#e9d5df` | diff 行：混入 16% 的 `green` / `red` |
| `add_word` / `del_word` | `#465a58` / `#633d52` | `#b2d0c4` / `#e3b8c9` | diff 改动的词：混入 32% |

**启动 logo：像素字，撞色错位阴影**（画法照 slipway 的 wordmark：方块像素拼字，主体一个颜色，右下错开一格的阴影用另一个颜色；启动时机照 Neovim 的 intro）。

- 只在新开的空会话里显示，作为历史区的第一条（主屏幕模式，不清屏，开始对话后自然滚上去）；`--continue`、`/resume` 恢复的会话不显示，只有一行欢迎信息。
- 字形是 10×N 的像素位图（`x` 是像素），每两行像素用半块字符 `▀` `▄` `█` 画成一行终端字符，整体 5 行高、约 47 列宽；主体用 `accent`，阴影是主体向右下各偏移一格、落在空白处的像素，用 `accent2`；一个字符格上下两半颜色不同时，用前景色加背景色画 `▀`。
- logo 下面一行写 `mare 版本  当前目录`，再下一行灰色写模型和 `/help · ! bash · ctrl+o`。
- 终端宽度不足 52 列、不支持 truecolor 和 256 色、或者 `mare.o.icons = "ascii"` 时，退回只显示一行文字。
- `mare.o.logo = true | false | "compact"`，默认 `true`；logo 是 `ui` 插件里的 Lua 组件，位图是 Lua 里的字符串表，可以替换成自己画的。
- 默认位图（m、a、r、e，字母之间空一列）：

```
.xxxx...xxxx.. .xxxxxxx.. xx.xxxx. .xxxxxxx..
xxxxxx.xxxxxx. xxxxxxxxx. xxxxxxxx xxxxxxxxx.
xx..xxxxx..xx. ......xxx. xxx...xx xx.....xx.
xx...xx....xx. .xxxxxxxx. xx...... xx.....xx.
xx...xx....xx. xxxxxxxxx. xx...... xxxxxxxxx.
xx...xx....xx. xx....xxx. xx...... xxxxxxxxx.
xx...xx....xx. xx....xxx. xx...... xx........
xx...xx....xx. xxxxxxxxx. xx...... xx.....xx.
xx...xx....xx. .xxxxx.xxx xx...... xxxxxxxxx.
xx...xx....xx. ........xx xx...... .xxxxxxx..
```

**提示符和标记**：

- 输入框提示符用 `❯`，颜色 `accent`；`mare.o.prompt` 可改。
- 不用 Claude 的 `✻`：欢迎行和“已压缩”提示前面的标记改成 `◆`（`accent`），思考块改成 `◇ Thinking`（`dim`，斜体；`∴` 也是 Claude 用的，同样不用）。消息的 `●` 和工具结果的 `⎿` 保持不变（第 6.3 节）。

### 6.4 参考

**UI 和 UX（视觉、交互流程、快捷键、命令）以 Claude Code 和 Kimi Code 为主要参考；jcode、Codex、Cursor CLI 作为次要参考，可以借鉴具体的展示细节和交互（见第 6.8 节），整体风格仍然跟 Claude Code 和 Kimi Code 走；不参考 pi。性能以 jcode 为标杆（见第 6.7 节）。**

| 方面 | 参考 |
|---|---|
| 渲染器（各家分工见第 6.4.1 节） | 组件模型、浮层合成、输入框照 Kimi 的 pi-tui；写进滚动历史、流式 Markdown、缩放重建照 Codex TUI；差量算法照 Bubble Tea v2 和 OpenTUI；外部输出、选区复制照 OpenTUI；测试方法照 jcode |
| 视觉和每类消息的具体展示 | 三者并列：Kimi Code 的 `apps/kimi-code/src/tui`（`components/`、`theme/`）；jcode 的 `jcode-tui-markdown`、`jcode-tui-tool-display`、`jcode-tui-style`、`jcode-tui-anim`；Claude Code（闭源，只能看实际效果） |
| Rust 里的终端细节（按键解析、bracketed paste、同步输出） | pi_agent_rust（同样在移植 pi 的 TUI）、jcode 的 `jcode-tui-core` |
| 暴露给 Lua 的 UI API | Yazi（组件树：`ui.Line`、`ui.Span`、`ui.Paragraph` 等） |
| 界面外壳：浮层、面板、列表、状态栏、通知、确认框、按键提示、主题包（第 6.3.1 节） | Yazi 和 lazygit |

### 6.4.1 渲染器：各家取所长

调查了六个渲染器（Kimi 的 pi-tui、Codex TUI、OpenTUI、Bubble Tea v2、Ink、jcode）和 mare 现在的实现之后，按下面分工。Codex TUI 和 mare 最接近：同样是 Rust、同样在主屏幕内联运行，所以内联模式的核心机制以它为主。jcode 只有全屏模式，内联部分没有可参考的。

| 环节 | 主参考 | 次要参考 | 要点 |
|---|---|---|---|
| 组件模型、浮层合成、输入框、粘贴 | Kimi `packages/pi-tui`（`tui.ts:1095-1165` 浮层合成、`editor-component.ts`、`paste-burst.ts`、`stdin-buffer.ts`） | — | 组件 `render(width) -> 行`；浮层在差量计算之前合成进行列表，每段用样式重置隔开；按引用复用处理过的行，宽度变化时整体失效；bracketed paste 优先，终端不发粘贴标记时才用粘贴连发判断 |
| 写进滚动历史 | Codex `tui/src/insert_history.rs`（`:116-250`，`SetScrollRegion :336`） | Bubble Tea `cursed_renderer.go:757-813`（先滚屏再插行）、Ink `<Static>`（`ink.tsx:1152-1161`） | 在活动区上方设一个滚动区域（DECSTBM），把定稿的行写进去，让最上面的行自然滚进终端历史；历史只写一次、永不重画；Zellij 这类不按滚动区域处理折行的终端，退回 Codex 的 `ZellijRaw` 写法；整个过程在一次同步输出里完成 |
| 活动区差量 | OpenTUI `native/src/renderer.zig:2372-2418`（先整行比较再逐格比较，相邻同样式合并） | Bubble Tea / ultraviolet（每行哈希，ECH、REP、EL 选最短序列）、Ink `log-update.ts:273-297`（没变的行只移光标） | 取代现在“从第一个变化的行起全部重写”的做法：没变的行跳过，变了的行只写变化的那段；画面没有变化时一个字节都不输出，连同步输出的开头也不发 |
| 流式 Markdown | Codex `markdown_stream.rs:87-96`、`streaming/controller.rs`（`:332`、`:392`）、`streaming/render.rs`、`streaming/chunking.rs:85-108` | mare 现有的 `stable_split` | 只提交以换行结束的内容；只重新渲染最后一个顶层块，已提交的行只追加不修改；表格整块压着，结束后才提交；输出速度分“平滑”（每帧一行）和“追赶”（一次放完），两者之间有回差，不来回跳 |
| 宽度和换行 | Codex `width.rs`、`wrapping.rs:49-90` | OpenTUI `native/src/terminal.zig:700-870`（按终端选宽度规则，环境变量可强制）、pi-tui `utils.ts:174-237`（按字素簇算宽度） | 宽度规则按终端选（wcwidth / 按字素簇），默认用保守的规则；只有网址的行不折断，方便终端识别链接 |
| 窗口缩放 | Codex `app/resize_reflow.rs`、`transcript_reflow.rs`（75ms 防抖）、`resize_reflow_cap.rs`（按终端限制重放行数） | Ink `ink.tsx:127-170`（不用 `CSI 3J`） | 以内存里的完整记录为准，缩放后按新宽度重建；**默认不用 `CSI 3J`**（它会清掉终端里不属于 mare 的历史，Codex 和 pi-tui 都这样做，Ink 特意避开了），只清屏幕可见部分并重放最近的内容；`mare.o.resize_replay = "visible" | "full"`，`full` 才清整个历史，干净但会清掉别的内容 |
| 外部输出 | OpenTUI `renderer.ts:2640`、`:2736`、`:908`（`capture-stdout`） | Codex `tui/terminal_stderr.rs`、`tui.rs:679-705`（运行外部程序前后暂停） | 截获的输出切成行：`\r` 重置当前行（spinner 不会越积越多），`\n` 提交；每帧最多提交 8 行，大量输出时不会卡成一大帧；运行要接管终端的外部程序（编辑器等）前后暂停渲染 |
| 选区和复制 | OpenTUI `renderer.ts:3684-3740`、`:4104`，`lib/clipboard.ts`，`native/src/terminal.zig` 的 OSC 52（在 tmux、screen 里加 DCS 透传） | — | 见第 6.5 节；默认不抢鼠标 |
| 帧调度 | OpenTUI `renderer.ts:797`、`:1493`、`:1542` | pi-tui `tui.ts:346`、`:896`，Codex `frame_rate_limiter.rs` | 平时最多 60 帧，输入立刻渲染；输出端处理不过来时等它空闲再画，不靠固定轮询 |
| 终端能力探测 | Bubble Tea `tea.go:968-990`、`termcap.go`（只对白名单终端用 DECRQM 查询 2026 同步输出和 2027 字素宽度，用 XTGETTCAP 确认真彩色） | jcode `jcode-tui-style/src/color.rs:94-134`（环境变量判断）、`docs/TERMINAL_CAPABILITIES.md` | 静态能力表加运行时查询核对（第 5.1 节的终端能力表）；不支持同步输出时，画之前隐藏光标、画完再显示；Kitty 键盘协议先查询再启用，压栈和出栈用一个所有权标记保证只出栈一次（jcode `jcode-tui/src/tui/mod.rs:139-160`），现在是不查询直接启用 |
| 测试 | jcode `jcode-tui-markdown/src/render_core_adapter_tests.rs`、`docs/RENDER_PARITY_ACCEPTANCE_CRITERIA.md` | — | 解析和换行做成不依赖终端的纯函数（宽度通过一个 trait 传入）；换渲染器时用分层对比（文字、行结构、各宽度下的换行、样式）对照新旧输出，固定随机种子，只列出前几个失败 |
| 缓存 | jcode（教训：缓存要有上限，满了按 LRU 淘汰，不要一次清空，命中时不要整份复制） | — | 代码块高亮、Markdown 渲染结果都按内容哈希缓存；`Ctrl+T` 完整记录浮层要缓存渲染结果，现在每帧都把所有内容重新渲染一遍 |

**扩展点**（第 1 节的要求）：组件、浮层、提示行都是可以替换的 Lua 组件；渲染器在提交进滚动历史前后发 `ui/commit:before`、`ui/commit:after`，插件可以改写或追加要提交的行；外部输出截获发 `ui/external_output`；能力探测结果通过 `mare.ui.caps()` 读取，插件可以通过 `ui/caps` 事件补充或覆盖；宽度规则、能力表、按键冲突表都可以在 `init.lua` 里追加。

### 6.5 布局（阶段一）

已结束的内容进入滚动历史；底部活动区从上到下依次是：正在输出的消息、组件区、输入框、状态栏（模型、effort、上下文用量、git 分支）。

渲染细节（照 OpenTUI 的 `split-footer` 模式，`~/ghq/github.com/sst/opentui/packages/core/src/renderer.ts`）：

- **截获外部输出并重放**（照 OpenTUI 的 `capture-stdout`）：渲染期间其他代码直接写到 stdout、stderr 的内容（子进程、日志、panic 信息），先排进队列，在下一帧把它们输出到活动区上方、写进滚动历史，再重画活动区，不会把活动区搅乱；
- **活动区选区和 OSC 52 复制**：滚动历史里的内容用终端原生的选择和复制；活动区在不断重画，原生选区会被冲掉，所以活动区（正在输出的消息、浮层里的文本）支持鼠标拖选，复制时用 OSC 52 写进剪贴板（ssh 远程也能复制到本机），终端不支持 OSC 52 时退回系统剪贴板命令；默认不抢鼠标，按住修饰键或进入选择模式时才启用；
- **窗口缩放后重放**：已经提交的行在终端缩放后会被硬换行切碎；mare 以内存里的完整记录为准（照 Codex 的 `resize_reflow.rs`，75ms 防抖，重放行数按终端设上限），缩放后清掉屏幕上可见的那部分，按新宽度重新输出；默认不用 `CSI 3J`，更早的滚动历史保持原样（`mare.o.resize_replay`，见第 6.4.1 节）；
- **完整记录浮层可以搜索**：滚动历史里放的是精简版，展开的内容不在里面，终端原生搜索找不到；`Ctrl+T` 的完整记录浮层里用 `/` 搜索，`n` / `N` 跳到下一个、上一个匹配，匹配处高亮（和第 6.3.1 节列表搜索一样）。

### 6.6 可定制性：对标 Yazi 和 Neovim

目标是界面上能看到的东西都能用 Lua 改，而不只是在几个固定位置填文字。做法是**默认 UI 本身就是 Lua 写的组件**（内置 `ui` 插件），用户可以覆盖、包装或者替换其中任何一个：

- **组件化的默认 UI（照 Yazi）**：消息、工具调用、思考过程、输入框装饰、状态栏、组件区、弹窗都是 Lua 组件表，各有 `render` 方法。用户可以：
  - 覆盖某个方法：`function mare.ui.ToolCall:render(call) ... end`；
  - 包装原有的实现：保存旧函数，在它的结果前后加东西；
  - 增删子组件：`mare.ui.Status:children_add(fn, order)`，和 Yazi 的 `Status:children_add`、`Header:children_add` 一样。
- **可替换的 UI 基础函数（照 Neovim 的 `vim.ui`）**：`mare.ui.select`、`mare.ui.input`、`mare.ui.confirm`、`mare.ui.notify` 都是普通的 Lua 函数，插件可以整个换掉。比如做一个模糊搜索的选择器，所有调用 `mare.ui.select` 的地方都会自动用上它，就像 Neovim 的 dressing.nvim。
- **命名样式（照 Neovim 的 highlight group）**：所有颜色都通过名字引用，比如 `MareToolName`、`MareDim`、`MareDiffAdd`、`MareAccent`。主题只负责给这些名字赋值，用户也可以单独改某一个：`mare.ui.style("MareToolName", { fg = "#7aa2f7", bold = true })`。
- **按消息类型和工具注册渲染器**：`mare.ui.renderer("tool:bash", { compact = fn, expanded = fn })`，每个工具调用的精简版和展开版都能单独定制；没有注册的就用默认渲染器。
- **快捷键完全可改（照 Neovim 的 `vim.keymap.set`）**：`mare.keymap.set("editor", "<C-t>", fn)`。默认快捷键也是用同一个接口注册的，所以都能改，也都能删。
- **事件无处不在（照 Neovim 的 autocmd）**：会话开始、每一轮开始和结束、工具调用前后、模型切换、窗口缩放等都有事件，UI 插件可以随时监听并刷新。
- **主题包**：主题是一个包，里面放命名样式的取值和可选的组件覆盖，可以通过包管理安装，类似 Yazi 的 flavor。

**和性能的关系**：可定制不等于热路径进 Lua。流式文本、Markdown、代码高亮、滚动都由 Rust 直接完成；Lua 组件只在消息开始、消息结束、`invalidate` 时调用，流式过程中最多按固定频率（比如每秒 10 次）调用一次。只有用户覆盖了正在流式输出的那类组件，才会按这个频率调用。

**参考**：Yazi 的 `yazi-plugin` 里 Lua 写的默认组件（`Header`、`Status`、`Tab` 等）和 `children_add`；Neovim 的 `vim.ui`、`vim.keymap`、`nvim_set_hl`、autocmd。

### 6.7 性能调优（以 jcode 为标杆）

**原则：综合权衡，不为了性能牺牲功能。**

- 推迟的工作，必须在被用到之前完成。**凡是影响请求内容的东西，第一次请求一定要等它就绪**：AGENTS.md、skills 的名字和描述、`direct` 级别的 MCP 工具（照 pi，第一次请求最多等 10 秒）、当前 provider 的认证。可以推迟的，只有不影响第一次请求的工作；
- skills、会话列表这类索引，启动时先读磁盘上的缓存（按修改时间判断是否失效），保证第一次请求就有完整的内容；后台再刷新，有变化时照第 5.5 节的缓存规则作为新消息追加，不改动已经发出的前缀；
- 提交进滚动历史的内容必须是最终效果，比如高亮必须已经就绪；
- 预算是参考线，不是硬性限制：功能和预算冲突时，功能优先，但要实测，并在提交说明里写清楚代价；
- 缓存的上限、休眠的时间都可以在 `init.lua` 里调整。


jcode 公布的实测数据：从启动到打的字显示在屏幕上约 19ms（pi 约 0.6 秒，Codex 约 0.9 秒，Claude Code 约 3.5 秒）。比较时要用 jcode 的测速脚本在同一台机器上把两者都测一遍，不直接比 README 里的数字。

**预算**（超出预算的改动必须说明原因，照 jcode 的 `docs/MEMORY_BUDGET.md`）：

| 指标 | 预算 | 怎么测 |
|---|---|---|
| 启动到可以输入（中位数，10 次） | ≤ 30ms，目标 20ms | 在伪终端里启动，测到第一帧输入框出现的时间 |
| 空闲时的常驻内存 | ≤ 50MB | 启动后空闲 5 秒，读 RSS |
| 回放 100 轮长会话后的常驻内存 | ≤ 120MB | 用 faux provider 回放录好的长会话 |
| 流式输出时每帧耗时（p99） | ≤ 16ms | 用 faux provider 回放一段长的流式回答 |
| 单次 Lua 回调 | 超过 2ms 记警告 | 内核计时 |
| 单个插件的加载 | 超过 5ms 记警告；所有插件加起来超出启动预算时，再考虑按需加载 | `/profile` |

测速脚本放在 justfile 里（`just bench`），参考 jcode 的 `scripts/bench_headless_memory.py`；不放进 CI。

**启动**（见第 3.2.1 节）：内置插件构建时预编译成字节码、用户插件字节码缓存；启动路径上不做任何网络请求；不影响第一次请求的工作都放到 `ui/ready` 之后。

**渲染**：

- 流式输出的增量合并成帧：最多每 16ms 重绘一次，只重写活动区里变化的行，用同步输出（CSI 2026）避免闪烁；
- Markdown 增量解析：流式输出时只重新解析最后一个还没结束的块，前面已经完成的块直接用缓存；
- 代码高亮按代码块的内容哈希缓存（有上限的 LRU）；常用语言的语法集在 `ui/ready` 阶段后台加载，少见语言的语法按需从压缩的完整语法集里解压；**代码块在高亮就绪之前不提交进滚动历史**（滚动历史里的内容改不了，提交了就是最终效果），高亮还没加载完时，这个代码块先留在活动区里等待；
- 换行结果按“内容加宽度”缓存，窗口宽度变了才重算；
- 已经提交进滚动历史的内容，不在内存里保留渲染结果，只保留原始数据；`Ctrl+T` 打开时再按需渲染。

**Lua**：

- 热路径不进 Lua（第 6.2 节），流式输出期间每秒最多回调 20 次；
- 开启 Lua 5.5 的分代垃圾回收（`collectgarbage("generational")`），空闲时做一次完整回收；
- 服务代理和绑定好的方法都缓存起来，避免每次调用都新建表和闭包。

**I/O**：

- 所有阻塞操作都走 `spawn_blocking`，单线程的运行时上不允许阻塞；
- 会话写入采用“组提交”：流式过程中的写入合并成一批，每 50ms 刷一次盘；但在发出模型请求之前、以及执行有副作用的工具调用之前，必须立即 fsync（崩溃安全不变）。

**会话列表（`/resume`）**：pi 的 `/resume` 很慢，原因在 `PI/coding-agent/src/core/session-manager.ts` 的 `buildSessionInfo`：它把**每个会话文件的每一行**都读出来解析一遍，只为了统计消息数、找出第一条消息和最后活动时间，还把所有消息的文本都留在内存里；会话一多、单个文件一大（工具输出很长），就要解析几百 MB 的 JSON。Codex 快，是因为 `CODEX/rollout/src/list.rs` 分页读取（每页固定条数，用游标翻页）、每个文件只读开头的 10 条记录、扫描文件数有上限，元数据另存一份。mare 照 Codex 做，但不用数据库：

- **会话索引文件** `~/.local/share/mare/sessions/index.jsonl`：每个会话一行，包括 id、工作目录、标题、第一条用户消息的预览、最后活动时间、消息数、标签。每轮结束、改名、打标签时追加一行新记录（同一个 id 以最后一行为准），定期整理去重；
- **打开 `/resume` 时只读这一个索引文件**，第一页立刻显示，往下翻再加载；
- **索引缺失或损坏时可以重建**：按文件名里的时间倒序扫描会话文件，每个文件只读开头的几条记录，再用反向读取拿最后几条，不读全文；
- **按内容搜索只在输入关键词时才做**：在后台流式扫描、结果边扫边显示、可以随时取消，不预先把全部文本读进内存；
- 会话文件名带时间戳，排序不需要读文件内容。

**网络**：

- 每个 provider 只用一个 HTTP 客户端，复用连接池和 HTTP/2 连接；
- 在 `ui/ready` 阶段预热到当前 provider 的连接（DNS 加 TLS 握手），这样第一次请求能省掉一两百毫秒。

**内存**：

- Markdown、高亮、换行、工具输出这些缓存都有上限；
- 会话空闲超过一段时间（默认 10 分钟）后进入休眠，释放所有渲染缓存，照 jcode 的 `docs/SESSION_HIBERNATION.md`；
- 分配器：jemalloc 和 mimalloc 都实测一遍，用测出来更好的那个（jcode 用的是 jemalloc）。

**二进制**：release 构建开 LTO、单个 codegen unit、strip、`panic = abort`（第 2.1 节）。完整语法集压缩嵌入，体积换功能是值得的。

不照搬的部分：jcode 的“后台服务进程加多个 TUI 客户端”架构。它是 jcode 多开会话时省内存的关键，但会引入常驻进程、socket、断线重连这些复杂度，mare 现阶段不做。

### 6.8 借鉴 Cursor CLI 的交互（次要参考；依据官方文档、更新日志，以及用户授权阅读的本机安装包，只借鉴设计，不复制代码）

**核心里做的**：

- **输入框**：
  - 换行：`Shift+Enter`、`\`+`Enter`、`Ctrl+J`；`Ctrl+G` 用 `$EDITOR` 编辑；常用的 readline 快捷键（`Ctrl+A`、`Ctrl+E`、`Ctrl+W`、`Ctrl+K`）；
  - 历史记录：光标在第一行时按 `↑` 才进入历史；进入时暂存当前草稿，按 `↓` 退回时恢复，不丢草稿；
  - **大段粘贴折叠成占位符**：超过 800 个字符的粘贴显示为 `[Pasted text #N +M lines]`，原文另外保存，提交时才展开；粘贴进来的 Tab 换成两个空格；
  - **图片也用占位符**：拖进来的图片路径和剪贴板图片显示为 `[Image #N]`，删掉占位符就同时移除附件；粘贴内容为空时，尝试读剪贴板里的图片（`Ctrl+V` 的兜底）；
  - `!` 在空行输入时进入 shell 模式，Esc 退出；
  - `Ctrl+C`：先清空输入，再按一次才退出，并提示“再按一次 Ctrl+C 退出”。
- **流式输出时照常输入**：输入先进缓冲区，流式输出的渲染可以延后；排队的消息显示在输入框上方，可以用 `↑` 选中、原地编辑；输入框为空时按回车，可以选择“立即发送”“插话”或者“中断并发送”。
- **叠加层统一暂存草稿**：模型选择器、会话选择器、审批弹窗都是叠加在界面上的浮层，打开时暂存输入框里的内容，关闭后恢复。
- **斜杠命令面板**：最多显示 10 行；带参数的灰色提示；可以补全路径；`Tab` 接受。命令声明里带 `auto_execute`（选中就执行）和参数提示这些元数据，Lua 插件注册命令时可以设置。
- **模型选择器**：`/model [关键词]` 打开，边输入边过滤；选中后可以按 `Tab` 改这个模型的参数（比如 reasoning 等级）；另有快捷键直接循环切换常用模型。
- **工具调用的显示**：
  - 默认折叠：命令只显示前 2 行，输出也只显示 2 行，下面一行提示“还有 N 行，按 Ctrl+O 展开”；`Ctrl+O` 在整个对话里统一切换紧凑和展开两种显示（`Ctrl+T` 仍然是打开完整对话的浮层）；
  - 连续的读文件和搜索合并成一行，比如“读了 5 个文件、搜索了 3 次”；再早一些的条目合并成“前面还有 N 条”；
  - 进行中和完成后用不同的时态，比如“Reading”和“Read”；
  - 编辑文件的条目显示增删的行数（`+N` / `−N`）。
- **改动审查**：`Ctrl+R` 打开改动审查页，范围可以切换：本次会话、未暂存、已暂存、已提交；行内的改动区间用背景色高亮，自动适应真彩色和 256 色；lockfile 和超大的 diff 默认不展开。
- **Markdown**：表格、标题、列表、带语言和行号的代码块；链接用 OSC 8 终端超链接，并过滤链接里的控制字符；思考过程默认折叠成“思考了 N 秒”，最多显示 6 行，`/show-thinking` 打开后显示更多。
- **状态栏**：工作目录、git 分支、PR 链接、已改动的文件数、模型、上下文用量的百分比。另外支持**用外部命令自定义状态栏**：mare 把会话 id、对话文件路径、宽度、工作目录、模型、上下文用量等信息作为 JSON 传给这个命令的 stdin，命令有超时（Claude Code 的 statusLine 也是这个做法）；Lua 插件也可以直接写 segment。
- **会话列表快**：照 Cursor 的“每个会话一份小的元数据文件”，和 mare 的 `index.jsonl` 方案一致；`/resume` 按“今天、昨天、N 天前”分组，可以切换“当前工作区”和“全部”，删除前要求确认。
- **`/rewind`**：回到之前的某一轮，可以选“恢复文件和会话”或者“只恢复会话”。
- **通知**：需要你回应时才发；支持 OSC 9、OSC 777、kitty 的 OSC 99，在 tmux 和 screen 里自动加透传；只在终端失焦时发；短时间内的重复通知去重；可以在配置里关掉。
- **sudo**（照 Cursor 的 `cursor-askpass`）：命令需要 sudo 时，通过 `SUDO_ASKPASS` 让一个小程序经由本地 socket 回来问 mare；TUI 用掩码输入框收密码；**密码不进入模型的上下文**；请求带签名、有超时。
- **`Ctrl+Z` 挂起**：正确处理 SIGTSTP 和 SIGCONT，恢复后重绘；临时把终端交给 `$EDITOR` 的时候也同样处理。

**插件仓库里做的**：

- 权限插件：连续 3 次选择更宽松的选项时，询问要不要设成默认，选“以后再说”后 7 天内不再问；
- 子代理插件：子代理那一行实时显示它当前在做什么（比如“正在读 X”）；按 `↓` 或 `/agents` 打开 Agents 浮层，`Enter` 进入某个子代理的对话视图，`Esc` 返回；后台任务和子代理放在同一个列表里，可以中止。完整设计见第 5.12 节第四部分；
- `btw` 插件：浮层里提旁支问题，不打断主任务；
- 等待时的小提示（用户确认要）：模型工作时，在 spinner 旁边偶尔显示一条使用技巧，不占用输入框；也可以作为状态栏的一个 segment（照 Kimi 的 `tips`）。

## 7. 里程碑（只算核心）

**阶段一：MVP，能当日常工具用**
1. 原语：proc、fs、http/sse、json、crypto、text、task、store、ui（基础部分）
2. 插件内核：ctx、服务、inject、dispose、emit/bail/waterfall、`/reload`
3. TUI：差量渲染器、提交到滚动历史、输入框、流式 Markdown、组件区、`invalidate` 加组件树缓存、状态栏、工具调用的精简版和展开版、`Ctrl+T` 浮层、Esc 中断、主题、快捷键配置
4. 第 5.2 节标为“一”的内置插件
5. headless：`mare -p`，输出最终文本或 JSON 事件流

**阶段二：核心补全**
1. 第 5.2 节标为“二”的内置插件：compaction、`provider-anthropic`、`provider-openai-compat`、`provider-google`
2. 弹窗、选择列表组件
3. agent 运行器原语、白名单 Lua VM
4. 包管理（`mare pkg`）和项目信任
5. RPC 模式、ACP 服务、进程沙箱选项

阶段二完成后，核心就提供了插件仓库需要的全部原语，可以开始开发 mare-plugins。

**日常使用的验收场景**（手动走一遍，全部通过才算“能当日常工具用”）：

1. **长会话**：连续工作到接近上下文上限，自动 compaction 正常触发，压缩后还能继续正确地完成任务；
2. **中断**：模型正在执行一条耗时的命令时按 Esc，命令被停下，排队的消息回到输入框，接着可以正常对话；
3. **异常退出后续接**：在执行有副作用的工具时直接杀掉进程，用 `mare -c` 续接，会话完整，那次调用被标为结果未知，模型会先检查再决定；
4. **长时间运行的命令**：跑一个超过 120 秒的测试，命令自动转成后台任务，结束时 agent 收到通知并继续；
5. **在 herdr 里使用**：状态在 working、blocked、idle 之间切换正确；herdr 重启后能用恢复命令续接会话；
6. **用订阅登录**：从零开始用 ChatGPT 订阅登录，token 过期后自动刷新，全程不用手动处理。


## 8. 测试策略（轻量，不拖慢开发）

- **只测会坏、而且坏了不容易察觉的东西**：
  - SSE 和 Responses API 的解析；
  - hashline 的锚点生成、校验和应用，以及 `apply_patch` 的解析和应用；
  - 插件内核的生命周期（dispose 之后必须把东西回收干净）；
  - 会话 JSONL 的读写往返。
- 每个 provider 准备一份录制好的 SSE fixture，离线回放，不烧 token。
- TUI 不写快照测试，靠手动跑。
- 不追求覆盖率，不搞 CI 矩阵：`cargo test` 加 `cargo clippy` 就够了。
- 在测试里加一个 `faux` provider（按脚本返回固定响应），用来跑通 agent loop 的端到端测试。也就一两个用例。
- **另外只补 6 个针对核心不变量的测试**（第 3.6 节，这些出了错最不容易察觉）：
  1. 绕过沙箱：用一个普通插件注册的工具，在工具执行上下文里调用 `mare.fs` 写工作区以外的文件，必须被拒绝；
  2. 策略类 hook（包括 RPC 宿主的回调）超时、断连、返回无效结果时，必须按拒绝处理；多个策略里只要有一个拒绝就拒绝；
  3. 有副作用的工具执行到一半时进程被杀，续接后这个调用被标记为 `outcome_unknown`，没有被自动重放；
  4. RPC 回调进行中，宿主取消或者断开连接，mare 能正确收尾；
  5. 中断和退出后，所有子进程（包括后台任务）都被清理；
  6. 在 PTY 里运行 TUI，退出（正常退出、`Ctrl+C`、SIGTERM）后，终端状态恢复正常。
- 沙箱相关的测试在 macOS 和 Linux 上都要跑（CI 已经覆盖两个平台）。

## 9. 配置

**配置就是 Lua**，和插件用同一种语言，参考 WezTerm 的 `wezterm.lua` 和 Neovim 的 `init.lua`。没有 TOML 配置文件。

`~/.config/mare/init.lua`：

```lua
mare.setup {
  model = "openai/gpt-6.1-terra",  -- 认证方式由 /login 决定：ChatGPT 订阅或 API key
  effort = "xhigh",
}

-- 插件配置：覆盖插件的默认值
mare.plugin("tools", { bash_timeout_ms = 120000 })

-- 要装的包（第 3.3 节）
mare.packages { { "signalridge/mare-plugins", only = { "mcp", "todo" } } }

-- 自己注册的工具（第 5.6 节）
mare.tool.command { name = "grep", ... }

-- 可以写逻辑：按机器、按环境变量区分
if mare.env.hostname():match("^work") then
  mare.setup { model = "openai/gpt-6.1-terra", effort = "high" }
end
```

- 项目里的 `.mare/init.lua` 在用户配置之后执行，只在信任的项目里加载；
- **mare 在运行时修改的设置，不写回 `init.lua`**：比如 `/model`、`/effort` 选过的值，写进 `~/.local/state/mare/state.json`，下次启动时作为默认值，`init.lua` 里明确写了的值优先。这样 `init.lua` 可以完全交给 chezmoi 管理，不会被程序改动；
- 类型定义（`types/mare.lua`）同样覆盖 `mare.setup`、`mare.plugin`、`mare.packages`、`mare.tool`，写配置时也有补全和检查。

### 9.1 高度可配置（照 Neovim、WezTerm、Yazi）

**一、所有可调的值都是选项，并且能查**

- **核心选项**照 Neovim 的 `vim.o`：`mare.o.model`、`mare.o.effort`、`mare.o.theme`、`mare.o.notify`（何时发终端通知）、`mare.o.scroll_lines`、`mare.o.editor`（Ctrl+G 用的编辑器）等。读写都用 `mare.o.xxx`，写入后立即生效；
- **插件选项**放在每个插件的 `opts` 里，类型和默认值写进 `types/mare.lua`，写配置时有补全和类型检查。`mare.plugin(name, opts)` 做深度合并（照 lazy.nvim 的 `opts` 合并规则：表递归合并，列表整体替换）；
- **不做强制的 schema 校验**（照 pi 和 dsh），但类型不对、名字拼错（不存在的选项）时给出警告，并提示最接近的正确名字；
- **`/config`**：列出所有选项的当前值，以及这个值是从哪一层来的（默认值、用户配置、项目配置、命令行、运行时）。照 Neovim 的 `:verbose set`，能看到是哪个文件的哪一行设置的。

**二、配置分层，优先级从低到高**

| 层 | 来源 |
|---|---|
| 1 | 内置默认值（插件的 `opts`） |
| 2 | 运行时记住的选择（`state.json`，比如上次用 `/model` 选的模型） |
| 3 | 用户配置 `~/.config/mare/init.lua` |
| 4 | 项目配置 `.mare/init.lua`（只在信任的项目里加载） |
| 5 | 环境变量 `MARE_<选项名>`（方便脚本和 CI） |
| 6 | 命令行参数：专用参数（`--model`、`--thinking` 等），以及通用的 `--set key=value`（可以重复，照 `nvim --cmd`） |

`init.lua` 里明确写了的值，高于 `state.json` 里记住的值；用户在会话中手动切换（比如 `/model`）时，只影响当前会话，并写回 `state.json`。

**三、能定制的范围**

| 方面 | 怎么定制 |
|---|---|
| 内置插件 | 改 `opts`、关掉、整个替换、精简模式（第 3.5.1 节） |
| 工具 | 关掉、覆盖、自己注册（第 5.6 节）；**改工具的描述文字**：`mare.tool.describe("bash", "...")`，用来按自己的习惯调提示词 |
| 系统提示词 | 增加、删除、替换段落：`mare.prompt.section { name =, order =, text = }`、`mare.prompt.remove("name")`；也可以整个替换 |
| 模型和 provider | `mare.model{...}`、`mare.provider(...)`；按模型设置不同的选项（比如截断上限、编辑方式）：`mare.on("model/changed", fn)` |
| UI | 组件、样式、渲染器、主题（第 6.6 节） |
| 快捷键 | `mare.keymap.set` / `del`，默认快捷键也能改和删 |
| 斜杠命令 | 注册、覆盖、删除；可以给命令起别名：`mare.command.alias("m", "model")` |
| 事件 | 所有内置事件都能监听，用来插入自己的逻辑 |
| 按条件配置 | Lua 本身就能写条件：按主机名、按项目路径、按环境变量、按当前模型 |

**四、改了马上生效**

- `/reload config`：重新执行 `init.lua` 和项目配置，对比前后的差异，只重载受影响的插件，不用重启；
- 写入 `mare.o.xxx` 立即生效；
- 主题、样式、快捷键、提示词段落的修改，下一帧或者下一次请求就生效。注意：提示词段落一改，请求前缀就变了，缓存会失效一次。

**五、排查**

- `mare --clean`：不加载任何用户配置和插件；
- `mare doctor`：会检查配置里的拼写错误和类型错误；
- `/config` 查看每个值的来源。


## 10. 参考项目（本地 ghq 路径）

| 项目 | 路径 | 参考什么 |
|---|---|---|
| pi | `~/ghq/github.com/earendil-works/pi-mono` | `packages/ai`（provider 协议、Codex OAuth、模型目录）、`packages/agent`（loop）、`packages/coding-agent`（工具、会话树、compaction、提示词） |
| pi_agent_rust | `~/ghq/github.com/Dicklesworthstone/pi_agent_rust` | 把 pi 的逻辑用 Rust 实现的方式 |
| dsh | `~/ghq/github.com/deepseek-ai/deepseek-harness` | “一切皆插件”的组织方式、agent loop 插件化、compaction 策略插件。Web 相关的部分都不看 |
| Cordis | `~/ghq/github.com/cordiverse/cordis` | ctx、服务、inject、生命周期、事件分发 |
| Codex | `~/ghq/github.com/openai/codex` | 只参考非 UI 部分：`chatgpt`、`login`（ChatGPT OAuth 的 Rust 实现）、`codex-api`（Responses API）、`apply-patch`（直接参考它的解析和应用逻辑） |
| jcode | `~/ghq/github.com/1jehuang/jcode` | 两样：UI 的视觉（和 Kimi Code、Claude Code 并列，见第 6.3 节，不取全屏布局）和性能优化（分配器、启动速度）。其余功能都不参考 |
| Kimi Code | `~/ghq/github.com/MoonshotAI/kimi-code` | UI 的渲染器设计（`packages/pi-tui`）和视觉（`apps/kimi-code`） |
| Yazi | `~/ghq/github.com/sxyazi/yazi` | 暴露给 Lua 的 UI API 的设计（组件树和命名）、mlua 的异步插件、插件目录结构、`ya pkg` 包管理；插件第一次用到时才加载并缓存字节码（`yazi-runner/src/loader/loader.rs`） |
| oh-my-pi | `~/ghq/github.com/can1357/oh-my-pi` | hashline 编辑的实现 |
| Neovim | `~/ghq/github.com/neovim/neovim` | `runtime/lua/vim`：Lua API 的命名风格、`vim.system`/`vim.uv` 这类异步原语的设计；`plugin/` 和 `lua/` 两层的插件结构、`vim.loader` 字节码缓存（`runtime/lua/vim/loader.lua`） |
| lazy.nvim | `~/ghq/github.com/folke/lazy.nvim` | 声明式的包配置、git 安装、lock 文件、按需加载 |
| WezTerm | `~/ghq/github.com/wezterm/wezterm` | `wezterm.plugin.require`：直接用 git URL 引用插件；Rust 宿主加 mlua 的配置 API |
| mlua | `~/ghq/github.com/mlua-rs/mlua` | Lua 5.5 后端、async、UserData、环境表隔离 |

### 10.1 按模块对照

下表里的缩写：

- `PI` = `~/ghq/github.com/earendil-works/pi-mono/packages`
- `DSH` = `~/ghq/github.com/deepseek-ai/deepseek-harness/packages`
- `CORDIS` = `~/ghq/github.com/cordiverse/cordis/packages`
- `CODEX` = `~/ghq/github.com/openai/codex/codex-rs`
- `KIMI` = `~/ghq/github.com/MoonshotAI/kimi-code`
- `OMP` = `~/ghq/github.com/can1357/oh-my-pi/packages`
- `YAZI` = `~/ghq/github.com/sxyazi/yazi`

| mare 模块 | 主要参考 | 次要参考 |
|---|---|---|
| **架构：微内核加一切皆插件** | `DSH/core`（agent loop、tools、session 都是插件）、`DSH/README.md` | pi 的扩展 API（`PI/coding-agent/docs/extensions.md`） |
| **插件内核**：ctx、服务、inject、生命周期、事件分发 | `CORDIS/core/src`（`context.ts`、`service.ts`、`registry.ts`、`events.ts`、`fiber.ts`） | `CORDIS/hmr`（热重载） |
| **Lua 绑定**：mlua 的异步函数、UserData、把 Rust 能力暴露给 Lua | `YAZI/yazi-binding/src`、`YAZI/yazi-plugin` | `~/ghq/github.com/wezterm/wezterm/lua-api-crates`、mlua 自带的示例 |
| **Lua API 的命名和风格** | Neovim `runtime/lua/vim`（`vim.system`、`vim.uv`） | Yazi 的插件文档 |
| **内置插件打包、运行时目录、类型定义** | `YAZI/yazi-macro/src/asset.rs`（`plugin_preset!`）、`YAZI/yazi-plugin/preset`、`YAZI/.luarc.json` | Neovim `runtime/lua/vim/_meta`（LuaLS 类型定义） |
| **包管理** | `YAZI/yazi-cli/src/package`（`ya pkg`）、`~/ghq/github.com/folke/lazy.nvim/lua/lazy/manage`（git、lock、checker） | `~/ghq/github.com/wezterm/wezterm/lua-api-crates/plugin` |
| **项目信任** | `PI/coding-agent/src/core/project-trust.ts` | — |
| **agent loop**：steer 和 follow-up 队列、abort（三家并列，取各自所长） | pi：`PI/agent/src/agent-loop.ts`、`agent.ts`（最小循环、steer 和 follow-up 队列）；dsh：`DSH/core/agent-loop/src`（`agent.ts`、`inbox.ts`、`assistant-stream.ts`：循环本身是插件，执行器可替换，取消时保留已流出的文本）；Codex：`CODEX/core/src/session`（`turn.rs`、`input_queue.rs`、`turn_context.rs`：Rust 的轮次结构、插话排队和中断） | — |
| **会话树和存储格式**（三家并列，取各自所长） | pi：`PI/coding-agent/src/core/session-manager.ts`、`docs/session-format.md`（树形结构、`/tree` 和 `/fork`），Rust 写法看 `~/ghq/github.com/Dicklesworthstone/pi_agent_rust/src/session.rs`；dsh：`DSH/session`（`session-persistence-jsonl`；`session-checkpoint-policy`：模型请求和有副作用的工具调用之前先落盘，崩溃后从记录恢复，中断的工具标为结果未知，第 3.6 节就是照它；`session-projection`：从事件日志派生 todo、统计等当前状态；`session-format-v*-to-v*`：格式版本迁移）；Codex：落盘、恢复和并发写见下面的“会话落盘”一行（以 Codex 为主） | — |
| **compaction**（三家并列，取各自所长） | pi：`PI/coding-agent/src/core/compaction`（`compaction.ts`、`branch-summarization.ts`：结构化摘要、分支摘要）；dsh：`DSH/compaction`（`compaction-basic`；`compaction-tool-result-pruner`：先修剪超大工具结果，往往不用摘要就够了；`compaction-image-offload`：旧图片换成文件路径）；Codex：`CODEX/core/src`（`compact.rs`、`compact_token_budget.rs`；`compact_remote.rs`、`compact_remote_v2.rs`：OpenAI 服务端压缩，用 Codex 订阅或 Responses API 时优先用它） | — |
| **系统提示词、AGENTS.md、skills** | `PI/coding-agent/src/core/system-prompt.ts`、`resource-loader.ts`、`skills.ts` | `DSH/context/agent-instructions`、`DSH/skill` |
| **`@` 文件引用** | `DSH/context/file-reference` | — |
| **provider 抽象和模型目录** | `PI/ai/src`（`types.ts`、`model-catalog.ts`、`models.ts`） | — |
| **Responses API（API key 和 Codex 订阅）** | `CODEX/codex-api`（官方实现，请求格式以它为准） | `PI/ai/src/api/openai-responses.ts`、`openai-codex-responses.ts`、`openai-responses-shared.ts`（TypeScript 的同一套实现，对照着看） |
| **Codex OAuth 登录** | `PI/ai/src/auth/oauth/openai-codex.ts`、`callback-server.ts` | `CODEX/login/src`（`pkce.rs`、`server.rs`，Rust 实现） |
| **Anthropic / Chat Completions / Google** | `PI/ai/src/api/anthropic-messages.ts`、`openai-completions.ts`、`google-generative-ai.ts` | — |
| **请求重试** | `PI/ai/src/utils/retry.ts`、`provider-retry.ts` | `DSH/llm/llm-retry` |
| **用量统计** | `DSH/llm/token-meter` | `PI/coding-agent/src/core/cache-stats.ts` |
| **工具：read、write、bash、截断、执行器**（三家并列，取各自所长） | pi：`PI/coding-agent/src/core/tools`（`read.ts`、`write.ts`、`bash.ts`、`truncate.ts`：工具描述和截断规则）；dsh：`DSH/core/tools/src`（`pipeline.ts`、`batch.ts`、`executor.ts`）、`DSH/core/tool-executor-native`（并行安全的调用可以重叠，独占调用作为屏障，结果按模型给出的顺序返回）、`DSH/fs`（`tool-fs`、`tool-str-replace-editor`）；Codex：`CODEX/core/src/tools`（`orchestrator.rs`、`parallel.rs`、`approvals.rs`、`handlers/shell.rs`）、`CODEX/core/src/unified_exec`（Rust 的 PTY、进程组、超时后结束进程、输出流式回传） | — |
| **hashline edit** | `OMP/coding-agent/src/edit`（`hashline-compact.md`、`normalize.ts`、`auto-repair.ts`） | `OMP/tui/src/tools/hashline-format.ts` |
| **apply_patch** | `CODEX/apply-patch/src`（`parser.rs`、`streaming_parser.rs`、`seek_sequence.rs`） | — |
| **工具超时** | `DSH/guard/timeout-policy` | — |
| **命令执行和进程管理**：PTY、进程组、超时后结束整个进程树、输出边跑边回传、长输出只留头尾 | `CODEX/core/src/unified_exec`（`process_manager.rs`、`process.rs`、`async_watcher.rs`、`head_tail_buffer.rs`）、`CODEX/core/src/exec.rs`、`CODEX/process-hardening/src` | `PI/coding-agent/src/core/tools/bash.ts`、`DSH/core/tool-executor-native` |
| **会话落盘**：追加写、崩溃后恢复、多个进程同时写、按时间列出和搜索 | `CODEX/rollout/src`（`recorder.rs`、`reverse_jsonl_scanner.rs`、`session_index.rs`、`list.rs`、`search.rs`、`compression.rs`）、`CODEX/core/src/session/rollout_reconstruction.rs`。会话的树形结构仍然照 pi，崩溃检查点照 dsh 的 `session-checkpoint-policy`（第 3.6 节） | `DSH/session/session-persistence-jsonl` |
| **审批流程**：执行前请用户批准、批准结果在会话内缓存（“这次会话都允许”）、命令前缀规则、网络访问单独审批 | `CODEX/core/src/tools/approvals.rs`、`network_approval.rs`、`CODEX/execpolicy/src`（`policy.rs`、`rule.rs`、`decision.rs`、`amend.rs`：批准后把规则追加进策略）、`CODEX/core/src/exec_policy.rs` | `DSH/interaction`（`user-approval`、`permission-presets`）、`DSH/sandbox/sandbox-policy` |
| **命令解析**（前缀规则匹配、审批弹窗分段显示） | `CODEX/shell-command/src`（`bash.rs`、`powershell.rs`、`parse_command.rs`、`command_safety/`） | `KIMI/packages/tree-sitter-bash`（解析预算、失败即“无法分析”） |
| **headless 和 JSON 事件流**（三家并列，取各自所长） | pi：`PI/coding-agent/src/modes/print-mode.ts`、`json-event.ts`、`docs/json.md`；dsh：`DSH/sdk/protocol/src`（事件和通知的类型定义）；Codex：`CODEX/exec/src`（`event_processor_with_jsonl_output.rs`、`exec_events.rs`：`codex exec --json` 的事件格式） | — |
| **RPC 模式**（三家并列，取各自所长） | pi：`PI/coding-agent/src/modes/rpc`、`docs/rpc.md`（命令集）；dsh：`DSH/sdk/protocol/src`（`transport.ts`、`types.ts`：按换行分帧的 JSON-RPC 2.0）、`DSH/sdk/server/src`；Codex：`CODEX/app-server-protocol/src/protocol`、`CODEX/app-server/src`（线程和轮次的协议设计、审批请求走 RPC 回到客户端） | — |
| **ACP 服务** | `DSH/acp/acp` | — |
| **agent 运行器原语**（给子代理用） | `DSH/subagent/subagent`、`subagent-spawn-in-process`、`subagent-fork-in-process` | — |
| **workflow 多代理编排** | 机制：`DSH/workflow/workflow`、`workflow-ptc`、`tool-workflow`、`DSH/client/ui-workflow-run`（记录和展示）；面板：`KIMI/apps/kimi-code/src/tui/components/messages/agent-swarm-progress.ts`、`agent-swarm-progress-estimator.ts`、`agent-group.ts`、`background-agent-status.ts` | — |
| **TUI 渲染器和组件模型** | 各家分工见第 6.4.1 节：组件模型和浮层照 `KIMI/packages/pi-tui/src`；写进滚动历史、流式 Markdown、缩放重建照 `CODEX/tui/src`（`insert_history.rs`、`markdown_stream.rs`、`streaming/`、`app/resize_reflow.rs`）；差量、外部输出、选区照 `~/ghq/github.com/sst/opentui/packages`（`core/src/renderer.ts`、`native/src/renderer.zig`） | Bubble Tea v2（`~/ghq/github.com/charmbracelet/bubbletea` 的 `cursed_renderer.go`、`termcap.go`）、Ink（`~/ghq/github.com/vadimdemedes/ink/src`）、jcode 的 `jcode-render-core` 和对比测试 |
| **视觉和每类消息的展示**（三者并列） | `KIMI/apps/kimi-code/src/tui`（`components/messages`、`components/editor`、`components/dialogs`、`theme/`）；jcode 的 `crates/jcode-tui-markdown`、`jcode-tui-tool-display`、`jcode-tui-style`、`jcode-tui-anim`；Claude Code（只看实际效果） | — |
| **快捷键和主题** | `KIMI/docs/en/reference/keyboard.md`、`KIMI/apps/kimi-code/src/tui/theme`；jcode 的 `jcode-tui-core`（keybind）、`jcode-tui-style`；Claude Code 的快捷键 | — |
| **UX：交互流程**（斜杠命令、会话选择、模型选择、插话和排队、中断、`!` 命令、粘贴、通知、`Ctrl+T`、长任务的进度显示） | `KIMI/docs/en/guides/interaction.md`、`KIMI/docs/en/guides/sessions.md`、`KIMI/docs/en/reference/slash-commands.md`、`KIMI/apps/kimi-code/src/tui`（`commands/`、`controllers/`、`components/`）；jcode 的 `jcode-tui`、`jcode-tui-session-picker`、`jcode-tui-tool-display`、`jcode-tui-usage-overlay`；Claude Code（看实际使用效果和官方文档） | — |
| **Rust 里的终端细节** | `~/ghq/github.com/Dicklesworthstone/pi_agent_rust` | jcode 的 `jcode-tui-core` |
| **性能优化**（分配器、启动速度） | jcode | — |
| **界面外壳**（第 6.3.1 节） | Yazi：`~/ghq/github.com/sxyazi/yazi` 的 `yazi-config/preset/theme-dark.toml`、`theme-light.toml`（各段样式和 flavor 结构），`yazi-plugin/preset/components`（`status.lua`、`modal.lua`、`tasks.lua`、`tabs.lua`、`header.lua`）；lazygit：`~/ghq/github.com/jesseduffield/lazygit` 的 `docs/Config.md`（`gui.theme`、`border`、`portraitMode`、`nerdFontsVersion`、`showListFooter`），`pkg/gui/options_map.go`（按键提示行）、`menu_panel.go`（按键菜单）、`context/list_context_trait.go`（列表和选中行） | — |

## 11. 决策记录

- Rust 而不是 Go：gopher-lua 性能一般，而且只有 Lua 5.1；mlua 支持 Lua 5.5 和完善的异步；Codex、jcode、pi_agent_rust 提供了现成的 Rust 参考。
- Lua 而不是 QuickJS：在“原生宿主加插件”这个架构里，JS 的 npm 和 JIT 优势用不上，Lua 更轻、更快、嵌入更简单。
- Lua 5.5 而不是 Luau：Luau 主要用在 Roblox 和游戏里，开发工具领域几乎没有先例；Yazi（Lua 5.5）、WezTerm（Lua 5.4）、Neovim（LuaJIT）都用标准 Lua，生态、资料和可参考的代码都更多。Luau 的三个优势在 mare 里用处不大：类型用 LuaLS 的类型定义代替；自用不需要给插件做沙箱，只有 codemode 需要，单独开一个白名单 VM 就行；插件只做调度，用不上它的性能。
- Lua 5.5 而不是 LuaJIT：LuaJIT 的纯计算更快，但停在 Lua 5.1 语法，没有 64 位整数和 `<close>`；插件只做调度，热路径都在 Rust 原语里，性能差距用不上。
- 不兼容 pi：自用，API 按自己顺手的方式设计。
- 核心部分（agent loop、会话、compaction、工具、headless、RPC）不只照 pi，pi、dsh、Codex 三家并列，取各自所长：pi 的循环精简、会话树独有；dsh 的插件化循环、崩溃检查点、先修剪工具结果再摘要；Codex 是同语言（Rust）的生产级实现。Responses API、命令执行和进程管理、会话落盘、审批流程这四块以 Codex 为主（第 10.1 节）。
- 配置用 Lua 而不是 TOML：配置和插件同一种语言，能写条件和函数；程序运行时改的设置写进单独的 state.json，`init.lua` 只归用户（和 chezmoi）管理。
- 不做 Web：单进程，TUI 只是事件总线的一个订阅者，headless 模式几乎不需要额外成本。
- 主屏幕而不是全屏：保留终端原生的搜索、滚动和复制；弹窗和组件区足够承载插件 UI（以前的 pi 扩展都是在这个模式下做的）；折叠展开用“历史放精简版、`Ctrl+T` 看展开版”。
- 默认配色「薄暮」：灰色骨架用成熟的 Catppuccin，主色（蓝紫）和撞色（粉橙）是 mare 自己的，不和 Claude 的橙色撞；启动 logo 照 slipway 的像素字和错位阴影（第 6.3.2 节）。
- 对话内容照 Claude Code、Kimi Code（无边框、安静），界面外壳照 Yazi 和 lazygit（圆角边框、焦点高亮、按键提示行、模式胶囊、通知卡片）：前者保证长时间阅读不累，后者保证弹窗和面板好看、操作一目了然。
- 视觉和 UX 以 Claude Code、Kimi Code 为主，jcode 和 Codex 的展示细节可以借鉴，不参考 pi；渲染器移植 Kimi Code 维护的 pi-tui fork（`@moonshot-ai/pi-tui`），不用 ratatui。
- 多代理编排做 workflow（脚本编排），不单独做 swarm 工具：swarm 只能“一个模板配 N 个 item”单层扇出，workflow 能做多阶段、反驳验证和循环，而且 mare 的编排脚本天然就是 Lua；机制、工具接口、记录全部照 dsh；另外加了 `/workflow on|off` 开关，默认关闭，不靠关键词触发；单层扇出用 workflow 的 `parallel` 写，不做 `/swarm` 命令，只借用 Kimi 的进度面板。
- 权限插件内置并默认启用，预设名照 Codex（`read-only` / `auto` / `full-access`），不信任的项目默认只读：mare 不只自己用，默认完全放开对别人不安全；`safe` 会被误解成没有风险，`yolo` 是俚语。
- 核心照 pi / dsh 的风格精简：内置 5 个工具，grep、find 等由用户自己注册（第 5.6 节）、Rust 核心里没有权限逻辑、没有风险分级、配置不做 schema 校验、token 存文件不接钥匙串。省下的精力放在 UI 的渲染质量上。
