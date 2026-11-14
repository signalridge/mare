# 模型与 provider

如何登录 provider、选择模型和推理强度、覆盖模型元数据，以及添加与 OpenAI 兼容的端点。

模型以 `provider/id` 命名，例如 `openai/gpt-6.1-terra`。provider 是内置插件；每个 provider 注册自己的模型，有些在你登录后还会获取实时的模型列表。

## Provider

| Provider | 插件 | 认证方式 | 环境变量 |
| --- | --- | --- | --- |
| `openai` | `provider-openai` | ChatGPT 订阅（浏览器或设备码），或 API 密钥 | `OPENAI_API_KEY` |
| `anthropic` | `provider-anthropic` | API 密钥 | `ANTHROPIC_API_KEY` |
| `google` | `provider-google` | Gemini API 密钥 | `GEMINI_API_KEY`、`GOOGLE_API_KEY` |
| `opencode-go` | `provider-opencode-go` | opencode Go API 密钥 | `OPENCODE_API_KEY` |
| `deepseek` | `provider-openai-compat` | API 密钥 | `DEEPSEEK_API_KEY` |
| `kimi` | `provider-openai-compat` | Moonshot API 密钥 | `MOONSHOT_API_KEY` |
| `openrouter` | `provider-openai-compat` | API 密钥 | `OPENROUTER_API_KEY` |
| `ollama` | `provider-openai-compat` | 无（`http://localhost:11434/v1`） | |

`provider-faux` 是用于测试和离线演示的脚本化 provider；不适合真实工作。

mare 按以下顺序查找密钥：`init.lua` 中用 `mare.provider` 设置的 `api_key`，然后是 `mare login` 保存的凭据（`~/.config/mare/auth.json`，权限 0600），最后是该 provider 的环境变量。

## 登录

```sh
mare login                              # ChatGPT subscription (openai)
mare login --device-auth                # ChatGPT with a device code, for SSH or no browser
printenv ANTHROPIC_API_KEY | mare login anthropic --with-api-key
printenv OPENAI_API_KEY | mare login openai --with-api-key
mare login status                       # every provider and whether it has credentials
mare logout openai                      # remove stored credentials (mare tries to revoke tokens first)
```

`--with-api-key` 只从标准输入读取密钥；如果标准输入是终端，它会拒绝运行，这样密钥就不会出现在你的 shell 历史里。在会话内，`/login [provider]` 和 `/logout [provider]` 做同样的事。在没有显示器的机器上（SSH，或没有 `DISPLAY` 或 `WAYLAND_DISPLAY` 的 Linux），ChatGPT 登录会优先提供设备码。

非交互使用时，改为设置环境变量；不会向磁盘写入任何内容：

```sh
export ANTHROPIC_API_KEY=...
mare -p -m anthropic/claude-sonnet-5-5 "summarize the diff"
```

要从密码管理器读取密钥，可以给 `api_key` 一个命令。该命令按需运行，其输出会被缓存，直到辅助程序报告 `expires_at` 或请求返回 401：

```lua
mare.provider("anthropic", { api_key = { cmd = { "pass", "show", "anthropic/api-key" } } })
```

## 选择模型

```sh
mare -m openai/gpt-6.1-terra            # this run
mare -m sonnet                          # an alias
```

在会话中，`/model` 打开选择器。没有凭据的 provider 被归到末尾，标为需要登录。`/model <provider/id>` 或 `/model <alias>` 直接切换，`/model <text>` 打开按该文本过滤的选择器。打开选择器会在后台刷新超过十分钟的模型列表。`Alt+P` 打开选择器而不丢失你的草稿；`Alt+M` 在你收藏的模型之间循环，没有收藏时则在最近使用的模型之间循环。

要设置默认值，使用 `init.lua`：

```lua
mare.setup {
  model = "openai/gpt-6.1-terra",
  favorite_models = { "openai/gpt-6.1-terra", "anthropic/claude-sonnet-5-5" },
  fallback_models = { "google/gemini-2.5-pro" },   -- tried when the current model is overloaded or out of quota
}
```

你也可以设置 `MARE_MODEL`。`init.lua` 中显式指定的 `model`（或标志、变量）优先于你上次用 `/model` 选择的模型，后者由 mare 记在 `state.json` 中（见下文）。内置别名 `sonnet`、`opus` 和 `haiku` 选择该系列最新的 Anthropic 模型。可以用 `mare.model` 定义自己的别名：

```lua
mare.model { provider = "openai", id = "gpt-6.1-terra", alias = "main" }
```

之后 `-m main`、`/model main` 和 `fallback_models` 都接受 `main`。

## 推理强度

强度控制模型在回答之前推理的程度。级别有 `off`、`minimal`、`low`、`medium`、`high`、`xhigh` 和 `max`；每个模型只提供其中一部分。

```sh
mare -e high "refactor this module"      # --thinking is an alias of --effort
```

在会话中，`/thinking`（别名 `/effort`）列出当前模型支持的级别。`/thinking high` 为此模型设置一个级别并记住它。`/thinking high --session` 只改变当前会话。`Alt+,` 降低级别，`Alt+.` 提高级别。如果你要求的级别模型不支持，mare 会使用最接近的受支持级别并告诉你；它绝不会悄悄收窄。`/show-thinking` 切换显示完整的思考文本，而不是一行摘要。

没有强度参数的模型会报告这一点，并列出它确实具有的参数。

## 刷新模型列表

能够列出自身模型的 provider 会把列表缓存在 `~/.local/state/mare/models-cache/<provider>.json` 中，并在列表超过一天时于启动后在后台刷新。价格、输入类型和限制等元数据会从 models.dev 合并进来。立即刷新：

```sh
mare models refresh
```

这会获取每个有凭据的 provider 的模型列表，以及 models.dev 的元数据。把 `llm` 插件选项 `models_dev` 设为 `false` 可停止使用 models.dev：

```lua
mare.plugin("llm", { models_dev = false, catalog_refresh_ms = 7 * 24 * 3600 * 1000 })
```

## 按模型覆盖

`mare.setup` 中的 `models` 覆盖某个模型的字段，或定义 provider 没有列出的模型。键是 `provider/id` 引用。

```lua
mare.setup {
  models = {
    ["openai/gpt-6.1-terra"] = { context_window = 921000, max_output = 64000 },
    ["openrouter/qwen/qwen3-coder"] = { name = "Qwen3 Coder", context_window = 262144, reasoning = true },
  },
}
```

常用字段有 `name`、`context_window`、`max_output`、`reasoning`、`efforts`、`input`（列表，例如 `{ "text", "image" }`）和 `cost`（`input`、`output`、`cache_read`，每百万 token）。其他方面未知的模型，在你设置之前，上下文窗口为 128,000 个 token，最大输出为 16,384。上下文窗口很重要：[自动压缩](sessions.md)由它触发。

## 添加与 OpenAI 兼容的 provider

任何支持 Chat Completions API 的服务器都可以用 `mare.provider` 添加。不是内置 provider 的名称加上 `base_url`，就定义了一个新的 provider。同一服务的两个账号就是两个名称。

```lua
mare.provider("lab", {
  base_url = "http://10.0.0.5:8080/v1",
  api_key = "LAB_API_KEY",            -- an environment variable name, a { cmd = {...} } helper, or a literal
  default_model = "qwen3",
  default_context = 131072,
  models = {
    { id = "qwen3", context_window = 131072, max_output = 8192, reasoning = true, efforts = { "low", "medium", "high" } },
  },
})
```

```sh
mare -m lab/qwen3
```

有用的字段：`no_key = true` 用于无需认证的服务器，`list_models` 用于读取服务器的模型列表，`effort_param`（`"reasoning_effort"` 或 `"openrouter"`）说明如何发送强度，还有 `headers`、`query_params`、`retries`、`stream_idle_timeout_ms`、`connect_timeout_ms` 和 `proxy`。`wire_api = "responses"` 会让 provider 改用 OpenAI Responses API，它属于 `provider-openai`。如果只想改变内置 provider 的地址，例如使用网关，设置它的 `base_url`：

```lua
mare.provider("anthropic", { base_url = "https://gateway.example.com", headers = { ["x-team"] = "infra" } })
```

## `state.json` 中的运行时选择

当你在会话内选择模型或强度时，mare 会把它保存到 `~/.local/state/mare/state.json`，而不是编辑 `init.lua`。该文件保存 `model`、`recent_models` 和 `model_params`（为每个模型记住的强度），以及状态栏片段等其他选择。下次运行会从这些值开始，除非 `init.lua`、环境变量或标志设置了同一内容。删除对应的键，或用 `--clean` 运行，即可忽略它。`/config` 显示每个选项的值及其来源。
