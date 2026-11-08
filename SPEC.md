# mare — Spec

个人自用的终端 coding agent harness：核心用 Rust，插件用 Lua。

名字取自 lunar mare（月海）。Lua 在葡萄牙语里是“月亮”的意思，插件层就像月面上的“海”：核心是月球本体，插件铺在它表面。CLI 命令名就叫 `mare`。

## 1. 目标与非目标

**目标**
- 快：单个二进制，启动和交互都没有 Node 冷启动的开销。
- 插件强：除了原语以外，所有功能都是插件，包括 agent loop、provider、工具和 compaction；用户插件可以替换其中任何一个。
- 自用够用：覆盖 pi 和 dsh 里 harness 的基础功能，provider 覆盖 pi-ai 的基础协议。
- 核心精简（pi / dsh 风格）：只做必要的东西。命令风险分级、权限弹窗、长期记忆、embedding 这类功能不进核心，也不做内置插件；真的需要时再自己写插件。
- UI 好看：精简的是功能，不是观感。渲染质量是硬要求（见第 6.3 节）。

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

一个 Cargo workspace，代码拆成多个 `mare-*` crate，写法照搬 `~/ghq/github.com/sxyazi/yazi/Cargo.toml`：

```toml
[workspace]
resolver        = "3"
members         = ["mare-*"]
default-members = ["mare-cli"]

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
  - `bail`：第一个返回非 nil 的监听者生效，用于拦截，比如 `tool/before` 返回 `{ block = "..." }`；
  - `waterfall`：依次改写，用于 `request/build`、`context/transform`。
- **热重载**：`/reload [plugin]` 会 dispose 掉旧插件，在新的环境表里重新执行它的代码并 apply；依赖它提供的服务的插件也跟着依次重载。只做启动时的静态依赖解析（拓扑排序，遇到循环依赖直接报错），**不做**运行时响应式的服务替换。
- **加载顺序**：内置插件（打包进二进制）→ 已安装的包（`~/.local/share/mare/packages/*`）→ `~/.config/mare/plugins/*` → 项目里的 `.mare/plugins/*`（只有信任的项目才加载，见第 3.3 节）。同名插件后加载的覆盖先加载的。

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
| 运行模式 | 交互式 TUI、headless（`mare -p`）、JSON 事件流输出；RPC 模式和 ACP 服务（第二阶段） |
| agent 运行器原语 | 在新的 Lua VM 和 task 里跑一个独立的 agent loop，支持等待、取消、事件流。子代理、workflow、团队都建在它上面 |
| 白名单 Lua VM | 一个独立的 Lua VM，只开放指定的函数，给 codemode 用 |
| 进程沙箱选项 | `mare.proc.spawn` 支持 macOS seatbelt 配置（第二阶段） |
| 终端输入：Kitty 键盘协议 | 在 Ghostty、kitty、WezTerm 里启用增强的键盘协议，Shift+Enter 等组合键可用；不支持的终端自动退回（pi） |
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
| `tools-apply-patch`：Codex 的 `apply_patch` 格式，GPT 系模型默认使用 | Codex | 一 |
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
| `/debug`：查看日志和最近的崩溃记录 | pi | 二 |

### 5.3 插件仓库（mare-plugins，之后再开发）

| 插件 | 来源 | 核心要提供 |
|---|---|---|
| `mcp`：stdio 和 HTTP、`/mcp` 管理 | pi、dsh | http/sse、proc、一次性本地回调监听 |
| `hooks`：兼容 Claude Code / Codex 格式的 shell hook（复用 herdr 状态 hook） | dsh | proc、事件 |
| `subagents`、`subagents-fork` | dsh | agent 运行器原语 |
| `workflow`：Lua 编排脚本（agent / parallel / pipeline / phase） | dsh | agent 运行器原语、白名单 VM |
| `team`：子代理之间共享的任务板 | dsh | agent 运行器原语 |
| `codemode`：模型写 Lua 脚本批量调用工具 | pi、dsh | 白名单 VM |
| `todo`、`plan-mode`、`ask-user`、`goal` | dsh | 组件区、弹窗和选择列表组件 |
| `jobs`：后台任务 | dsh | proc、task |
| `bash-persistent`：保持 cwd 和环境变量的 bash | dsh | proc |
| `web`：搜索和抓取 | dsh | http |
| `lsp` | dsh | proc（JSON-RPC over stdio） |
| `repeat-guard`：重复调用提醒 | dsh | 事件 |
| `spill`：超长输出存成文件、按需读取 | dsh | fs |
| `image-offload` | dsh | 事件 |
| `turn-changes`、`undo`：每轮改动摘要和撤销（基于 git 快照） | dsh、Codewhale | proc |
| `sandbox`：bash 的沙箱策略 | dsh | 进程沙箱选项 |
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
| `terminal`：交互式 PTY 会话（启动、写入、读取输出、发信号），用来操作 REPL、调试器这类交互式程序 | dsh | proc（PTY） |
| `review`：`/review` 开一个只读的一次性会话，审查当前改动或某个提交 | Codex、jcode | agent 运行器原语 |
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
| **对缓存友好** | 会话中途不改系统提示词和工具声明，保持请求前缀稳定，提高 prompt cache 命中率；需要补充的信息（比如新连上的 MCP server）作为一条新消息追加，不改动之前的内容；compaction 的摘要请求不写缓存 | 内核约定，所有插件遵守 |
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

## 6. UI

### 6.1 模式：主屏幕（和 Claude Code、Kimi Code 默认模式、pi 相同）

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
  render = function(width)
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

- 不用边框框住内容，靠留白、缩进和颜色深浅来分层；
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
- 代码块有语法高亮（syntect 加精选的少量语法和一个主题，控制体积）；
- truecolor 优先，终端不支持时退回 256 色；
- 不闪烁：差量渲染加同步输出（CSI 2026），窗口缩放时重新排版活动区；
- 动效克制：spinner 平滑，不做其他动画。

### 6.4 参考

| 方面 | 参考 |
|---|---|
| 渲染器、组件模型、浮层合成、输入框、Markdown、选择列表 | Kimi Code 的 `packages/pi-tui`（`tui.ts`、`tui-main-screen.ts`、`components/`、`editor-component.ts`） |
| 视觉和每类消息的具体展示 | 三者并列：Kimi Code 的 `apps/kimi-code/src/tui`（`components/`、`theme/`）；jcode 的 `jcode-tui-markdown`、`jcode-tui-tool-display`、`jcode-tui-style`、`jcode-tui-anim`；Claude Code（闭源，只能看实际效果） |
| Rust 里的终端细节（按键解析、bracketed paste、同步输出） | pi_agent_rust（同样在移植 pi 的 TUI）、jcode 的 `jcode-tui-core` |
| 暴露给 Lua 的 UI API | Yazi（组件树：`ui.Line`、`ui.Span`、`ui.Paragraph` 等） |

### 6.5 布局（阶段一）

已结束的内容进入滚动历史；底部活动区从上到下依次是：正在输出的消息、组件区、输入框、状态栏（模型、effort、上下文用量、git 分支）。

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
| Yazi | `~/ghq/github.com/sxyazi/yazi` | 暴露给 Lua 的 UI API 的设计（组件树和命名）、mlua 的异步插件、插件目录结构、`ya pkg` 包管理 |
| oh-my-pi | `~/ghq/github.com/can1357/oh-my-pi` | hashline 编辑的实现 |
| Neovim | `~/ghq/github.com/neovim/neovim` | `runtime/lua/vim`：Lua API 的命名风格、`vim.system`/`vim.uv` 这类异步原语的设计 |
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
| **agent loop**：steer 和 follow-up 队列、abort | `PI/agent/src/agent-loop.ts`、`PI/agent/src/agent.ts` | `DSH/core/agent-loop` |
| **会话树和存储格式** | `PI/coding-agent/src/core/session-manager.ts`、`PI/coding-agent/docs/session-format.md`；Rust 写法看 `~/ghq/github.com/Dicklesworthstone/pi_agent_rust/src/session.rs`（pi 的 JSONL 会话树的 Rust 版）和 `CODEX/rollout/src`（`recorder.rs`、`reverse_jsonl_scanner.rs` 从文件末尾快速读取、`list.rs`、`search.rs`） | `DSH/session/session-persistence-jsonl` |
| **compaction** | `PI/coding-agent/src/core/compaction`（`compaction.ts`、`branch-summarization.ts`） | `DSH/compaction/compaction-basic`、`DSH/compaction/compaction-tool-result-pruner` |
| **系统提示词、AGENTS.md、skills** | `PI/coding-agent/src/core/system-prompt.ts`、`resource-loader.ts`、`skills.ts` | `DSH/context/agent-instructions`、`DSH/skill` |
| **`@` 文件引用** | `DSH/context/file-reference` | — |
| **provider 抽象和模型目录** | `PI/ai/src`（`types.ts`、`model-catalog.ts`、`models.ts`） | — |
| **Responses API（API key 和 Codex 订阅）** | `PI/ai/src/api/openai-responses.ts`、`openai-codex-responses.ts`、`openai-responses-shared.ts` | `CODEX/codex-api` |
| **Codex OAuth 登录** | `PI/ai/src/auth/oauth/openai-codex.ts`、`callback-server.ts` | `CODEX/login/src`（`pkce.rs`、`server.rs`，Rust 实现） |
| **Anthropic / Chat Completions / Google** | `PI/ai/src/api/anthropic-messages.ts`、`openai-completions.ts`、`google-generative-ai.ts` | — |
| **请求重试** | `PI/ai/src/utils/retry.ts`、`provider-retry.ts` | `DSH/llm/llm-retry` |
| **用量统计** | `DSH/llm/token-meter` | `PI/coding-agent/src/core/cache-stats.ts` |
| **工具：read、write、bash、截断** | `PI/coding-agent/src/core/tools`（`read.ts`、`write.ts`、`bash.ts`、`truncate.ts`） | — |
| **hashline edit** | `OMP/coding-agent/src/edit`（`hashline-compact.md`、`normalize.ts`、`auto-repair.ts`） | `OMP/tui/src/tools/hashline-format.ts` |
| **apply_patch** | `CODEX/apply-patch/src`（`parser.rs`、`streaming_parser.rs`、`seek_sequence.rs`） | — |
| **工具超时** | `DSH/guard/timeout-policy` | — |
| **headless 和 JSON 事件流** | `PI/coding-agent/src/modes/print-mode.ts`、`json-event.ts`、`PI/coding-agent/docs/json.md` | — |
| **RPC 模式** | `PI/coding-agent/src/modes/rpc`、`PI/coding-agent/docs/rpc.md` | — |
| **ACP 服务** | `DSH/acp/acp` | — |
| **agent 运行器原语**（给子代理用） | `DSH/subagent/subagent`、`subagent-spawn-in-process`、`subagent-fork-in-process` | — |
| **TUI 渲染器和组件模型** | `KIMI/packages/pi-tui/src`（`tui.ts`、`tui-main-screen.ts`、`components/`、`editor-component.ts`、`paste-burst.ts`、`keys.ts`） | `PI/tui` |
| **视觉和每类消息的展示**（三者并列） | `KIMI/apps/kimi-code/src/tui`（`components/messages`、`components/editor`、`components/dialogs`、`theme/`）；jcode 的 `crates/jcode-tui-markdown`、`jcode-tui-tool-display`、`jcode-tui-style`、`jcode-tui-anim`；Claude Code（只看实际效果） | — |
| **快捷键和主题** | `PI/coding-agent/src/core/keybindings.ts`、`PI/coding-agent/docs/themes.md` | `KIMI/apps/kimi-code/src/tui/theme` |
| **Rust 里的终端细节** | `~/ghq/github.com/Dicklesworthstone/pi_agent_rust` | jcode 的 `jcode-tui-core` |
| **性能优化**（分配器、启动速度） | jcode | — |

## 11. 决策记录

- Rust 而不是 Go：gopher-lua 性能一般，而且只有 Lua 5.1；mlua 支持 Lua 5.5 和完善的异步；Codex、jcode、pi_agent_rust 提供了现成的 Rust 参考。
- Lua 而不是 QuickJS：在“原生宿主加插件”这个架构里，JS 的 npm 和 JIT 优势用不上，Lua 更轻、更快、嵌入更简单。
- Lua 5.5 而不是 Luau：Luau 主要用在 Roblox 和游戏里，开发工具领域几乎没有先例；Yazi（Lua 5.5）、WezTerm（Lua 5.4）、Neovim（LuaJIT）都用标准 Lua，生态、资料和可参考的代码都更多。Luau 的三个优势在 mare 里用处不大：类型用 LuaLS 的类型定义代替；自用不需要给插件做沙箱，只有 codemode 需要，单独开一个白名单 VM 就行；插件只做调度，用不上它的性能。
- Lua 5.5 而不是 LuaJIT：LuaJIT 的纯计算更快，但停在 Lua 5.1 语法，没有 64 位整数和 `<close>`；插件只做调度，热路径都在 Rust 原语里，性能差距用不上。
- 不兼容 pi：自用，API 按自己顺手的方式设计。
- 配置用 Lua 而不是 TOML：配置和插件同一种语言，能写条件和函数；程序运行时改的设置写进单独的 state.json，`init.lua` 只归用户（和 chezmoi）管理。
- 不做 Web：单进程，TUI 只是事件总线的一个订阅者，headless 模式几乎不需要额外成本。
- 主屏幕而不是全屏：保留终端原生的搜索、滚动和复制；弹窗和组件区足够承载插件 UI（以前的 pi 扩展都是在这个模式下做的）；折叠展开用“历史放精简版、`Ctrl+T` 看展开版”。
- 视觉对标 Claude Code、Kimi Code 和 jcode，不学 Codex；渲染器移植 pi-tui 的设计，不用 ratatui。
- 核心照 pi / dsh 的风格精简：内置 5 个工具，grep、find 等由用户自己注册（第 5.6 节）、没有权限系统、没有风险分级、配置不做 schema 校验、token 存文件不接钥匙串。省下的精力放在 UI 的渲染质量上。
