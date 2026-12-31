# 交互界面

mare 终端 UI 的工作方式：全屏与内联模式、输入编辑器、键位、斜杠命令、文件提及、shell 命令、排队消息、对话记录和通知。

mare 默认在终端的备用屏幕中全屏运行：对话在固定于底部的输入框和状态栏上方滚动，滚动、鼠标和复制都由 mare 自己处理。使用 `--no-alt-screen`，或在无法承载全屏的终端上，它改为在主屏幕中内联运行：已完成的输出（消息、工具调用、差异）写入终端正常的回滚缓冲区，只有屏幕底部是动态的。见[全屏与内联模式](#全屏与内联模式)。启动方式：

```sh
mare                       # new session
mare "explain this repo"   # new session, first prompt already sent
mare -c                    # continue the last session in this directory
```

## 输入编辑器

输入提示词，按 Enter 发送。

| 按键 | 动作 |
| --- | --- |
| `Enter` | 发送。Enter 前如果以 `\` 结尾，则改为插入换行。 |
| `Shift+Enter`、`Ctrl+J` | 插入换行。 |
| `Left` / `Right`、`Ctrl+B` / `Ctrl+F` | 按字符移动。 |
| `Alt+Left` / `Alt+Right`、`Alt+B` / `Alt+F` | 按单词移动。 |
| `Home` / `End`、`Ctrl+A` / `Ctrl+E` | 行首 / 行尾。 |
| `Up` / `Down`、`Ctrl+P` / `Ctrl+N` | 在行间移动；在第一行或最后一行时，浏览提示词历史。 |
| `Backspace`、`Ctrl+H`；`Delete`、`Ctrl+D` | 删除一个字符。输入为空时按 `Ctrl+D` 退出。 |
| `Ctrl+W`、`Alt+Backspace` | 删除前一个单词。 |
| `Alt+D` | 删除后一个单词。 |
| `Ctrl+U` / `Ctrl+K` | 剪切到行首 / 行尾。 |
| `Ctrl+Y`、`Alt+Y` | 粘贴最近剪切的文本；循环切换更早的剪切内容。 |
| `Ctrl+_`、`Ctrl+7` | 撤销输入中的修改。 |
| `Ctrl+G` | 在外部编辑器中编辑输入。 |
| `Up` 之后按 `Ctrl+R` | 搜索提示词历史。 |
| `Tab` | 补全 `@file`、`$skill` 或 `/command`。 |

大段粘贴会在输入框中折叠成占位符，发送时再展开。提示词历史保存在 `~/.local/state/mare/history.jsonl`（或 `$XDG_STATE_HOME/mare` 下）。设置 `prompt_history = "memory"`（或 `MARE_PROMPT_HISTORY=memory`）可只在本次运行中保留。`--no-session` 运行从不写入它。删除该文件即可清空。

插件可以在 agent 空闲时于空输入框中显示一条建议。它只是占位文字：不会被发送，也不会成为输入内容。

并非所有终端都能区分地发送 `Shift+Enter` 和 `Alt+Enter`。运行 `/terminal-setup` 检查你的终端并查看如何修复。

### 外部编辑器

`Ctrl+G` 把输入交给编辑器，编辑器成功退出后再把结果放回来。mare 依次使用 `editor` 选项、`$VISUAL`、`$EDITOR`（跳过空值），最后按平台选择首个可用的默认编辑器（Unix 为 `vi`、`nano`、`vim`；Windows 为 `notepad`、`nano`、`vim`、`nvim`）。值里可以带参数，例如 `code --wait`。

```lua
-- ~/.config/mare/init.lua
mare.setup { editor = "nvim" }
```

### 键位

下面是默认键位。在空输入上按 `?`，或运行 `/hotkeys`，可以查看当前生效的列表，包含你的修改。

| 按键 | 动作 |
| --- | --- |
| `Esc` | 中断智能体。空闲时快速连按两次会打开回退选择器（`/undo`）。 |
| `Ctrl+C` | 关闭菜单、清空草稿、中断正在运行的工作。在空闲的空输入上连按两次则退出。 |
| `Ctrl+D` | 输入为空时退出。 |
| `Ctrl+O` | 在紧凑和展开的工具输出与思考内容之间切换。 |
| `Ctrl+T` | 打开对话记录视图。 |
| `Ctrl+S` | 把输入送入正在运行的这一轮（引导）。 |
| `Alt+Enter` | 把输入作为后续消息排队（支持 Kitty keyboard 的终端）。不支持该协议的终端（如 Apple Terminal、Windows）请使用 `Ctrl+Q`。 |
| `Ctrl+V` | 粘贴剪贴板中的图片。在 Windows 上该键是 `Alt+V`。 |
| `Ctrl+B` | 把智能体正在运行的 `bash` 工具命令移到后台（不适用于用户 `!cmd` shell 模式命令，后者按 `Esc` 中断）；没有运行中的命令时，光标左移。 |
| `Ctrl+L` | 重绘屏幕。 |
| `Ctrl+Z` | 挂起 mare（用 `fg` 恢复）。在[可分离的会话](background.md)中，默认键位运行 `detach`，释放终端并继续运行。Windows 上不可用。 |
| `Alt+S` | 选择模式：用鼠标在动态区域拖动选择文本；松开即复制。 |
| `?` | 列出所有键位（在空输入上）。 |

可以用 `mare.keymap.set` 重新绑定其中任何一个；见[键位映射](../configure/keymaps.md)。

## 斜杠命令

在输入开头键入 `/` 会打开命令列表，用方向键选择，再按 `Tab` 或 `Enter`。`/help` 列出所有命令，`/commands` 打开一个可浏览的列表并运行你选中的命令，`/skills` 对[技能](context.md)做同样的事。

| 分组 | 命令 |
| --- | --- |
| 会话 | `/new`（`/clear`）、`/resume`（`/sessions`）、`/name`、`/undo`、`/rewind`、`/fork`、`/clone`、`/tree`、`/compact`、`/export`、`/copy`、`/delete`、`/archive` |
| 模型 | `/model`、`/effort`、`/fast`、`/login`、`/logout` |
| 上下文 | `/init`、`/memory`、`/context`、`/add-dir` |
| 安全 | `/permission`（`/permissions`）、`/yolo`、`/approval` |
| 检查 | `/status`、`/usage`、`/diff`、`/jobs`、`/mcp`、`/doctor`、`/config`、`/debug` |
| 界面 | `/theme`、`/language`、`/statusline`、`/hotkeys`、`/terminal-setup`、`/show-reasoning`、`/notifications` |
| 其他 | `/btw`、`/reload`、`/plugins`、`/exit`（`/quit`） |

命令列表取决于启用了哪些插件，所以请以 `/help` 为准查看你安装中的权威列表。完整参考见[斜杠命令](../reference/slash-commands.md)。

你可以在 `init.lua` 中用 `mare.command.alias("m", "model")` 添加自己的短名称。

## 文件提及

输入 `@` 并开始写路径。`Tab` 会在工作目录以及用 `/add-dir` 添加的任何目录下的文件中做模糊匹配并补全。

```text
review @src/main.rs and compare it with @"docs/old design.md"
```

发送时，mare 会把每个被提及文件的内容附加到你的消息上。带空格的路径使用 `@"..."`。目录会作为列表附加。无法附加的引用不会被悄悄丢弃：消息中会多出一行说明原因（缺失、二进制、过大、被拒绝）并指向 `read` 工具的提示。限制是每个文件 100 KiB、每条消息 256 KiB；两者都是 `file-ref` 插件的选项（`max_bytes`、`max_total_bytes`）。

```lua
mare.plugin("file-ref", { max_bytes = 200 * 1024 })
```

## Shell 命令

在空输入上键入 `!` 进入 shell 模式，然后输入命令：

```text
!git status           runs the command; command and output go into the context
!!cat .env.example    runs the command; the output is shown but not added to the context
```

命令使用与智能体 `bash` 工具相同的已配置 shell 程序和 prelude，并同样适用 `bash` 工具的 `env_include` 和 `env_exclude` 过滤策略，但它是一个独立的进程，不共享智能体 shell 的状态（工作目录、导出的变量）。`Esc` 或 `Ctrl+C` 可中止它。在空的 shell 提示符上按 Backspace 会退出 shell 模式。如果智能体正忙，输出会在当前工具结果之后送达，类似一条引导消息。模型最多看到输出的 2000 行或 50 KiB（中间部分会被截去）。

你自己输入的 shell 命令不会经过审批提示，因为它们是你的命令。策略涵盖的范围见[权限](permissions.md)。

## 智能体运行时的操作

智能体工作时，你可以继续输入。

- `Enter` 把你的消息排入队列。它会显示在输入框上方，直到智能体取走，然后变成一条普通用户消息。
- `Ctrl+S` 引导：文本被注入正在运行的这一轮，并在当前工具调用结束后送达。
- `Alt+Enter` 把消息作为后续消息排队，效果与忙碌时按 `Enter` 相同。
- 输入为空时，`Up` 选中一条排队的消息；`Up` 和 `Down` 在它们之间移动，`Enter` 把选中的消息载入输入框进行编辑，`Delete` 删除它，`Esc` 退出选择。
- 有消息排队时在空输入上按 `Enter` 会打开一个菜单：立即引导、中断并发送，或继续排队。
- `Esc` 中断这一轮。在空闲的空输入上连按两次 `Esc` 会打开 `/undo` 选择器。在 `!cmd` 运行时按 `Esc` 只会中止该命令。

`/btw <question>` 提出一个顺带的问题，答案显示在输入框上方的小组件中，不会加入对话。

## 全屏与内联模式

`terminal.alternate_screen` 决定使用哪种模式：

| 值 | 模式 |
| --- | --- |
| `"auto"`（默认） | 全屏；`TERM=dumb` 或在 Warp（`TERM_PROGRAM=WarpTerminal`）中时改为内联。 |
| `"always"` | 始终全屏。 |
| `"never"` | 始终内联。 |

`mare --no-alt-screen` 让本次会话以内联方式运行；要长期生效，在 `init.lua` 中设置 `mare.o.terminal.alternate_screen = "never"`。

`/tui fullscreen` 和 `/tui inline` 切换正在运行的 TUI，一轮进行到一半时也可以；单独的 `/tui` 切到另一种模式。这个选择只对本次会话有效，不会保存。无论 `terminal.reflow.mode` 如何，`/tui inline` 都把对话写在终端已有内容的下方，不清除任何内容；最多写入最新的 `terminal.reflow.max_rows` 行。切换前请先关闭对话记录视图（`Ctrl+T`）。

### 全屏

| 键 | 操作 |
| --- | --- |
| `PageUp` / `PageDown`、`Shift+PageUp` / `Shift+PageDown` | 将对话滚动一页。 |
| `Ctrl+Home` / `Ctrl+End`、`Alt+<` / `Alt+>` | 顶部 / 底部。 |
| `Ctrl+Up` / `Ctrl+Down`、`Ctrl+Shift+Up` / `Ctrl+Shift+Down` | 跳转到上一条 / 下一条提示词。 |
| `F4` | 聚焦工具和思考块（`Up`/`Down` 或 `Tab`/`Shift+Tab` 移动，`Enter`/`Space` 展开/收起，`Esc`/`F4` 离开；其他任意键会回到编辑器输入）。 |

比窗口更宽的代码行会折到下一行显示，而不是被截断。最后一列始终预留给滚动条，对话超出视口高度时显示滑块；拖动滑块，或点击轨道任意位置让滑块居中到该行。鼠标滚轮滚动对话。按住左键拖动可选中文本，松开即复制到剪贴板（通过 SSH 时使用 OSC 52）。屏幕上折行的一行会作为一整行复制。拖动到对话的首行或末行会滚动对话，按住左键时滚轮也会滚动对话，因此选区可以超过一屏。向上滚动后，新的输出不会移动视图，底行会出现一个标签（`↓ Back to bottom`，有新内容到达后变为 `↓ New output`），表示你没有在跟随输出；点击它或按 `Ctrl+End` 回到底部。

点击工具调用或思考块的第一行，只展开这一个块；再点一次收起，点击的那一行在屏幕上的位置不变。你的选择会一直保留，直到下一次 `Ctrl+O` 重新设置所有块。块的其他行不响应点击，因此选择文本不会展开或收起任何块。内联模式没有单个块的选择。

退出时终端会恢复到 mare 启动前的样子，对话不会留在回滚缓冲区中；mare 只打印恢复该会话的命令（`mare -r <id>`）。用这条命令或 `mare -c` 重新打开会话，或在退出前运行 `/export` 保存一份 Markdown 副本。要把对话留在终端里，请在退出前运行 `/tui inline`。

### 内联

已完成的输出写入终端的回滚缓冲区，所以你可以用终端自带的工具滚动、搜索和复制；在 `Alt+S` 开启选择模式之前，鼠标归终端所有。终端宽度变化时，mare 会按新宽度重新渲染已写出的内容，由 `terminal.reflow` 控制方式：

| `mode` | 行为 |
| --- | --- |
| `"auto"`（默认） | 对话不超过 `max_rows` 时清空回滚缓冲区并重放对话；更长时只重绘可见屏幕，保留更早的回滚内容不变。 |
| `"full"` | 始终清空回滚缓冲区并重放最多 `max_rows` 行。 |
| `"preserve"` | 从不清空回滚缓冲区，只重绘可见屏幕。 |

`max_rows` 限制重放的行数：`0` 表示不限制；未设置时，mare 使用与该终端自身回滚容量相符的默认值（未知终端为 1000 行）。`Ctrl+O` 和 `/show-reasoning` 会改变已写出块的外观，所以无论 `mode` 如何，它们总是清空并重放。

## 对话记录视图

`Ctrl+T` 在浮层中打开 TUI 里显示的对话记录，工具输出和思考内容都已展开。恢复的会话只重放最后 30 条消息；每次 `/earlier` 再多显示 30 条，主视图和此浮层都会包含。按键遵循 `less` 和 Vim：

| 按键 | 动作 |
| --- | --- |
| `j` / `Down`、`k` / `Up` | 滚动一行。 |
| `Space`、`f`、`PageDown`；`b`、`PageUp` | 滚动一页。 |
| `g` / `Home`、`G` / `End` | 顶部 / 底部。 |
| `←` / `h` / `Ctrl+Up`、`→` / `l` / `Ctrl+Down` | 上一条 / 下一条提示词。 |
| `/`、`n`、`N` | 搜索、下一个匹配、上一个匹配。 |
| `y` | 复制阅读位置处的消息。 |
| `q`、`Ctrl+T` | 关闭。 |
| `Esc`、`Ctrl+C` | 清除搜索，然后关闭。 |

`Ctrl+O` 会在紧凑和展开模式之间就地切换工具输出和思考内容，同时作用于已提交的回滚记录和实时输出块。在全屏模式下，它还会清除你通过点击为单个块做的选择。

## 数学公式

回答中 `$…$` 或 `\(…\)` 之间的 TeX 会显示为 Unicode：`$\alpha^2 + \frac{a}{b}$` 显示为 α² + a/b。独立公式 `$$…$$` 或 `\[…\]` 单独占一个缩进行；它所在的行不能有其他文字，中间也不能有空行。支持希腊字母、运算符、箭头、上标和下标、`\frac`、`\sqrt`、`\mathbb`、`\mathcal`、`\mathbf`、`\text` 以及 `\left`/`\right`。含有其他内容或超过 4096 字节的公式以代码样式显示源码。不是公式的美元符号，例如 `$5$`、`$PATH$`、`$x$y` 或句子中的 `$$`，保持原样。

`/copy` 和对话记录视图中的 `y` 复制 TeX 源码；鼠标选择复制屏幕上显示的内容。在 [`mare.setup`](../configure/ui.md#其他外观选项) 中设置 `markdown = { math = false }` 可以关闭此功能。

## 图片

`Ctrl+V`（Windows 上为 `Alt+V`）把剪贴板中的图片附加到下一条消息。在支持图像协议（Kitty、iTerm2、sixel）的终端上，粘贴的图片和工具返回的图片会内嵌绘制；其他终端的对话记录显示 `[image]`。可以通过 `images` 插件的 `user`、`read`、`tools`、`max_rows` 和 `max_cols` 选项关闭内嵌绘制或改变大小。

## 状态栏

输入框下方的栏显示权限模式、模型和强度、模型的非标准速度、上下文仪表、工作目录、git 分支及其拉取请求（通过 `gh`）、已更改的文件、费用和配额。`/statusline` 切换各个片段，并把选择保存到 `state.json`。如果想改为运行你自己的命令，把一个 JSON 对象通过标准输入交给它，并显示它输出的第一行：

```lua
mare.plugin("statusline", { command = "~/bin/sl" })
```

布局和主题见 [UI](../configure/ui.md)。

## 通知

当耗时至少五秒的一轮结束，或 mare 在等你（一个问题或一次审批）时，若终端未获得焦点，它会发送终端通知：已知能显示的终端收到 OSC 9、777 或 99，其他终端则响铃。用 `notify` 插件调节：

```lua
mare.plugin("notify", { min_turn_ms = 10000, only_unfocused = true })
-- or run a program with a JSON event on stdin:
mare.plugin("notify", { cmd = { "notify-send-mare" } })
```

`cmd` 在无界面和 RPC 模式下也会运行。设置 `enabled = false` 可关闭该插件。
