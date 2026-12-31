# Models and providers

How to sign in to a provider, pick a model and a reasoning effort, override model metadata, and add a custom provider.

A model is named `provider/id`, for example `openai/gpt-6-luna`. The providers are built-in plugins; each registers its models, and some also fetch a live model list once you are signed in.

## Providers

| Provider | Plugin | Authentication | Environment variable |
| --- | --- | --- | --- |
| `openai` | `provider-openai` | ChatGPT subscription (browser or device code), or an API key | `OPENAI_API_KEY` |
| `anthropic` | `provider-anthropic` | API key | `ANTHROPIC_API_KEY` |
| `google` | `provider-google` | Gemini API key | `GEMINI_API_KEY`, `GOOGLE_API_KEY` |
| `opencode-go` | `provider-opencode-go` | opencode Go API key | `OPENCODE_API_KEY` |
| `deepseek` | `provider-openai-compat` | API key | `DEEPSEEK_API_KEY` |
| `kimi` | `provider-openai-compat` | Moonshot API key | `MOONSHOT_API_KEY` |
| `kimi-cn` | `provider-openai-compat` | Moonshot China API key | `MOONSHOT_API_KEY` |
| `kimi-code` | `provider-openai-compat` | Kimi Code API key (coding plan) | `KIMI_API_KEY` |
| `kimi-code-global` | `provider-openai-compat` | Kimi Code Global API key (coding plan) | `KIMI_API_KEY` |
| `minimax` | `provider-openai-compat` | MiniMax API key | `MINIMAX_API_KEY` |
| `minimax-cn` | `provider-openai-compat` | MiniMax China API key | `MINIMAX_API_KEY` |
| `zai` | `provider-openai-compat` | Z.ai API key | `ZAI_API_KEY` |
| `zhipu-cn` | `provider-openai-compat` | Zhipu GLM China API key | `ZHIPU_API_KEY` |
| `zai-coding-plan` | `provider-openai-compat` | Z.ai Coding Plan API key | `ZAI_API_KEY` |
| `zhipuai-coding-plan` | `provider-openai-compat` | Zhipu GLM Coding Plan China API key | `ZHIPU_API_KEY` |
| `xai` | `provider-openai-compat` | xAI API key | `XAI_API_KEY` |
| `openrouter` | `provider-openai-compat` | API key | `OPENROUTER_API_KEY` |
| `ollama` | `provider-openai-compat` | none (`http://localhost:11434/v1`) | |
| `lmstudio` | `provider-openai-compat` | none (`http://localhost:1234/v1`) | |

`provider-faux` is a scripted provider for tests and offline demos; it is not meant for real work.

Coding-plan presets (`kimi-code`, `kimi-code-global`, `zai-coding-plan`, `zhipuai-coding-plan`) bill to a subscription and report `subscription, not billed` in `/usage` instead of per-token API rates.

mare looks for a key in this order: the `api_key` set with `mare.provider` in `init.lua`, then the credential stored by `mare login` (`~/.config/mare/auth.json`, mode 0600), then the provider's environment variables.

## Signing in

```sh
mare login                              # configured model's provider; picker on TTY (exits 2 without TTY)
mare login openai                       # ChatGPT subscription (openai) explicitly
mare login openai --oauth               # force browser OAuth explicitly
mare login openai --device-auth         # ChatGPT with a device code, for SSH or no browser
printenv ANTHROPIC_API_KEY | mare login anthropic --with-api-key
printenv OPENAI_API_KEY | mare login openai --with-api-key
printenv XAI_API_KEY | mare login xai --with-api-key
mare login status                       # every provider and whether it has credentials
mare logout openai                      # remove local stored credentials (best-effort OAuth revocation for openai-codex only)
```

- Bare `mare login` tries the configured model's provider first. With no usable default, it opens a provider picker on a TTY and exits `2` without one (pass `mare login openai` explicitly for ChatGPT).
- `--with-api-key` reads from stdin only and refuses to run when stdin is a TTY, keeping keys out of shell history.
- Inside a session, `/login [provider]` passes the provider name to `llm` and refreshes that provider's model catalog in the background on success.
- Over `--rpc`, interactive login requires a connected UI; pass an API key explicitly via the `key` parameter of `llm.login`.
- Without a display (SSH, or Linux without `DISPLAY` / `WAYLAND_DISPLAY`), ChatGPT login offers device-code flow first.

### Provider login contract and `auth_keys`

Custom provider plugins registered with `ctx.llm:register_provider` participate in `/login`, `mare login`, `mare login status`, and `mare logout` by declaring:

- `login = { methods = { "oauth", "device", "api_key" }, run = function(io) ... end }`: advertises the supported login methods so mare validates `--oauth` / `--device-auth` / `--with-api-key` before calling `run(io)` (where `io` provides `say`, `ask`, `choose`, `method`, and optional `key`). When a caller omits `method` (such as `/login <provider>`), `run(io)` receives `io.method == nil`; passing `method = "auto"` resolves a concrete method before invoking `run(io)`.
- `auth_keys = { ... }`: lists every key in `auth.json` owned by the provider (defaulting to `{ provider }`). For example, `openai` declares `auth_keys = { "openai-codex", "openai" }`, so `mare logout openai` removes both local entries from `auth.json`. Its server-side revocation runs best-effort only for the `openai-codex` OAuth token; a separately pasted OpenAI API key is removed locally and is not revoked at OpenAI.
- `oauth = { device_url, token_url, client_id, scope?, params?, revoke_url?, label? }` (data-tier providers): enables RFC 8628 device-code login (`--device-auth`) alongside `--with-api-key`. Tokens are stored at `<provider>-oauth` in `auth.json` (mode `0600`), use `https://` (or loopback `http://`), refresh automatically (keeping an unrotated refresh token), retry once on 401 after a forced refresh, revoke best-effort on logout when `revoke_url` is set, never fall back silently to an API key, and mark OAuth responses `subscription = true`. Set `oauth = false` in an overlay to turn it off.

Lua plugins can inspect stored credential key names without reading secret values or running key commands via `ctx.llm:auth_keys(prefix?)` (returns sorted key names from `auth.json`, optionally filtered by literal prefix) or `ctx.llm:list_auth_keys(prefix?)` (returns `{ data = string[] }`). Over RPC, `llm.list_auth_keys` (`{ prefix? } -> { data: string[] }`), `llm.login`, and `llm.logout` are primary methods (restricted to owner connections; `llm.list_auth_keys` returns key names only and never exposes secret values), while `llm.list_providers` can also be granted to peer clients.

For non-interactive use, set the environment variable instead; nothing is written to disk:

```sh
export ANTHROPIC_API_KEY=...
mare -p -m anthropic/claude-sonnet-5-6 "summarize the diff"
```

To read a key from a password manager, give `api_key` a command. The command runs on demand, and its output is cached until the helper reports `expires_at` or a request returns 401:

```lua
mare.provider("anthropic", { api_key = { cmd = { "pass", "show", "anthropic/api-key" } } })
```

## Choosing a model

```sh
mare -m openai/gpt-6-luna               # this run
mare -m sonnet                          # an alias
```

In a session, `/model` opens the picker. Providers without credentials are grouped at the end as needing login. `/model <provider/id>` or `/model <alias>` switches directly, and `/model <text>` opens the picker filtered by that text. Opening the picker refreshes model lists older than ten minutes in the background. `Alt+P` opens the picker without losing your draft; `Alt+M` cycles through your favorite models, or the recently used ones if you have no favorites.

To set a default, use `init.lua`:

```lua
mare.setup {
  model = "openai/gpt-6-luna",
  favorite_models = { "openai/gpt-6-luna", "anthropic/claude-sonnet-5-6" },
  fallback_models = { "google/gemini-4-carbon" },   -- tried when the current model fails after its retries (overloaded, quota, missing, rate limit, server or connection error)
}
```

You can also set `MARE_MODEL`. An explicit `model` in `init.lua` (or the flag or variable) wins over the model you last picked with `/model`, which mare remembers in `state.json` (see below). The built-in aliases `sonnet`, `opus` and `haiku` select the newest Anthropic model of that family. Define your own with `mare.model`:

```lua
mare.model { provider = "openai", id = "gpt-6-luna", alias = "main" }
```

After that `-m main`, `/model main` and `fallback_models` accept `main`.

## Auxiliary model

A few plugins make model requests of their own beside the conversation. `auxiliary_model` names one model for such side tasks, usually a cheaper or faster one, and each task you want on it refers to it as `auxiliary`:

```lua
mare.plugin("llm", { auxiliary_model = "opencode-go/glm-5.3-flash" })
mare.plugin("compact", { summary_model = "auxiliary" })             -- conversation summaries
mare.plugin("approval-review-model", { model = "auxiliary" })       -- automatic approval reviews
```

Two reserved names work in these options and in `fallback_models`:

- `auxiliary` is the model set with `auxiliary_model`, or the conversation model while that option is unset.
- `primary` is the conversation model.

Setting `auxiliary_model` alone changes nothing: summaries and approval reviews stay on the conversation model until you point them at `auxiliary`. Summaries on the conversation model also reuse its prompt cache. If `auxiliary_model` names a model mare does not know, each task treats it like any unknown model: summaries use the conversation model, an approval review fails, and a fallback entry is skipped. `mare doctor` warns about it.

The names stand for side-task models only. `/model`, `model`, `--model` and a subagent's `model` refuse them, and `mare.model` does not accept them as an `alias`.

A side task sends part of the conversation to its model. When the auxiliary model belongs to another provider, that content goes to that provider and is billed there.

## Reasoning effort

Effort controls how much the model reasons before it answers. The levels are `off`, `minimal`, `low`, `medium`, `high`, `xhigh` and `max`; each model offers only some of them.

```sh
mare -e high "refactor this module"
```

In a session, `/effort` lists the levels the current model supports. `/effort high` sets one for this model and remembers it. `/effort high --session` changes only the current session. `Alt+,` lowers and `Alt+.` raises the level. If you ask for a level the model does not support, mare uses the nearest supported one and says so; it never clamps silently. `/show-reasoning` toggles showing full reasoning text instead of a one-line summary.

A model without an effort parameter reports that and lists the parameters it does have.

## Speed

Some models can answer faster for a higher price. On a ChatGPT login, the model list says which speeds a model offers and which one it uses by default; mare follows that default, so a model whose default is Fast runs Fast until you change it, and draws on the plan's usage faster.

`/fast` switches the current model between Fast and the standard speed, `/fast on` and `/fast off` set one. The choice is remembered for the model like its effort, also for `mare -p`; `--session` changes only the current session. While a model runs at another speed than the standard one, the status line shows it after the effort (`· Fast`). A model that does not offer Fast reports that.

A subagent runs at its parent's speed when its model offers it, and at the standard speed otherwise. When the parent's model has no speeds to choose from, the subagent uses its own model's default.

With an OpenAI API key only (never on a ChatGPT login or before credentials are read), Flex (`flex`, `cost_scale = 0.5`) is offered automatically for the models listed in OpenAI's Flex pricing table (and their dated snapshots): `gpt-6-astra`, `gpt-6-sol`, `gpt-6-luna`, `gpt-6.1-sol`, `gpt-6.1-terra`, `gpt-5.6-sol`, `gpt-5.6-terra`, `gpt-5.6-luna`, `gpt-5.5`, `gpt-5.5-pro`, `gpt-5.4`, `gpt-5.4-pro`, `gpt-5.4-mini`, `gpt-5.2`, and `gpt-5.1`. It is never selected by default. OpenAI states that Flex is unavailable on `gpt-6.2-astra`, `gpt-6.2-sol`, and future models; all other models need your own `service_tiers` entry. Fast (`priority`) is offered on API-key models only when the model's metadata lists it.

To choose Flex for unattended runs that may take longer:

```lua
mare.setup {
  models = {
    ["openai/gpt-6.1-terra"] = {
      params = { speed = "flex" },
    },
  },
}
```

For another provider, or to add a speed the provider does not list (including `priority`), name the speeds in the model's entry; `id` is sent as `service_tier` and optional `cost_scale` multiplies estimated costs (options with `cost_scale > 1` are marked with `*` in `/model` and `/doctor`). The entry replaces the provider's speeds, so include every speed you want to keep, Flex or Fast (`priority`) too:

```lua
mare.setup {
  models = {
    ["openai/gpt-6.1-terra"] = {
      service_tiers = {
        { id = "flex", name = "Flex", cost_scale = 0.5 },
        { id = "priority", name = "Fast", cost_scale = 2 },
      },
      params = { speed = "flex" },
    },
  },
}
```

A speed the model does not offer is never sent: mare uses the standard speed and says so.

## Refreshing the model list

Providers that can list their models cache the list in `~/.local/state/mare/models-cache/<provider>.json` and refresh it in the background after startup when it is older than a day. Metadata such as price, input types and limits is merged in from models.dev. To refresh now:

```sh
mare model refresh
```

This fetches the model lists of every provider that has credentials, plus the models.dev metadata. Set the `llm` plugin option `models_dev = false` to stop using models.dev:

```lua
mare.plugin("llm", { models_dev = false, catalog_refresh_ms = 7 * 24 * 3600 * 1000 })
```

## ChatGPT context window

ChatGPT's model list gives many models two windows: the listed `context_window` and `max_context_window`, the most the backend accepts (for `gpt-6-luna`, 272,000 and 872,000). mare uses the larger one, so the status line, `/context` and [automatic compaction](usage-and-compaction.md) work from 872,000. A request that long takes noticeably longer to its first token and uses more of a ChatGPT plan's usage. To keep the listed window:

```lua
mare.plugin("provider-openai", { full_context_window = false })
```

A per-model `context_window` still wins, within the limits described under Per-model overrides below. A `model_defaults` table given to `mare.provider("openai", ...)` replaces the provider's own, this setting included, so it also turns the larger window off. A model list cached by an older mare gets the larger window at its next refresh (daily, or `mare model refresh`).

## Per-model overrides

`models` in `mare.setup` overrides fields of a model, or defines one the provider does not list. The key is the `provider/id` ref.

```lua
mare.setup {
  models = {
    ["openai/gpt-6.1-terra"] = { context_window = 400000, max_output = 64000 },
    ["openrouter/qwen/qwen3-coder"] = { name = "Qwen3 Coder", context_window = 262144, reasoning = true },
  },
}
```

Common fields are `name`, `context_window`, `max_output`, `reasoning`, `efforts`, `input` (a list such as `{ "text", "image", "audio", "video" }`) and `cost` (`input`, `output`, `cache_read`, `cache_write`, `cache_write_1h`, per million tokens, plus `tiers`: a list of `{ size = ..., input = ..., ... }` prices for requests whose prompt, cached tokens included, exceeds `size`). `input` decides whether images, audio, and video are sent to the model: a model without `input` is treated as accepting images, while audio and video require explicit declaration in both `input` and the active wire's `media` field. Audio MIME aliases (`audio/x-wav`, `audio/wave`, `audio/vnd.wave` → `audio/wav`; `audio/mp3` → `audio/mpeg`; `audio/m4a`, `audio/x-m4a` → `audio/mp4`) are canonicalized at intake and before encoding. OpenAI Responses sends `audio/wav`, `audio/mpeg`, `audio/mp4`, `audio/webm`, and `audio/ogg` (other formats become a placeholder). OpenAI Chat Completions providers opt in with `media = { audio = true }` and send `audio/wav` and `audio/mpeg` (including their aliases). A model that is not otherwise known gets a 1,000,000-token context window and 16,384 maximum output until you set them. The context window matters: [automatic compaction](sessions.md) triggers from it. A `max_output` above half the context window, whether built in, listed by the provider or declared with the provider, is lowered to half so the rest stays for the conversation; one you set in `models` is kept as set.

When a provider's model list gives a model a `max_context_window` (ChatGPT's does), a `context_window` you set above it is lowered to it. This holds for every listed model, including one mare has no built-in entry for, such as one released after your mare version: its entry in `models` overrides only the fields it sets, and the rest keep the list's values. If such a model leaves the list, or you log out, it falls back to the defaults above for a model that is not otherwise known.

## Adding a custom provider

Any server that speaks one of mare's built-in wire protocols can be added with `mare.provider`. A name that is not a built-in provider, plus a `base_url`, defines a new provider. Two accounts of one service are two names.

Select the protocol with `wire_api` (defaults to `"chat"`):

| `wire_api` | Wire name (`wire`) | Request endpoint | Native authentication header |
| --- | --- | --- | --- |
| `"chat"` (default) | `openai-chat` | `<base_url>/chat/completions` | `Authorization: Bearer <key>` |
| `"responses"` | `openai-responses` | `<base_url>/responses` | `Authorization: Bearer <key>` |
| `"anthropic"` | `anthropic-messages` | `<base_url>/v1/messages` (or `<base_url>/messages` if `base_url` already ends in `/v1`) | `x-api-key: <key>` + `anthropic-version` |
| `"google"` | `google-generate` | `<base_url>/models/<model>:streamGenerateContent?alt=sse` | `x-goog-api-key: <key>` |

Example — an OpenAI Chat Completions endpoint (`wire_api = "chat"`, the default):

```lua
mare.provider("lab", {
  base_url = "http://10.0.0.5:8080/v1",
  api_key = "LAB_API_KEY",            -- an environment variable name, a { cmd = {...} } helper, or a literal
  default_model = "qwen3",
  default_context = 131072,
  models = {
    { model_id = "qwen3", context_window = 131072, max_output = 8192, reasoning = true, efforts = { "low", "medium", "high" } },
  },
})
```

Example — an Anthropic Messages endpoint (`wire_api = "anthropic"`):

```lua
mare.provider("claude-proxy", {
  wire_api = "anthropic",
  base_url = "https://gateway.example.com/anthropic",
  api_key = "CLAUDE_PROXY_API_KEY",
  headers = { ["x-team"] = "infra" },
  default_model = "claude-sonnet-5-6",
  models = {
    { model_id = "claude-sonnet-5-6", context_window = 200000, max_output = 32000, reasoning = true, adaptive = true },
  },
})
```

Example — a gateway with RFC 8628 device-code OAuth:

```lua
mare.provider("gateway", {
  wire_api = "chat",
  base_url = "https://gateway.example.com/v1",
  oauth = {
    device_url = "https://auth.example.com/oauth/device",
    token_url = "https://auth.example.com/oauth/token",
    revoke_url = "https://auth.example.com/oauth/revoke",
    client_id = "mare-gateway",
    scope = "openid offline_access",
    label = "Gateway subscription",
  },
})
```

```sh
mare -m lab/qwen3
mare -m claude-proxy/claude-sonnet-5-6
mare login gateway --device-auth
```

Common fields across all four wires: `no_key = true` for a server without authentication, `plan = true` for a coding-plan subscription (marks responses `subscription = true` so `/usage`, headless cost and `usage/changed` show `subscription, not billed`), `oauth` for RFC 8628 device-code sign-in (`false` disables it in overlays), `list_models = false` to disable catalog fetches (`GET /models` or `GET /v1/models`), `api_key` / `api_key_env`, `default_model`, `default_context`, `default_max_output`, `default_reasoning`, `key_prefixes`, `models_dev` (a models.dev provider id, or `false` to disable enrichment), `headers`, `query_params`, `retries`, `stream_idle_timeout_ms`, `connect_timeout_ms`, `drop_fields`, `transport` and `proxy`. For `anthropic` (`anthropic-messages`) endpoints, provider-level `auth` (`"x-api-key"` or `"bearer"`), `replay_unsigned_reasoning`, `fine_grained_tool_streaming`, `reasoning_budgets`, `reasoning_display`, `supports_long_cache_retention` and explicit `tool_update = "addition_only"` (off by default on custom endpoints) are also supported. For `responses` (`openai-responses`) endpoints that use the WebSocket (`transport = "websocket"`), `incremental = true` sends a request that only appends to the previous one as just the new items with `previous_response_id` (off by default: the server must support it; HTTP always sends the full input); on `providers.openai` it overrides the `provider-openai` option `incremental`, which is on only for `api.openai.com` and `chatgpt.com`. For `chat` (`openai-chat`) endpoints, `dialect` (`"deepseek"`, `"openrouter"`, `"kimi"`, `"cerebras"`, `"zai"`, `"together"`, `"qwen"`, …), `effort_param` (`"reasoning_effort"` or `"openrouter"`), `reasoning_format`, `max_tokens_key` (`"max_tokens"` or `"max_completion_tokens"`, default `"max_tokens"`), `cache_control_format`, `needs_reasoning_placeholder`, and per-model `structured_output` (`false` downgrades `output_schema` requests from `json_schema` to `{ type = "json_object" }` and records the adjustment) select protocol quirks without tying behaviour to the provider name; narrower fields take precedence over `dialect`, which in turn takes precedence over host and model-id detection.

In every `mare.provider` call, for a new provider or an overlay of a built-in one, each `headers` and `query_params` value can name an environment variable or a command, like `api_key`, and is resolved on every request, catalog fetches included. A string made only of capital letters, digits and `_`, starting with a letter (such as `"MY_TENANT"`), is read as an environment variable name, and the header or parameter is left out when that variable is unset or empty. `{ env = "NAME" }` reads a variable explicitly and is left out when it is unset. `{ cmd = { ... }, refresh_interval_ms = n }` sends the command's trimmed output and is left out when the command fails or prints nothing. Any other string is sent as written.

### Overlays and regional endpoints

Calling `mare.provider` with an existing built-in name overlays that preset field by field (`models`, when given, replaces the preset's seed list; changing `wire` or `wire_api` moves a data entry to the new wire, while code-backed providers ignore `wire`/`wire_api` and report a `mare doctor` warning). Built-in presets default to international endpoints; override `base_url` to point a preset at a regional or mainland endpoint or an internal gateway while keeping its dialect and credential variable:

```lua
mare.provider("kimi", { base_url = "https://api.moonshot.cn/v1" })
mare.provider("anthropic", { base_url = "https://gateway.example.com", headers = { ["x-team"] = "infra" } })
```

### Custom endpoints and provider plugins

Services compatible with an existing wire can be configured directly with `mare.provider`. When a service requires custom authentication, signing, or request framing, write a provider plugin.

## Runtime choices in `state.json`

When you pick a model or an effort inside a session, mare saves it to `~/.local/state/mare/state.json` instead of editing `init.lua`. The file holds `model`, `recent_models` and `model_params` (the effort and speed remembered for each model), plus other choices such as the status line segments. The next run starts from them, unless `init.lua`, an environment variable or a flag sets the same thing. Delete the key, or run with `--clean`, to ignore it. `/config` shows each option's value and where it came from.
