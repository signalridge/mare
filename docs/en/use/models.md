# Models and providers

How to sign in to a provider, pick a model and a reasoning effort, override model metadata, and add an OpenAI-compatible endpoint.

A model is named `provider/id`, for example `openai/gpt-6.1-terra`. The providers are built-in plugins; each registers its models, and some also fetch a live model list once you are signed in.

## Providers

| Provider | Plugin | Authentication | Environment variable |
| --- | --- | --- | --- |
| `openai` | `provider-openai` | ChatGPT subscription (browser or device code), or an API key | `OPENAI_API_KEY` |
| `anthropic` | `provider-anthropic` | API key | `ANTHROPIC_API_KEY` |
| `google` | `provider-google` | Gemini API key | `GEMINI_API_KEY`, `GOOGLE_API_KEY` |
| `opencode-go` | `provider-opencode-go` | opencode Go API key | `OPENCODE_API_KEY` |
| `deepseek` | `provider-openai-compat` | API key | `DEEPSEEK_API_KEY` |
| `kimi` | `provider-openai-compat` | Moonshot API key | `MOONSHOT_API_KEY` |
| `openrouter` | `provider-openai-compat` | API key | `OPENROUTER_API_KEY` |
| `ollama` | `provider-openai-compat` | none (`http://localhost:11434/v1`) | |

`provider-faux` is a scripted provider for tests and offline demos; it is not meant for real work.

mare looks for a key in this order: the `api_key` set with `mare.provider` in `init.lua`, then the credential stored by `mare login` (`~/.config/mare/auth.json`, mode 0600), then the provider's environment variables.

## Signing in

```sh
mare login                              # ChatGPT subscription (openai)
mare login --device-auth                # ChatGPT with a device code, for SSH or no browser
printenv ANTHROPIC_API_KEY | mare login anthropic --with-api-key
printenv OPENAI_API_KEY | mare login openai --with-api-key
mare login status                       # every provider and whether it has credentials
mare logout openai                      # remove stored credentials (mare tries to revoke tokens first)
```

`--with-api-key` reads the key from stdin only; it refuses to run if stdin is a terminal, so a key never ends up in your shell history. Inside a session, `/login [provider]` and `/logout [provider]` do the same. On a machine with no display (SSH, Linux without `DISPLAY` or `WAYLAND_DISPLAY`), the ChatGPT login offers a device code first.

For non-interactive use, set the environment variable instead; nothing is written to disk:

```sh
export ANTHROPIC_API_KEY=...
mare -p -m anthropic/claude-sonnet-5-5 "summarize the diff"
```

To read a key from a password manager, give `api_key` a command. The command runs on demand, and its output is cached until the helper reports `expires_at` or a request returns 401:

```lua
mare.provider("anthropic", { api_key = { cmd = { "pass", "show", "anthropic/api-key" } } })
```

## Choosing a model

```sh
mare -m openai/gpt-6.1-terra            # this run
mare -m sonnet                          # an alias
```

In a session, `/model` opens the picker. Providers without credentials are grouped at the end as needing login. `/model <provider/id>` or `/model <alias>` switches directly, and `/model <text>` opens the picker filtered by that text. Opening the picker refreshes model lists older than ten minutes in the background. `Alt+P` opens the picker without losing your draft; `Alt+M` cycles through your favorite models, or the recently used ones if you have no favorites.

To set a default, use `init.lua`:

```lua
mare.setup {
  model = "openai/gpt-6.1-terra",
  favorite_models = { "openai/gpt-6.1-terra", "anthropic/claude-sonnet-5-5" },
  fallback_models = { "google/gemini-2.5-pro" },   -- tried when the current model is overloaded or out of quota
}
```

You can also set `MARE_MODEL`. An explicit `model` in `init.lua` (or the flag or variable) wins over the model you last picked with `/model`, which mare remembers in `state.json` (see below). The built-in aliases `sonnet`, `opus` and `haiku` select the newest Anthropic model of that family. Define your own with `mare.model`:

```lua
mare.model { provider = "openai", id = "gpt-6.1-terra", alias = "main" }
```

After that `-m main`, `/model main` and `fallback_models` accept `main`.

## Reasoning effort

Effort controls how much the model reasons before it answers. The levels are `off`, `minimal`, `low`, `medium`, `high`, `xhigh` and `max`; each model offers only some of them.

```sh
mare -e high "refactor this module"      # --thinking is an alias of --effort
```

In a session, `/thinking` (alias `/effort`) lists the levels the current model supports. `/thinking high` sets one for this model and remembers it. `/thinking high --session` changes only the current session. `Alt+,` lowers and `Alt+.` raises the level. If you ask for a level the model does not support, mare uses the nearest supported one and says so; it never clamps silently. `/show-thinking` toggles showing full thinking text instead of a one-line summary.

A model without an effort parameter reports that and lists the parameters it does have.

## Refreshing the model list

Providers that can list their models cache the list in `~/.local/state/mare/models-cache/<provider>.json` and refresh it in the background after startup when it is older than a day. Metadata such as price, input types and limits is merged in from models.dev. To refresh now:

```sh
mare models refresh
```

This fetches the model lists of every provider that has credentials, plus the models.dev metadata. Set the `llm` plugin option `models_dev = false` to stop using models.dev:

```lua
mare.plugin("llm", { models_dev = false, catalog_refresh_ms = 7 * 24 * 3600 * 1000 })
```

## Per-model overrides

`models` in `mare.setup` overrides fields of a model, or defines one the provider does not list. The key is the `provider/id` ref.

```lua
mare.setup {
  models = {
    ["openai/gpt-6.1-terra"] = { context_window = 921000, max_output = 64000 },
    ["openrouter/qwen/qwen3-coder"] = { name = "Qwen3 Coder", context_window = 262144, reasoning = true },
  },
}
```

Common fields are `name`, `context_window`, `max_output`, `reasoning`, `efforts`, `input` (a list such as `{ "text", "image" }`) and `cost` (`input`, `output`, `cache_read`, per million tokens). A model that is not otherwise known gets a 128,000-token context window and 16,384 maximum output until you set them. The context window matters: [automatic compaction](sessions.md) triggers from it.

## Adding an OpenAI-compatible provider

Any server that speaks the Chat Completions API can be added with `mare.provider`. A name that is not a built-in provider, plus a `base_url`, defines a new provider. Two accounts of one service are two names.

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

Useful fields: `no_key = true` for a server without authentication, `list_models` to read the server's model list, `effort_param` (`"reasoning_effort"` or `"openrouter"`) to say how effort is sent, `headers`, `query_params`, `retries`, `stream_idle_timeout_ms`, `connect_timeout_ms` and `proxy`. `wire_api = "responses"` points the provider at the OpenAI Responses API instead and belongs to `provider-openai`. To change only the address of a built-in provider, for example to use a gateway, set its `base_url`:

```lua
mare.provider("anthropic", { base_url = "https://gateway.example.com", headers = { ["x-team"] = "infra" } })
```

## Runtime choices in `state.json`

When you pick a model or an effort inside a session, mare saves it to `~/.local/state/mare/state.json` instead of editing `init.lua`. The file holds `model`, `recent_models` and `model_params` (the effort remembered for each model), plus other choices such as the status line segments. The next run starts from them, unless `init.lua`, an environment variable or a flag sets the same thing. Delete the key, or run with `--clean`, to ignore it. `/config` shows each option's value and where it came from.
