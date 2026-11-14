# 会话

mare 把对话存储在哪里，如何恢复、分叉、回退、压缩、导出和删除它们，以及崩溃后哪些内容会保留。

会话就是一次对话，以只追加的 JSONL 文件存储。每条记录都有 id 和父记录，所以会话是一棵树：回退或重试会创建分支，旧分支仍留在文件中。会话按工作目录分别保存。

## 会话存放在哪里

```text
~/.local/state/mare/sessions/<directory-slug>/<timestamp>_<id-suffix>.jsonl
```

状态目录遵循 `$XDG_STATE_HOME`（如果设置了 `MARE_HOME`，则为 `$MARE_HOME/state`）。`<directory-slug>` 是工作目录路径，其中除字母、数字、`.` 和 `_` 之外的每个字符都被替换为 `-`，再用 `--` 包起来。会话文件在写入第一条消息时才创建，而不是在启动时。属于某个会话的文件放在它旁边：`<name>.attachments`（从日志中移出的图片）和 `<name>.snapshots`（用于 `/rewind` 的文件备份）。

完整的文件布局见[文件](../reference/files.md)。

### 持久性与崩溃恢复

- 追加以整行为单位。末尾没有换行符的一行是撕裂写入：读取方会忽略它，下一次写入会将其截断。
- 在语义边界处（例如一条消息完整时），文件会用 `fsync` 刷到磁盘。写入或同步失败的批次会回滚到之前的长度。
- 以换行符结尾但无法解析的行被视为损坏。mare 绝不会以写入方式打开这样的文件，也不会重写它；你可以只读查看，或从稳定的快照分叉。
- 同一时间只有一个进程写入某个会话，通过会话旁边的锁文件强制保证。如果另一个进程已将其打开，mare 会提供只读视图或分叉。
- mare 打开会话时记录一个 `running` 标记，正常退出时记录一个 `closed` 标记。最后一个标记是 `running` 的会话是被中断的。它在 `/resume` 选择器中显示为已崩溃，`/continue` 可以恢复被中断的一轮。

## 恢复与继续

```sh
mare -c                      # most recent session in this directory
mare -c --all                # most recent session in any directory
mare -r                      # open the picker
mare -r 3f9a1c2e             # by id, or an unambiguous id prefix (headless)
mare -r "fix login bug"      # by name, case-insensitive (headless)
mare -r -2                   # the second most recent session here
mare -r ./some/session.jsonl # by file path
```

| 选项 | 含义 |
| --- | --- |
| `-c`、`--continue` | 继续此目录中最近的会话。 |
| `-r`、`--resume [VALUE]` | 按 id、名称、`-N` 或路径恢复。不带值时打开选择器。 |
| `--all` | 与 `-c` 或 `-r` 一起使用，查看所有目录的会话。 |
| `--fork-session` | 与 `-c` 或 `-r` 一起使用，在副本中继续，原会话保持不变。 |
| `--session-id ID` | 为新会话使用这个 id：8 到 64 个字母、数字、`-` 或 `_`。id 已存在则失败。 |
| `--name NAME` | 为新会话或恢复的会话命名。 |
| `--no-session` | 不保存会话。mare 仍可能写入运行时文件和每次运行的快照，工具也可以写文件。该会话无法恢复，并且与 `-c` 或 `-r` 一起使用会报错。 |

在交互式 UI 中，`-r <text>` 如果不是完整的 id、`-N` 或文件路径，就会打开选择器并把该文本作为搜索词。在无界面运行中，匹配多个会话的名称或前缀会报错并列出候选项；mare 从不替你选择“最新的”。找不到的会话是错误（退出码 1），绝不会悄悄新建会话。

如果你恢复的会话记录于另一个目录，TUI 会询问使用哪个目录。`session` 插件的选项 `resume_cwd` 接受 `"ask"`（默认）、`"current"` 或 `"session"`。

```lua
mare.plugin("session", { resume_cwd = "current" })
```

### 脚本

`mare session new` 在当前目录创建一个空会话并打印它的 id，这样脚本可以先创建会话，再向其中运行提示词：

```sh
id=$(mare session new --name nightly-review)
mare -p --resume "$id" "list the TODO comments in src/"
mare -p --resume "$id" "now rank them by risk"
```

`mare session` 接受与 `mare` 相同的启动选项（`--model`、`--approve`、`--cwd` 等），`--session-id` 让你预先选定 id。见[无界面模式](headless.md)。

## 会话内操作

| 命令 | 效果 |
| --- | --- |
| `/new`（`/clear`） | 开始新会话。旧会话保留在磁盘上。 |
| `/resume`（`/sessions`） | 打开选择器。`/resume all` 列出所有目录；`/resume search <text>` 进行过滤；`/resume <id or name>` 加载一个会话。一轮运行期间不可用。 |
| `/name <title>`（`/title`、`/rename`） | 给会话命名。不带标题时显示当前名称。 |
| `/fork` | 从你最近的一条消息分叉出新会话。`/fork pick` 让你选择消息。 |
| `/clone` | 把整个会话复制到一个新会话。 |
| `/tree` | 浏览会话树，并从任何较早的位置创建分支。 |
| `/label <text>` | 给树中的当前位置打标签。 |
| `/retry` | 在新分支上重新生成上一条回答。旧回答保留在它的分支上。 |
| `/continue` | 在崩溃或被终止后继续被中断的一轮。 |
| `/archive` | 将会话标记为已归档并开始新会话。文件保留。 |
| `/delete` | 确认后删除此会话。 |

选择器按键：`Ctrl+D` 删除、`Ctrl+R` 重命名、`Ctrl+S` 按创建时间或更新时间排序、`Ctrl+N` 只显示已命名的、`Ctrl+A` 显示已归档的、`Ctrl+X` 归档、`Ctrl+E` 展开、`Ctrl+T` 对话记录、`Ctrl+L` 更改布局。`session` 插件的选项 `picker_style` 可选 `"comfortable"`（默认）、`"dense"` 或 `"cards"`。

### 撤销与回退

`/undo` 和 `/rewind` 不同。

- `/undo` 把对话回退到某条提示词之前，并把该提示词文本放回输入框。磁盘上的文件保持原样。`/undo` 打开选择器；`/undo 2` 回退两条提示词。只有上次压缩之后的提示词可以撤销。在空闲的空输入上连按两次 `Esc` 会打开同一个选择器。被撤销的消息留在文件中它们自己的分支上（见 `/tree`）。
- `/rewind` 恢复文件。在任何工具写入、删除或重命名文件之前，mare 都会保存该文件的原始版本，`/rewind [turn]` 会把这些文件恢复到某一轮之前的样子。你可以在三者中选择：仅恢复文件、恢复文件和对话，或从那一轮起对对话做摘要。

`/rewind` 无法撤销 shell 命令所做的更改，该轮会对此作出说明。如果某个文件在那一轮之后被 mare 之外的程序修改过，它会被列出，确认后才会恢复。备份有上限（`changes` 插件的选项 `cap_bytes`，默认 64 MiB）；最旧的备份被清理后，会被报告为缺失。`/diff` 显示每一轮改动的文件。

### 压缩

长会话会被压缩，使其能放进模型的上下文窗口。原始消息始终保留在会话文件中。

```text
/compact                      compact now
/compact keep the migration plan   compact with a focus instruction
```

当用量越过阈值时，自动压缩会在请求前运行：阈值是窗口的 80% 与“窗口减去输出预留再减去 65,536 个 token”两者中较小的那个。它先尝试成本较低的阶段，一旦上下文足够小就停止：

1. `prune`：旧的工具输出被裁剪为头部和尾部，并附上原始内容位置的说明。
2. `offload`：较旧的图片被移到附件文件，并通过路径引用。最近的两张保持内嵌。
3. `remote`：provider 一侧的压缩，前提是 provider 支持。
4. `local`：由模型写出的结构化摘要，在之后的运行中与前一份摘要合并。

`compact` 插件的选项：

```lua
mare.plugin("compact", {
  auto = true,
  threshold_percent = 70,           -- or threshold_tokens = 150000
  summary_model = "openai/gpt-6.1-terra", -- a cheaper model for summaries
  keep_recent_tokens = 20000,       -- recent context kept verbatim
  model_thresholds = {
    ["openai/gpt-6.1-terra"] = { percent = 80 },
  },
})
```

用量接近阈值时，状态栏会发出警告。`/context` 显示是什么在占用窗口。未能缩小上下文的摘要会在保存之前被拒绝，连续三个候选摘要失败后，压缩会停止并退避一段时间再重试。保留哪些内容见[上下文](context.md)。

### 导出与复制

- `/export [path]` 把对话写成 Markdown。不带路径时，文件是工作目录中的 `mare-session-<date>-<time>.md`。`/export-md` 是它的别名。
- `/copy` 把最后一条回复以 Markdown 源码复制到剪贴板。如果其中有代码块，选择器会提供每个代码块或完整回复；在选择器中按 `w` 把选择写入文件，按 `a` 记住“总是复制完整回复”。`/copy 2` 复制倒数第二条回复。通过 SSH 时，剪贴板路径使用 OSC 52。

### 删除会话

`/delete` 删除当前会话及其附件和快照，然后开始一个新会话。`/delete <path>` 在确认后删除该路径上的会话文件。如果另一个进程已打开该会话，则拒绝删除。选择器中的 `Ctrl+D` 对高亮行执行同样的操作。删除无法撤销。
