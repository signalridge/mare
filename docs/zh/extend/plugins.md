# 插件

mare 插件是什么：插件从哪里加载、插件定义的字段、生命周期、开关内置插件，以及如何隔离故障。

## 插件是什么

插件是一个返回单个表的 Lua 文件。表描述插件；它的 `apply` 函数负责实际工作。

```lua
-- ~/.config/mare/plugins/hello.lua
return {
  name = "hello",
  inject = { "commands" },
  config_schema = { greeting = { type = "string", default = "hello", desc = "what to say" } },
  apply = function(ctx, cfg)
    ctx.commands:register("hello", {
      description = "Say hello",
      run = function() ui.notify(cfg.greeting) end,
    })
  end,
}
```

文件的顶层只能 `return { ... }`。运行期间，只能读取纯标准库名称（`string`、`table`、`math`、`pairs` 等）。读取 `mare` 或 `require`，或设置全局变量，都是错误，并会指出出错的行。所有实际工作都放进 `apply`。[编写插件](writing-a-plugin.md)会一步步构建一个完整的插件。

## 插件从哪里加载

mare 按以下顺序收集插件来源。靠后的来源优先级更高。

| 顺序 | 来源 | 位置 |
|---|---|---|
| 1 | `builtin` | 编译进 mare。运行时目录（`mare runtime`）中有只读副本。 |
| 2 | `package` | 每个已安装[包](../configure/packages.md)的 `plugins/`，遵从其 `only` 列表。 |
| 3 | `user` | `~/.config/mare/plugins/` |
| 4 | `project` | `<project>/.mare/plugins/`，仅限受信任的项目。 |

在目录中，`name.lua` 和 `name/init.lua` 是插件。名称以 `_` 或 `.` 开头的条目会被忽略。

两个插件不能悄悄地同名。如果靠后的来源定义了靠前的来源已有的名称，除非它的表中有 `override = true`，否则靠后的会被拒绝。错误信息会指出两种修复方式：添加 `override = true`，或给自己的插件改名。关掉靠前的那个不能绕开这条规则：`enabled = false` 关掉的是整个名字，所有来源都不加载。`/plugins` 把被替换的插件显示为 `overrides built-in <name>`。要修改内置插件，把它的源码从运行时目录复制到 `~/.config/mare/plugins/`，添加 `override = true`，再进行编辑。

`--no-plugins` 和 `--clean` 只加载内置插件。

## 定义表

| 字段 | 类型 | 含义 |
|---|---|---|
| `name` | 字符串 | 插件名称。默认为文件名。 |
| `inject` | 字符串列表 | 此插件需要的服务。在每一个都有提供者之前，它等待而不启动。 |
| `provide` | 字符串列表 | 它提供的服务（一个 `mare.Service`，见[服务与事件](services-and-events.md)）。两个已启用的插件不能声明同一个：加载顺序靠后的被拒绝，错误中写明两个文件。 |
| `contracts` | 表 | 它定义的新服务的方法列表。见[服务与事件](services-and-events.md)。 |
| `config_schema` | 表 | 插件的选项，每项一条声明：`{ type, default, desc, choices?, min?, max?, fields?, items?, values?, variants?, on_invalid?, apply? }`。由它得出 `apply` 收到的 `cfg` 默认值，并对每个入口（init.lua、`--set`、`MARE_*`、运行时 `mare.plugin` 写入）做同样的检查；无效值会报告并保留默认值。`type = "union", variants = {…}` 要求值恰好符合其中一种形式。`on_invalid = "fail"` 让插件不启动，而不是退回默认值（用于审批策略这类限制性设置）。运行时写入先经 `option/apply` 交给所属插件应用（那里出错，如写盘失败，写入即失败、什么都不变），生效后再发 `option/changed`。用户用 `mare.plugin(name, {...})` 设置选项。 |
| `config_api` | 表 | 在 `init.lua` 中成为 `mare.<name>` 的函数。见下文。 |
| `apply` | 函数 | `apply(ctx, cfg)`。在启动时和每次重新加载后运行。可以 yield。 |
| `required` | 布尔值 | 如果启动失败，所有模型请求都会被拒绝，直到完整的 `/reload` 成功。 |
| `override` | 布尔值 | 可以替换来自更早来源的同名插件。 |
| `tags` | 字符串列表 | 插件的种类，无需运行即可读取。`"provider"` 标记模型 provider。 |
| `wires` | 字符串列表 | 它向 `llm` 服务注册的协议格式。 |

`cfg` 是 `config_schema` 的默认值与用户在 `plugins.<name>` 中设置的内容合并后的副本，表会递归合并。`mare.plugin("hello", { greeting = "hi" })` 会改变 `cfg.greeting`；未知的键或错误的类型会产生带“你是不是想写”提示的警告，所以请在 `config_schema` 中声明每一个选项。

### 配置函数

`config_api` 让插件向配置语言添加函数。键是点分路径；函数的第一个参数是配置表。

```lua
config_api = {
  ["greeting.set"] = function(C, text) C.greeting = text end,
},
```

插件安装之后，`init.lua` 可以调用 `mare.greeting.set("hi")`，`apply` 读取 `mare.config.greeting`。内置的 `tools` 插件用它实现 `mare.tool.command`。

## 生命周期

1. mare 读取每个定义。无法读取的文件会被报告并跳过。
2. 插件按依赖顺序启动：插件要等 `inject` 中的每个服务都有提供者，所以提供者先启动，其余的按来源顺序启动。陷入 `inject` 环的插件一直等待；其他的照常启动。等待不算失败。
3. 对每个插件，mare 构建 `cfg` 并调用 `apply(ctx, cfg)`。
4. 通过 `ctx` 注册的一切都属于该插件：监听器、服务、定时器、任务、工具、命令、键位、状态片段，以及每一个 `ctx:effect`。
5. 在重新加载或退出时，mare 会销毁插件，撤回上述全部内容，重新加载时再重新应用它。注入了它所提供服务的插件随之重启。

`ctx` 有以下方法和字段：

| 成员 | 作用 |
|---|---|
| `ctx.<service>` | `inject` 中列出的服务，例如 `ctx.tools`。 |
| `ctx:get(name)` | 按名称取服务；没有提供者时为 `nil`。用于插件没有它也能运行的服务。 |
| `ctx:inject({ name, ... }, fn)` | 在这些服务都有提供者期间运行 `fn(ctx)`。其中任何一个消失时撤回 `fn` 注册的内容；它们恢复后 `fn` 再运行一次。 |
| `ctx:on(event, fn, opts)`、`ctx:once(event, fn)` | 监听事件。`opts.prepend = true` 把监听器放到最前。返回一个移除它的函数。 |
| `ctx.bus:emit`、`:emit_checked`、`:bail`、`:waterfall`、`:waterfall_checked` | 分发事件（`inject = { "bus" }`）。见[服务与事件](services-and-events.md)。 |
| `ctx.policy:voter`、`:rewriter`、`:decide` | 对决策点投票、改写参数和发起决策（`inject = { "policy" }`）。 |
| `ctx:plugin(Class)` | 提供一个服务：`Class` 是 `mare.Service` 的子类。 |
| `ctx:effect(fn)` | 立即运行 `fn`；它返回的函数在插件消失时运行。 |
| `ctx:spawn(fn)` | 运行后台任务，销毁时取消（`inject = { "task" }`）。 |
| `ctx:after(ms, fn)`、`ctx:every(ms, fn)` | 定时器，销毁时取消（`inject = { "task" }`）。 |
| `ctx.logger:warn(...)`、`ctx.logger:error(...)` | 以插件名写入日志。error 还会记为该插件的问题，并发出 `kernel/error`。 |
| `ctx.kernel:reload(name)`、`:plugins()`、`:problems()` | 重新加载一个插件或全部；插件列表和已记录的失败（`inject = { "kernel" }`）。 |

已应用的插件也可以通过 `mare.plugins.status(name)` 和 `mare.plugins.list()` 查看。`mare.plugins.failures()` 返回启动时或上次完整重新加载中失败的内容。`startup = "deferred"` 的插件在第一帧之后启动：`mare.plugins.deferred()` 表示它们是否还在等待，`mare.plugins.wait_deferred()` 等它们启动（任何插件都可用，例如在报告它们的命令不存在之前）。发起模型请求的 agent 在准备第一个请求之前调用 `mare.plugins.start_deferred(token)`，就像它在构建请求之前取得 `mare.request_lease()` 一样。

## 开关内置插件

单个插件，无论来源：

```lua
mare.plugin("update-check", { enabled = false })
```

一个名字就是一个槽位，跨所有来源：`enabled = false` 会关掉这个名字下的内置插件以及包、用户、项目中的同名插件。各层的值逐叶子比较，所以受信任项目的 `false` 压过你的 `true`，`--set plugins.<名字>.enabled=…` 又压过两者。

精简插件集合是一个预设：

```lua
mare.setup { plugins = { preset = "minimal" } }
mare.plugin("jobs", { enabled = true }) -- 需要什么再加回来
```

`minimal` 关掉所有既没有 `minimal` 也没有 `provider` 标签的内置插件。带标签的有 `agent`、`llm`、`tools`、`session`、`context`、`ui`、`statusline`、`commands`、`theme-default`、`permissions`、`approvals`、`approval-review-model`、`agent-approvals` 以及所有内置 provider。用 `override = true` 替换了内置插件的插件，以及所有包、用户、项目插件，都不受影响。任何一层显式写的 `enabled` 都压过预设。未知的预设名是配置错误：会报告，并按没有预设处理（`--strict-config` 下拒绝启动）。`preset` 是保留字，插件不能叫这个名字。

按领域划分的内置插件：

| 领域 | 插件 |
|---|---|
| 核心 | `agent`、`llm`、`session`、`context`、`compact`、`tools`、`tools-apply-patch`、`jobs`、`mcp` |
| Provider | `provider-openai`、`provider-anthropic`、`provider-google`、`provider-openai-compat`、`provider-opencode-go` |
| 安全 | `permissions`、`approvals`、`approval-review-model`、`agent-approvals`、`repeat-guard` |
| 界面 | `ui`、`statusline`、`theme-default`、`commands`、`copy`、`images`、`file-ref`、`shell-mode`、`agents`、`review`、`changes`、`notify`、`usage`、`status`、`output` |
| 日常维护 | `pkg`、`profile`、`lua-console`、`update-check`、`onboarding`、`user-config` |

## 检查与重新加载

`/plugins` 列出每个插件：活动的插件前面有实心圆点，同时显示其来源、任何覆盖关系，并在下方列出每个已记录的问题及其回溯。`mare doctor` 会包含被定义了两次的插件名。

| 命令 | 作用 |
|---|---|
| `/reload` | 重新运行 `init.lua`、安装新包、启动新插件、卸载被移除的插件，并重新加载其余插件。 |
| `/reload config` | 重新运行 `init.lua`，只重新加载选项发生变化的插件。 |
| `/reload <name>` | 重新加载一个插件。 |

模型请求从组装到流结束一直持有租约，所以重新加载无法在它之下替换插件。请求处于活动状态时重新加载会被拒绝；请稍后再运行。新定义加载失败的插件会继续用旧定义运行。

在 debug 构建中，每次启动都会从 `crates/mare-plugin/preset/plugins/` 读取内置插件的源码，所以编辑后运行 `/reload` 就够了。在 release 构建中，`MARE_DEV_PLUGINS=<dir>` 会让 mare 在 `<dir>/<name>.lua` 存在时，从那里读取对应的内置插件。

## 插件失败时

故障只停留在引起它的插件内部。

| 失败的内容 | 会发生什么 |
|---|---|
| 定义无法加载（语法错误、禁止的顶层访问） | 插件被跳过。mare 给出警告 `requests continue without it`，TUI 状态栏显示 `plugin <name> failed · /reload`。 |
| `apply` 抛出错误 | 插件不启动。错误被记录；其他插件正常启动。 |
| `inject` 中的服务没有提供者 | 插件等待，有提供者后启动。`/reload` 会报告它在等什么。 |
| 监听器、任务或定时器抛出错误 | 错误以通知和 `kernel/error` 事件的形式报告。插件继续运行。 |
| 投票者抛出错误或超时 | 视为 `deny`。 |
| Lua 长时间不 yield 地运行 | 看门狗中止该回调。 |

当插件提供某个关键服务（`agent`、`llm`、`tools`、`permissions`、`approvals`、`session`）、声明了 `required = true`，或来自已启用的包时，它的失败会阻止所有模型请求，并显示原因。完整的 `/reload` 成功后，阻止状态解除。其他任何插件的失败只会给出警告。

看门狗的限制是 `watchdog_ms`，默认 10000。它在 `init.lua` 运行之前读取，所以要在命令行或环境变量中设置：`mare --set watchdog_ms=20000` 或 `MARE_WATCHDOG_MS=20000`。在失控的代码外面包一层 `pcall` 不会吞掉这个中止。
