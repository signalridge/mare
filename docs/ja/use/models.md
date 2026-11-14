# モデルとプロバイダー

プロバイダーへのサインイン、モデルと推論の強度の選択、モデルのメタデータの上書き、OpenAI 互換エンドポイントの追加の方法を扱います。

モデルは `provider/id` の形で指定します。例: `openai/gpt-6.1-terra`。プロバイダーは組み込みのプラグインで、それぞれが自分のモデルを登録します。サインイン後に、ライブのモデル一覧を取得するものもあります。

## プロバイダー

| プロバイダー | プラグイン | 認証 | 環境変数 |
| --- | --- | --- | --- |
| `openai` | `provider-openai` | ChatGPT サブスクリプション (ブラウザーまたはデバイスコード)、または API キー | `OPENAI_API_KEY` |
| `anthropic` | `provider-anthropic` | API キー | `ANTHROPIC_API_KEY` |
| `google` | `provider-google` | Gemini API キー | `GEMINI_API_KEY`、`GOOGLE_API_KEY` |
| `opencode-go` | `provider-opencode-go` | opencode Go API キー | `OPENCODE_API_KEY` |
| `deepseek` | `provider-openai-compat` | API キー | `DEEPSEEK_API_KEY` |
| `kimi` | `provider-openai-compat` | Moonshot API キー | `MOONSHOT_API_KEY` |
| `openrouter` | `provider-openai-compat` | API キー | `OPENROUTER_API_KEY` |
| `ollama` | `provider-openai-compat` | なし (`http://localhost:11434/v1`) | |

`provider-faux` は、テストやオフラインのデモ向けのスクリプト化されたプロバイダーです。実際の作業には向きません。

mare は次の順序でキーを探します。`init.lua` の `mare.provider` で設定した `api_key`、次に `mare login` が保存した認証情報 (`~/.config/mare/auth.json`、モード 0600)、最後にプロバイダーの環境変数です。

## サインイン

```sh
mare login                              # ChatGPT subscription (openai)
mare login --device-auth                # ChatGPT with a device code, for SSH or no browser
printenv ANTHROPIC_API_KEY | mare login anthropic --with-api-key
printenv OPENAI_API_KEY | mare login openai --with-api-key
mare login status                       # every provider and whether it has credentials
mare logout openai                      # remove stored credentials (mare tries to revoke tokens first)
```

`--with-api-key` はキーを標準入力からのみ読み取ります。stdin が端末の場合は実行を拒否するため、キーがシェルの履歴に残ることはありません。セッション内では、`/login [provider]` と `/logout [provider]` が同じことをします。ディスプレイのないマシン (SSH、`DISPLAY` も `WAYLAND_DISPLAY` もない Linux) では、ChatGPT のログインはまずデバイスコードを提示します。

非対話での利用では、代わりに環境変数を設定します。ディスクには何も書き込まれません。

```sh
export ANTHROPIC_API_KEY=...
mare -p -m anthropic/claude-sonnet-5-5 "summarize the diff"
```

パスワードマネージャーからキーを読み取るには、`api_key` にコマンドを指定します。コマンドは必要なときに実行され、その出力は、ヘルパーが `expires_at` を報告するか、リクエストが 401 を返すまでキャッシュされます。

```lua
mare.provider("anthropic", { api_key = { cmd = { "pass", "show", "anthropic/api-key" } } })
```

## モデルを選ぶ

```sh
mare -m openai/gpt-6.1-terra            # this run
mare -m sonnet                          # an alias
```

セッション内では、`/model` でピッカーが開きます。認証情報のないプロバイダーは、ログインが必要なものとして末尾にまとめられます。`/model <provider/id>` や `/model <alias>` で直接切り替えられ、`/model <text>` はそのテキストで絞り込んだピッカーを開きます。ピッカーを開くと、10 分より古いモデル一覧がバックグラウンドで更新されます。`Alt+P` は入力中の下書きを失わずにピッカーを開き、`Alt+M` はお気に入りのモデルを順に切り替えます。お気に入りがなければ、最近使ったモデルを順に切り替えます。

既定値を設定するには、`init.lua` を使います。

```lua
mare.setup {
  model = "openai/gpt-6.1-terra",
  favorite_models = { "openai/gpt-6.1-terra", "anthropic/claude-sonnet-5-5" },
  fallback_models = { "google/gemini-2.5-pro" },   -- tried when the current model is overloaded or out of quota
}
```

`MARE_MODEL` でも設定できます。`init.lua` (またはフラグや環境変数) に明示した `model` は、`/model` で最後に選んで mare が `state.json` に記憶しているモデルより優先されます (後述)。組み込みの別名 `sonnet`、`opus`、`haiku` は、そのファミリーの最新の Anthropic モデルを選びます。独自の別名は `mare.model` で定義します。

```lua
mare.model { provider = "openai", id = "gpt-6.1-terra", alias = "main" }
```

これ以降、`-m main`、`/model main`、`fallback_models` で `main` を使えます。

## 推論の強度

effort は、モデルが回答前にどれだけ推論するかを制御します。レベルは `off`、`minimal`、`low`、`medium`、`high`、`xhigh`、`max` で、モデルごとに提供されるのはその一部です。

```sh
mare -e high "refactor this module"      # --thinking is an alias of --effort
```

セッション内では、`/thinking` (別名 `/effort`) が現在のモデルの対応レベルを一覧表示します。`/thinking high` はこのモデルにレベルを設定して記憶し、`/thinking high --session` は現在のセッションだけを変更します。`Alt+,` でレベルを下げ、`Alt+.` で上げます。モデルが対応していないレベルを指定すると、mare は最も近い対応レベルを使い、その旨を知らせます。黙って丸めることはありません。`/show-thinking` は、1 行の要約ではなく思考テキスト全文を表示するかどうかを切り替えます。

effort パラメーターのないモデルでは、その旨が報告され、そのモデルが持つパラメーターが一覧表示されます。

## モデル一覧を更新する

モデルを一覧表示できるプロバイダーは、一覧を `~/.local/state/mare/models-cache/<provider>.json` にキャッシュし、1 日より古い場合は起動後にバックグラウンドで更新します。価格、入力タイプ、上限などのメタデータは models.dev から統合されます。今すぐ更新するには次を実行します。

```sh
mare models refresh
```

認証情報のあるすべてのプロバイダーのモデル一覧と、models.dev のメタデータを取得します。models.dev を使わないようにするには、`llm` プラグインのオプション `models_dev = false` を設定します。

```lua
mare.plugin("llm", { models_dev = false, catalog_refresh_ms = 7 * 24 * 3600 * 1000 })
```

## モデルごとの上書き

`mare.setup` の `models` は、モデルのフィールドを上書きするか、プロバイダーが一覧に含めないモデルを定義します。キーは `provider/id` の参照です。

```lua
mare.setup {
  models = {
    ["openai/gpt-6.1-terra"] = { context_window = 921000, max_output = 64000 },
    ["openrouter/qwen/qwen3-coder"] = { name = "Qwen3 Coder", context_window = 262144, reasoning = true },
  },
}
```

よく使うフィールドは、`name`、`context_window`、`max_output`、`reasoning`、`efforts`、`input` (`{ "text", "image" }` のようなリスト)、`cost` (`input`、`output`、`cache_read`。100 万トークンあたり) です。それ以外で情報のないモデルには、設定するまで 128,000 トークンのコンテキストウィンドウと 16,384 の最大出力が割り当てられます。コンテキストウィンドウは重要です。[自動コンパクション](sessions.md) はこれを基準に発動します。

## OpenAI 互換プロバイダーを追加する

Chat Completions API に対応するサーバーは、`mare.provider` で追加できます。組み込みでない名前と `base_url` を指定すると、新しいプロバイダーが定義されます。同じサービスの 2 つのアカウントは、2 つの名前になります。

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

便利なフィールドは次のとおりです。認証のないサーバーには `no_key = true`、サーバーのモデル一覧を読み取るには `list_models`、effort の送り方を指定する `effort_param` (`"reasoning_effort"` または `"openrouter"`)、`headers`、`query_params`、`retries`、`stream_idle_timeout_ms`、`connect_timeout_ms`、`proxy` があります。`wire_api = "responses"` は、プロバイダーを OpenAI Responses API に向けるもので、`provider-openai` に属します。組み込みプロバイダーのアドレスだけを、たとえばゲートウェイ経由にするために変更するには、`base_url` を設定します。

```lua
mare.provider("anthropic", { base_url = "https://gateway.example.com", headers = { ["x-team"] = "infra" } })
```

## `state.json` に保存される実行時の選択

セッション内でモデルや effort を選ぶと、mare は `init.lua` を編集せずに `~/.local/state/mare/state.json` に保存します。このファイルには、`model`、`recent_models`、`model_params` (モデルごとに記憶された effort) のほか、ステータスラインのセグメントなどの選択が入ります。次回の実行はそれらから始まります。ただし、`init.lua`、環境変数、フラグが同じ項目を設定している場合を除きます。無視するには、キーを削除するか、`--clean` で実行します。`/config` は各オプションの値と、その由来を表示します。
