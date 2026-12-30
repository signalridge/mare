# 用量统计与上下文压缩

mare 按会话累计 token 与费用并记录服务商额度窗口（`usage`），在逼近上下文上限前分四个阶段压缩历史消息（`compact`），并提供启动与帧耗时分析（`profile`）。

## Token 用量与费用（`/usage`）

`usage` 插件统计当前会话的 `input`、`output`、`cache_read`、`cache_write` 和 `cache_write_1h`，并把摘要压缩、`/side` / `/btw` 等主对话之外的请求一并记入当前会话。

在会话里运行 `/usage`（别名 `/cost`）可以看到：

- 总请求数（标注其中有多少次属于旁路对话或摘要等对话外请求）。
- 输入、输出、缓存读取和缓存写入 token 合计。
- 按模型目录定价或 `mare.setup { models = ... }` 中自定义 `cost` 估算的费用（ChatGPT OAuth 等订阅请求显示为 `subscription, not billed`）。响应报告 `service_tier` 时，估算费用会乘以模型 `service_tiers` 中对应层级的 `cost_scale`（OpenAI API key 上：`flex` 为 `0.5`，`priority`/`fast` 对 `gpt-5.x`/`gpt-6.x` 为 `2`，`gpt-5.5` 及其快照为 `2.5`，`gpt-4.1`/`gpt-4.1-mini` 为 `1.75`，`gpt-4o` 为 `1.7`）；provider 直接报告的实际费用和订阅请求不受影响。
- 响应头带回的服务商额度窗口（`5h`、`weekly`、点数余额和重置倒计时）。

用量按会话独立计算。新建会话从 0 开始；恢复或分叉会话时，mare 会根据会话 JSONL 中的记录重新汇总。

### 子代理的花费

子代理完成、失败或被取消时，它这次运行的全部花费都会计入父会话的费用，无论它是由模型、`/review` 还是插件启动的。`/usage`、`/status`、状态栏、ACP 和 `mare -p` 显示的费用都包含这部分。在 `/usage` 和 `/status` 中，`cost` 下方的 `subagents` 行单独列出这部分的运行次数、请求数、token 数和费用；其余各行只统计会话自身的请求。

- 子代理的花费包含它自己启动的子代理。某个子代理结束时，它仍在后台运行的子代理会被停止，此前已产生的花费照常计入。
- 每次运行的花费会在父会话中保存一次，因此恢复会话后合计不变。如果 mare 在子代理运行期间崩溃，父会话的合计会缺少这次运行；子代理自己的会话文件中已保存的消息仍保留用量。
- 分叉会话会保留在分叉点或更早位置上报的子代理花费。后台子代理的花费归入它结束时你所在的分支，而不是启动它的分支。

## 分阶段上下文压缩（`/compact`）

`compact` 插件负责在上下文接近上限时缩减消息体积，同时把原始记录完整留在会话 JSONL 文件里。

### 自动触发时机

每次请求模型前，mare 按类型优先级计算触发阈值：先看 `tokens`（`model_thresholds.<ref>.tokens` 优先于全局 `threshold_tokens`），再看 `ratio`（`model_thresholds.<ref>.ratio` 优先于全局 `threshold_ratio`）。同一类型内按模型配置优先于全局配置，但更高优先级的全局类型（如 `threshold_tokens`）仍优先于按模型设置的 `ratio`。最终结果始终受本次请求的压力预算上限约束：

`min(configured_threshold, context_window - max_output - headroom_tokens)`

默认 `threshold_ratio = 0.9`，`headroom_tokens = 32768`（未显式配置时，在较小上下文窗口上会自动按 `context_window - max_output` 的 20% 缩放，避免压力预算归零）。用量超过阈值的 90% 时状态栏会给出提醒。也可以随时手动运行：

```text
/compact
/compact 保留数据库 schema 设计与失败用例名称
```

在 `/compact` 或其他轮次之间的压缩运行期间发送的消息会排队，在压缩结束或按 `Esc` 取消后执行。

回合运行期间执行 `/compact`（带或不带 focus 文本）不会再被拒绝，而是排入待执行队列：它会显示在输入框上方（`queued · /compact --cancel`），并在下一个 step 边界运行，或在回合结束时、排队中的后续消息之前运行。再次执行 `/compact` 会替换 focus 文本。执行 `/compact --cancel` 可移除待执行的压缩而不打断当前回合；按 `Esc` 中断回合也会丢弃待执行的压缩。

与阈值比较的用量取两者中较大的一个：提供商为上一次请求报告的大小加上此后新增内容的估算，以及 mare 对整个上下文的估算。没有有效的提供商用量时（新会话、刚压缩完，或切换了模型或工具），只看估算。估算按推理的可见文本计数；加密载荷（OpenAI 的 `encrypted_content`，包括推理和提供商压缩条目中的）不计入，因此提供商压缩刚完成时，压缩后的历史只按可见消息计数，直到下一次提供商用量到来。

### 四个阶段

压缩按 `stages` 列表顺序（默认 `{ "prune", "offload", "remote", "local" }`）依次执行，每完成一步重新测量。停止条件取决于触发原因：

- **自动压缩**：只在估算用量降到阈值及以下时提前停止；若某阶段（包括摘要阶段）完成后用量仍高于阈值，会继续执行后续阶段直到满足阈值或走完列表。
- **手动 `/compact`**：即使 `prune` 或 `offload` 已使估算用量低于阈值也不会停，而是继续执行直到某个摘要阶段（`remote` 或 `local`）成功。
- **溢出恢复**：请求因超长被服务端拒绝（或触发静默溢出检测）后触发，可越过 `prune_min_saving_tokens` 下限，并持续推进直到摘要阶段成功或走完列表。只要压缩缩减了上下文，智能体就会重试请求，最多连续重试 `max_overflow_compactions` 轮（`agent` 插件默认 `3` 轮），超出后报错停止。

各阶段行为：

1. **`prune`**：把超过 `prune_tool_result_chars`（8192 字符）的旧工具输出裁剪为头部（4096）和尾部（1024）。首先使用配置的 `prune_protect_tokens`（40,000）保护尾部及 `prune_min_saving_tokens`（20,000）节省下限。用量超过阈值且原设置无法充分推进时，会先把节省下限降至可用阈值预算的至多 1/4；仍无法推进时，才会把保护尾部缩小至至多 1/2。溢出恢复时，若配置保护范围外已有可裁剪内容，可以忽略节省下限；只有原保护档位无法推进时才会缩小保护范围。
2. **`offload`**：把较早的内联图片转存为附件文件并在消息里改为路径引用，仅保留最近 `offload_keep_images`（2 张）内联。
3. **`remote`**：如果当前 provider 支持服务端压缩（如 OpenAI `/responses/compact`），优先调用远端压缩。
4. **`local`**：调用模型（或指定的廉价 `summary_model`）生成结构化摘要，原样保留最近 `keep_recent_tokens`（20,000）以及最多 `recent_user_tokens`（20,000）的较早用户消息。未能缩减体积的摘要会在落盘前被拒收。

### 后台摘要

写一份本地摘要可能要将近一分钟。为了不让自动压缩把当前轮次卡这么久，mare 会提前写好摘要：当上下文距离阈值不到 60,000 token 时（小窗口上更少），它在后台总结最近一次回复之前的全部内容，你可以继续工作。写好的摘要先留着，不改动任何内容。到达阈值时，压缩直接换入这份摘要，并原样保留被总结部分之后的所有内容；如果摘要还没写完，压缩会等它写完。如果换入后仍放不下，或者这之前的历史在此期间有改动，就照常执行上面的各个阶段。

- **不会提前写的情况**：裁剪旧工具输出就能省出足够空间（`prune_min_saving_tokens`）；会先执行 `remote` 阶段或插件提供的摘要阶段；被总结的部分仍含内联图片；或者最近一次回复已过去约 4.5 分钟以上，提供商为它保留的提示词缓存即将过期。子智能体从不提前写摘要。
- **开销**：每次压缩一次摘要请求（压缩时就不必再发），外加被丢弃的那些。新建会话、`/tree`、切换模型或发生其他压缩都会丢弃这份摘要；`Esc` 会停止还没写完的摘要，已写完的则保留。失败两次后，下次压缩之前不再启动。这些请求（包括被丢弃的）都计入 `/usage` 中对话之外的请求。
- **`PreCompact` 钩子**：中止压缩的钩子或插件（`compact/before`）只在真正要压缩时才会被询问，因此拦不住后台摘要。如果你用它来阻止自动压缩，请关闭后台摘要。

关闭后台摘要：

```lua
mare.plugin("compact", { background = false })
```

### 摘要提示词

可以通过 `summary_prompt` 选项或用户级的 `~/.config/mare/COMPACT.md` 文件（只从用户配置目录读取，从不读取项目目录）替换本地摘要阶段的格式与合并规则。优先级为 `summary_prompt` > `COMPACT.md` > 内置文本。每次摘要请求都会重新读取该文件（上限 256 KiB），因此修改或删除会在下一次压缩时生效，无需重启。

- **保持固定的部分**：系统角色行、引导句、增量合并的 `<previous-summary>` 包装、拆分回合的标题、`/compact` 的 focus 文本，以及附加在模型输出后的确定性段落（待办列表、已读/已改文件、恢复页脚、丢弃范围说明）。
- **回退**：如果 `COMPACT.md` 为空、仅含空白、超出大小上限或无法读取，会回退到内置文本并提醒一次。`mare doctor` 会报告当前生效的替换来源或无法使用的 `COMPACT.md`。
- **后台摘要**：后台摘要使用相同的策略文本；如果在采纳前文本发生变化，已暂存的摘要会被丢弃，本地阶段会用新文本重新生成。
- **远端阶段**：对于在自身服务器上压缩的服务商（`remote` 阶段，默认在 `local` 之前执行，例如 ChatGPT 登录），`summary_prompt` 和 `COMPACT.md` 不生效。设置 `remote = false`（或从 `stages` 中移除 `"remote"`）可关闭远端阶段。

### 失败退避与停滞（`stalled`）

自动压缩只要失败一次就会设置指数退避（从 `failure_backoff_ms` 逐次翻倍至 `failure_backoff_max_ms`）。若自动压缩耗尽本地摘要候选后上下文仍高于阈值，压缩会进入 `stalled` 状态并停止当前运行，同时输出系统提示词、摘要与保留消息各自的 token 占比，提示改用 `/new`、切换到更大窗口的模型或精简指令文件。

### 配置示例

```lua
mare.plugin("compact", {
  auto = true,
  threshold_ratio = 0.75,              -- 或使用 threshold_tokens = 150000
  summary_model = "opencode-go/glm-5.3-flash",
  keep_recent_tokens = 20000,
  stages = { "prune", "offload", "remote", "local" },
  model_thresholds = {
    ["openai/gpt-6.1-terra"] = { ratio = 0.8, headroom_tokens = 32768 },
  },
})
```

要让摘要使用共用的[辅助模型](models.md#辅助模型)，设置 `summary_model = "auxiliary"`。

输入 `/context`（或 `/context all`）可以按来源查看系统提示词、工具定义、技能、指令文件和对话各自占用的 token。

## 启动与运行性能分析（`/profile`）

`profile` 插件会记录启动阶段耗时、每个插件 `apply` 的耗时、超过 16 ms 的慢渲染帧、超过阈值的慢 Lua 回调（`slow_callback_ms`、`slow_callback_record_ms`），以及会话途中工具列表的变化（工具列表变动会让服务端提示词缓存失效）。

- 会话内运行 `/profile` 打开耗时分析面板。
- 命令行加 `mare --profile-startup` 在启动完成打印耗时后退出，或用 `mare --startuptime <file>` 写出启动时间日志。

## 相关页面

- [会话](sessions.md)：JSONL 压缩记录与 `/tree`
- [上下文与指令文件](context.md)：哪些内容不会参与压缩
- [模型与 provider](models.md#按模型覆盖)：配置 `context_window` 与 `cost`
