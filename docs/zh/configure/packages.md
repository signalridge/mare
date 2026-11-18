# 包

用 mare.packages 从 git 安装插件、主题和技能：声明与固定版本、锁定文件、mare pkg 命令以及启动行为。

## 声明包

`mare.packages` 接受一个列表。每个条目是字符串或表。

```lua
-- ~/.config/mare/init.lua
mare.packages {
  "someone/mare-git-tools",                              -- newest semver tag, else the default branch
  { "someone/mare-extras", version = "^1.2" },           -- a semver range over the tags
  { "someone/monorepo:mare", only = { "tidy" } },        -- a subdirectory; load only some plugins
  { "git@example.com:team/internal-tools.git", branch = "main" },
  { dir = "~/code/my-plugin" },                          -- a local directory, never installed
  { import = "packages" },                               -- more declarations from lua/packages.lua
}
```

短名称 `owner/repo` 会通过 `pkg.url_format` 选项展开（默认为 `https://github.com/%s.git`）。完整地址也可以：URL、`ssh` 地址或路径。只使用 `https`、`ssh` 和 `file` 传输，git 从不提示输入密码。普通的 `http://` 和 `git://` 需要 `pkg = { allow_insecure = true }`。

表条目的字段：

| 字段 | 含义 |
|---|---|
| `[1]` | 来源：`owner/repo`、`owner/repo:subdir` 或 git 地址。 |
| `name` | 显示名称。没有 `[1]` 时，它就是来源。 |
| `only` | 要从包中加载的插件名称。其余的被忽略。 |
| `subdir` | 仓库的子目录（等同于 `owner/repo:subdir`）。 |
| `version`、`tag`、`branch`、`commit`、`rev` | 要检出的内容。见下文。 |
| `pin` | `true`：`upgrade` 让它保持原位。 |
| `submodules` | `false`：不获取 git 子模块。 |
| `dir` | 本地目录，从那里加载，从不安装也不锁定。 |
| `dependencies` | 先加载的包（字符串或完整条目）。 |
| `enabled` | `false`，或返回布尔值的函数。禁用的包既不安装也不加载；它的锁定条目保留。 |
| `optional` | 只有在别处也声明了该包时，这个条目才算数。 |
| `opts` | 按插件的默认值 `{ pluginname = { ... } }`，或返回它们的函数。 |
| `opts_extend` | `opts` 中的点分路径，其列表在多次声明之间追加而不是替换。 |
| `init` | `function(pkg)`，在包的插件加载之前运行。 |
| `config` | `function(pkg, opts)`，在包的插件加载之后运行，`/reload` 时再次运行。 |
| `import` | `lua/` 下返回更多声明的模块。 |

多次声明的包会被合并：单值字段以最后一个值为准，`opts` 深度合并，`dependencies` 和 `only` 累加，任何 `enabled = false` 都会禁用它。来自 `opts` 的选项位于 `mare.plugin` 之下：你用 `mare.plugin` 设置的值始终优先。

```lua
mare.packages {
  {
    "someone/mare-extras",
    version = "^1.2",
    opts = { tidy = { max_lines = 80 } },
    config = function(pkg, opts)
      mare.log("info", pkg.name .. " ready")
    end,
  },
}
```

### 把声明拆分到多个文件

`{ import = "packages" }` 会加载 `lua/packages.lua`、`lua/packages/init.lua` 以及每个 `lua/packages/*.lua`。每个文件返回一个声明列表。导入最多嵌套 16 层，每个模块只导入一次，循环会被跳过并给出警告。

```lua
-- ~/.config/mare/lua/packages/git.lua
return {
  "someone/mare-git-tools",
  { "someone/mare-extras", enabled = function() return mare.os ~= "windows" end },
}
```

## 固定版本

下面这些字段中，出现的第一个决定目标，顺序如下：

| 字段 | 目标 |
|---|---|
| `commit = "<sha>"` | 该提交。`upgrade` 从不移动它。 |
| `tag = "v1.4.0"` | 该标签。 |
| `branch = "main"` | 该分支的头部。 |
| `version = "^1.2"` | semver 范围内最新的标签。 |
| `rev = "<ref>"` | 任意 git 修订。`rev = "=<sha>"` 是精确固定。 |
| 无 | 最新的 semver 标签，否则为默认分支。 |

加上 `pin = true` 可以让任何包保持原位，直到你修改声明。

## 锁定文件

`~/.config/mare/mare-lock.json` 为每个包记录它的 URL、提交、锁定时所依据的约束、它跟随的分支，以及检出内容的哈希。把它和你的 dotfiles 一起提交，就能在每台机器上得到相同的包。mare 在每个包完成后写入它，所以某个包失败不会丢失其他包。无法解析的锁定文件会使所有 `mare pkg` 命令停止而不做任何改动；修复它，或删除它并运行 `mare pkg upgrade`。

检出内容位于 `~/.local/share/mare/packages/<host>/<path>`。

## 命令

| 命令 | 作用 |
|---|---|
| `mare pkg sync` | 在锁定的提交上安装缺失的包。如果 `init.lua` 中的约束发生了变化，会重新解析。 |
| `mare pkg upgrade [name]` | 把包（或其中一个）移到其约束允许的最新修订，列出新的提交，并重写锁定文件。精确固定的保持不变。 |
| `mare pkg restore` | 把每个包检出到锁定的提交。锁定文件不变。 |
| `mare pkg list` | 列出已声明的包及其状态。 |
| `mare pkg clean` | 移除不再声明的检出内容和过期的锁定条目。 |

```sh
mare pkg sync
mare pkg upgrade someone/mare-extras
mare pkg list
```

获取并行进行（`pkg.concurrency`，默认 8），每个 git 操作都有超时（`pkg.timeout`，默认 120 秒），Ctrl-C 会取消它们。带有本地修改的检出内容会被标记，并且 `clean` 绝不会删除它。这些命令只读取用户的 `init.lua`，不读取项目的。

在 TUI 内，`/pkg` 打开一个面板，提供针对全部或某一个包的相同操作，另外有日志和差异视图，以及一个用于开关目录中包的 Extras 标签页（保存在 `~/.config/mare/extras.json`）。它还会报告每一行的状态：已安装、落后或领先于锁定、有本地更改、缺失、已禁用、本地目录，或未加载及原因。`pkg` 选项见[选项](options.md)：

首次交互式打开时，mare 会提议获取官方 extras 目录并选择可选插件；默认没有勾选任何项。可以跳过，以后在 `/pkg` → Extras 中选择。用 `mare.plugin("onboarding", { extras = false })` 关闭引导；当 `extras.json` 不存在时，删除 `state.json` 中的 `onboarding.extras` 可以重新引导。

```lua
mare.setup {
  pkg = { url_format = "https://git.example.com/%s.git", timeout = 60, concurrency = 4 },
}
```

## 启动与重新加载

启动时，在插件加载之前，mare 会在锁定的提交上安装缺失的已声明包，并在 TUI 中显示进度。然后运行每个包的 `init` 钩子，按依赖顺序加载每个已安装包的插件，最后运行每个包的 `config` 钩子。

如果某个已启用的包仍不可用（因为离线或地址错误而未安装，或它的 `mare-pkg.toml` 需要更新的 mare），或者它的某个 `init` 或 `config` 钩子失败，mare 仍会启动，以便你修复，但模型请求会被拒绝并附上原因，例如 `required packages unavailable: ... run /pkg to install them, then /reload`。完整的 `/reload` 成功后，阻止状态解除。内容与锁定文件中哈希不再匹配的检出内容会被报告为启动问题，用 `mare pkg restore` 修复。来自包的插件加载失败会以同样的方式阻止请求，而来自你自己 `plugins/` 目录的插件失败只会给出警告，除非它声明了 `required = true`。

包的变化（同步、升级、对 `init.lua` 的修改）在 `/reload` 时生效：新包被安装并启动，被移除的包被卸载，`config` 钩子再次运行。当磁盘上的 `init.lua` 或 `extras.json` 发生变化时，mare 也会注意到并提示你运行 `/reload`。

`--no-plugins` 和 `--clean` 会完全跳过包。

## 包里有什么

| 目录 | 由谁加载 |
|---|---|
| `plugins/` | 插件加载器：`name.lua` 或 `name/init.lua` 文件。见[插件](../extend/plugins.md)。 |
| `skills/`、`prompts/` | 上下文：技能和提示词模板。 |
| `themes/` | 主题文件。见[外观](ui.md)。 |
| `types/` | LuaLS 定义，会为你的编辑器镜像一份。 |

根目录中可选的 `mare-pkg.toml` 可以设置 `requires = ">=0.4"`（需要更新 mare 的包不会加载）、`dependencies`、`name`、`description` 和 `version`。要发布你自己的包，推送一个包含这些目录的仓库，并用 `v1.0.0` 这样的 semver 标签给版本打标签。[编写插件](../extend/writing-a-plugin.md)展示了目录布局。
