# モデルとプロバイダー

プロバイダーへのサインイン、モデルと推論の強度の選択、モデルのメタデータの上書き、カスタムプロバイダーの追加の方法を扱います。

モデルは `provider/id` の形で指定します。例: `openai/gpt-6-luna`。プロバイダーは組み込みのプラグインで、それぞれが自分のモデルを登録します。サインイン後に、ライブのモデル一覧を取得するものもあります。

## プロバイダー

| プロバイダー | プラグイン | 認証 | 環境変数 |
| --- | --- | --- | --- |
| `openai` | `provider-openai` | ChatGPT サブスクリプション (ブラウザーまたはデバイスコード)、または API キー | `OPENAI_API_KEY` |
| `anthropic` | `provider-anthropic` | API キー | `ANTHROPIC_API_KEY` |
| `google` | `provider-google` | Gemini API キー | `GEMINI_API_KEY`、`GOOGLE_API_KEY` |
| `opencode-go` | `provider-opencode-go` | opencode Go API キー | `OPENCODE_API_KEY` |
| `deepseek` | `provider-openai-compat` | API キー | `DEEPSEEK_API_KEY` |
| `kimi` | `provider-openai-compat` | Moonshot API キー | `MOONSHOT_API_KEY` |
| `kimi-cn` | `provider-openai-compat` | Moonshot 中国リージョン API キー | `MOONSHOT_API_KEY` |
| `kimi-code` | `provider-openai-compat` | Kimi Code API キー (コーディングプラン) | `KIMI_API_KEY` |
| `kimi-code-global` | `provider-openai-compat` | Kimi Code グローバル API キー (コーディングプラン) | `KIMI_API_KEY` |
| `minimax` | `provider-openai-compat` | MiniMax API キー | `MINIMAX_API_KEY` |
| `minimax-cn` | `provider-openai-compat` | MiniMax 中国リージョン API キー | `MINIMAX_API_KEY` |
| `zai` | `provider-openai-compat` | Z.ai API キー | `ZAI_API_KEY` |
| `zhipu-cn` | `provider-openai-compat` | Zhipu GLM 中国リージョン API キー | `ZHIPU_API_KEY` |
| `zai-coding-plan` | `provider-openai-compat` | Z.ai Coding Plan API キー | `ZAI_API_KEY` |
| `zhipuai-coding-plan` | `provider-openai-compat` | Zhipu GLM Coding Plan 中国リージョン API キー | `ZHIPU_API_KEY` |
| `xai` | `provider-openai-compat` | xAI API キー | `XAI_API_KEY` |
| `openrouter` | `provider-openai-compat` | API キー | `OPENROUTER_API_KEY` |
| `ollama` | `provider-openai-compat` | なし (`http://localhost:11434/v1`) | |
| `lmstudio` | `provider-openai-compat` | なし (`http://localhost:1234/v1`) | |

`provider-faux` は、テストやオフラインのデモ向けのスクリプト化されたプロバイダーです。実際の作業には向きません。

コーディングプランのプリセット (`kimi-code`、`kimi-code-global`、`zai-coding-plan`、`zhipuai-coding-plan`) はサブスクリプション課金として扱われ、`/usage` ではトークン単価の代わりに `subscription, not billed` と表示されます。

mare は次の順序でキーを探します。`init.lua` の `mare.provider` で設定した `api_key`、次に `mare login` が保存した認証情報 (`~/.config/mare/auth.json`、モード 0600)、最後にプロバイダーの環境変数です。

## サインイン

```sh
mare login                              # 設定済みモデルのプロバイダーを試行 (既定なしなら TTY でピッカー、非 TTY は終了コード 2)
mare login openai                       # ChatGPT サブスクリプション (openai) を明示指定
mare login openai --oauth               # ブラウザー OAuth を明示的に指定
mare login openai --device-auth         # SSH やブラウザーなし環境向けのデバイスコードログイン
printenv ANTHROPIC_API_KEY | mare login anthropic --with-api-key
printenv OPENAI_API_KEY | mare login openai --with-api-key
printenv XAI_API_KEY | mare login xai --with-api-key
mare login status                       # 各プロバイダーの認証状態を表示
mare logout openai                      # ローカル認証情報を削除 (OAuth 失効は openai-codex のみベストエフォート)
```

- 引数なしの `mare login` は設定済みモデルのプロバイダーを優先し、既定がなければ TTY でピッカーを開き、非 TTY では終了コード `2` で終了します (ChatGPT を明示する場合は `mare login openai`)。
- `--with-api-key` は標準入力からのみキーを読み取り、stdin が端末の場合は拒否してシェル履歴への混入を防ぎます。
- セッション内の `/login [provider]` はプロバイダー名のみを `llm` に渡し、成功後にモデル一覧をバックグラウンド更新します。
- `--rpc` の対話ログインには接続済み UI が必要です。API キーを明示する場合は RPC メソッド `llm.login` の `key` パラメーターを使います。
- ディスプレイがない環境 (SSH、`DISPLAY` / `WAYLAND_DISPLAY` 未設定の Linux) では、ChatGPT ログインはデバイスコードを優先提示します。

### プロバイダーのログイン契約と `auth_keys`

`ctx.llm:register_provider` で登録するカスタムプロバイダープラグインは、次のフィールドを宣言することで `/login`、`mare login`、`mare login status`、`mare logout` に統合できます。

- `login = { methods = { "oauth", "device", "api_key" }, run = function(io) ... end }`: 対応するログイン方式を宣言します。mare は `run(io)` (`io` は `say`、`ask`、`choose`、`method`、任意の `key` を提供) を呼ぶ前に `--oauth` / `--device-auth` / `--with-api-key` の妥当性を検証します。`/login <provider>` のように `method` を省略した呼び出しでは `io.method` は `nil` のまま渡され、`method = "auto"` を明示した場合にのみ具体的な方式が解決されて渡されます。
- `auth_keys = { ... }`: そのプロバイダーが `auth.json` 内で所有するキー一覧 (既定は `{ provider }`)。たとえば `openai` は `auth_keys = { "openai-codex", "openai" }` を宣言しているため、`mare logout openai` は両方のローカルエントリを `auth.json` から削除します。ただしサーバー側のトークン失効は `openai-codex` の OAuth トークンに対してベストエフォートで行うだけで、別途貼り付けた OpenAI API キーはローカルから消えるのみで OpenAI 側では失効されません。
- `oauth = { device_url, token_url, client_id, scope?, params?, revoke_url?, label? }` (データ層プロバイダー): `--with-api-key` と併せて RFC 8628 デバイスコードログイン (`--device-auth`) を有効にします。トークンは `auth.json` (モード `0600`) の `<provider>-oauth` に保存され、URL は `https://` (またはループバック `http://`) のみ許可され、自動更新 (ローテーションされない refresh token を保持)、401 時の強制更新と 1 回のリトライ、`revoke_url` 指定時のベストエフォート失効を行い、失敗時に API キーへ暗黙フォールバックせず OAuth 応答を `subscription = true` とマークします。オーバーレイで `oauth = false` を指定すると無効化できます。

Lua プラグインは `ctx.llm:auth_keys(prefix?)`（`auth.json` に保存されている認証キー名のソート済み配列を返す。リテラル接頭辞での絞り込み可）または `ctx.llm:list_auth_keys(prefix?)`（`{ data = string[] }` を返す）でキー名を取得できます。RPC 側では `llm.list_auth_keys`（`{ prefix? } -> { data: string[] }`）、`llm.login`、`llm.logout` は primary メソッド（owner 接続のみ呼び出し可能でピア接続には非公開。`llm.list_auth_keys` はキー名だけを返し、シークレット値は返さずキー取得コマンドも実行しません）であり、ピア接続に許可できるのは `llm.list_providers` です。

非対話での利用では、代わりに環境変数を設定します。ディスクには何も書き込まれません。

```sh
export ANTHROPIC_API_KEY=...
mare -p -m anthropic/claude-sonnet-5-6 "summarize the diff"
```

パスワードマネージャーからキーを読み取るには、`api_key` にコマンドを指定します。コマンドは必要なときに実行され、その出力は、ヘルパーが `expires_at` を報告するか、リクエストが 401 を返すまでキャッシュされます。

```lua
mare.provider("anthropic", { api_key = { cmd = { "pass", "show", "anthropic/api-key" } } })
```

## モデルを選ぶ

```sh
mare -m openai/gpt-6-luna               # this run
mare -m sonnet                          # an alias
```

セッション内では、`/model` でピッカーが開きます。認証情報のないプロバイダーは、ログインが必要なものとして末尾にまとめられます。`/model <provider/id>` や `/model <alias>` で直接切り替えられ、`/model <text>` はそのテキストで絞り込んだピッカーを開きます。ピッカーを開くと、10 分より古いモデル一覧がバックグラウンドで更新されます。`Alt+P` は入力中の下書きを失わずにピッカーを開き、`Alt+M` はお気に入りのモデルを順に切り替えます。お気に入りがなければ、最近使ったモデルを順に切り替えます。

既定値を設定するには、`init.lua` を使います。

```lua
mare.setup {
  model = "openai/gpt-6-luna",
  favorite_models = { "openai/gpt-6-luna", "anthropic/claude-sonnet-5-6" },
  fallback_models = { "google/gemini-4-carbon" },   -- tried when the current model fails after its retries (overloaded, quota, missing, rate limit, server or connection error)
}
```

`MARE_MODEL` でも設定できます。`init.lua` (またはフラグや環境変数) に明示した `model` は、`/model` で最後に選んで mare が `state.json` に記憶しているモデルより優先されます (後述)。組み込みの別名 `sonnet`、`opus`、`haiku` は、そのファミリーの最新の Anthropic モデルを選びます。独自の別名は `mare.model` で定義します。

```lua
mare.model { provider = "openai", id = "gpt-6-luna", alias = "main" }
```

これ以降、`-m main`、`/model main`、`fallback_models` で `main` を使えます。

## 補助モデル

一部のプラグインは、会話とは別に独自のモデルリクエストを送ります。`auxiliary_model` はこうした付随タスク用のモデルを 1 つ指定します。通常は、より安価か高速なモデルです。それを使わせたいタスクのオプションには `auxiliary` と書きます。

```lua
mare.plugin("llm", { auxiliary_model = "opencode-go/glm-5.3-flash" })
mare.plugin("compact", { summary_model = "auxiliary" })             -- conversation summaries
mare.plugin("approval-review-model", { model = "auxiliary" })       -- automatic approval reviews
```

これらのオプションと `fallback_models` では、2 つの予約名を使えます。

- `auxiliary` は `auxiliary_model` で指定したモデルです。このオプションが未設定なら会話のモデルになります。
- `primary` は会話のモデルです。

`auxiliary_model` を設定しただけでは何も変わりません。要約と承認レビューは、`auxiliary` を指定するまで会話のモデルを使います。会話のモデルで要約すると、そのプロンプトキャッシュも再利用できます。`auxiliary_model` が mare の知らないモデルを指している場合、各タスクは未知のモデルと同じように扱います。要約は会話のモデルを使い、承認レビューは失敗し、フォールバックの項目はスキップされます。`mare doctor` はこれを警告します。

この 2 つの名前は付随タスクのモデルだけを表します。`/model`、`model`、`--model`、サブエージェントの `model` では拒否され、`mare.model` の `alias` にも使えません。

付随タスクは会話の一部をそのモデルに送ります。補助モデルが別のプロバイダーのものなら、その内容はそのプロバイダーに送られ、そこで課金されます。

## 推論の強度

effort は、モデルが回答前にどれだけ推論するかを制御します。レベルは `off`、`minimal`、`low`、`medium`、`high`、`xhigh`、`max` で、モデルごとに提供されるのはその一部です。

```sh
mare -e high "refactor this module"
```

セッション内では、`/effort` が現在のモデルの対応レベルを一覧表示します。`/effort high` はこのモデルにレベルを設定して記憶し、`/effort high --session` は現在のセッションだけを変更します。`Alt+,` でレベルを下げ、`Alt+.` で上げます。モデルが対応していないレベルを指定すると、mare は最も近い対応レベルを使い、その旨を知らせます。黙って丸めることはありません。`/show-reasoning` は、1 行の要約ではなく思考テキスト全文を表示するかどうかを切り替えます。

effort パラメーターのないモデルでは、その旨が報告され、そのモデルが持つパラメーターが一覧表示されます。

## 速度

一部のモデルは、より高い料金でより速く回答できます。ChatGPT ログインでは、モデルが提供する速度と既定の速度がモデル一覧に含まれます。mare はその既定に従うため、既定が Fast のモデルは変更するまで Fast で動作し、プランの使用量もその分速く消費します。

`/fast` は現在のモデルを Fast と標準速度の間で切り替え、`/fast on` と `/fast off` は一方を設定します。選択は effort と同じくモデルごとに記憶され、`mare -p` にも適用されます。`--session` は現在のセッションだけを変更します。モデルが標準以外の速度で動作している間は、ステータスラインの effort の後に表示されます (`· Fast`)。Fast を提供しないモデルでは、その旨が報告されます。

サブエージェントは、そのモデルが親の速度を提供していればその速度で、そうでなければ標準速度で動作します。親のモデルに選べる速度がない場合、サブエージェントは自身のモデルの既定の速度を使います。

OpenAI API キー使用時のみ (ChatGPT ログインや認証情報読み取り前には適用されません)、OpenAI の Flex 料金表にあるモデルとその日付付きスナップショットに対して Flex (`flex`、`cost_scale = 0.5`) が自動的に提供されます: `gpt-6-astra`、`gpt-6-sol`、`gpt-6-luna`、`gpt-6.1-sol`、`gpt-6.1-terra`、`gpt-5.6-sol`、`gpt-5.6-terra`、`gpt-5.6-luna`、`gpt-5.5`、`gpt-5.5-pro`、`gpt-5.4`、`gpt-5.4-pro`、`gpt-5.4-mini`、`gpt-5.2`、`gpt-5.1`。既定では選択されません。OpenAI は `gpt-6.2-astra`、`gpt-6.2-sol` および今後のモデルでは Flex を利用できないとしており、それ以外のモデルには `service_tiers` の手動設定が必要です。API キーモデルの Fast (`priority`) は、モデルのメタデータに記載されている場合にのみ提供されます。

時間がかかってもよい無人実行で Flex を選ぶには:

```lua
mare.setup {
  models = {
    ["openai/gpt-6.1-terra"] = {
      params = { speed = "flex" },
    },
  },
}
```

ほかのプロバイダーを使う場合や、プロバイダーが一覧に載せていない速度 (`priority` を含む) を追加する場合は、モデルのエントリーに速度を記述します。`id` が `service_tier` として送信され、省略可能な `cost_scale` が推定費用に掛けられます (`cost_scale > 1` の選択肢には `/model` と `/doctor` で `*` が付きます)。このエントリーはプロバイダーの速度を置き換えるため、Flex や Fast (`priority`) も含め、残したい速度をすべて記述してください:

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

モデルが提供しない速度が送信されることはありません。mare は標準速度を使い、その旨を知らせます。

## モデル一覧を更新する

モデルを一覧表示できるプロバイダーは、一覧を `~/.local/state/mare/models-cache/<provider>.json` にキャッシュし、1 日より古い場合は起動後にバックグラウンドで更新します。価格、入力タイプ、上限などのメタデータは models.dev から統合されます。今すぐ更新するには次を実行します。

```sh
mare model refresh
```

認証情報のあるすべてのプロバイダーのモデル一覧と、models.dev のメタデータを取得します。models.dev を使わないようにするには、`llm` プラグインのオプション `models_dev = false` を設定します。

```lua
mare.plugin("llm", { models_dev = false, catalog_refresh_ms = 7 * 24 * 3600 * 1000 })
```

## ChatGPT のコンテキストウィンドウ

ChatGPT のモデル一覧は、多くのモデルに 2 つのウィンドウを示します。一覧上の `context_window` と、バックエンドが受け付ける最大の `max_context_window` です (`gpt-6-luna` ではそれぞれ 272,000 と 872,000)。mare は大きい方を使うため、ステータスライン、`/context`、[自動コンパクション](usage-and-compaction.md) は 872,000 を基準にします。これほど長いリクエストは、最初のトークンまでの時間が目に見えて長くなり、ChatGPT プランの使用量も多く消費します。一覧上のウィンドウのままにするには次のようにします。

```lua
mare.plugin("provider-openai", { full_context_window = false })
```

モデルごとの `context_window` は引き続き優先されます。その上限は、下記の「モデルごとの上書き」で説明します。`mare.provider("openai", ...)` に渡した `model_defaults` テーブルは、この設定を含めてプロバイダー自身のものを置き換えるため、大きい方のウィンドウも無効になります。古い mare がキャッシュしたモデル一覧は、次回の更新時 (1 日ごと、または `mare model refresh`) に大きい方のウィンドウになります。

## モデルごとの上書き

`mare.setup` の `models` は、モデルのフィールドを上書きするか、プロバイダーが一覧に含めないモデルを定義します。キーは `provider/id` の参照です。

```lua
mare.setup {
  models = {
    ["openai/gpt-6.1-terra"] = { context_window = 400000, max_output = 64000 },
    ["openrouter/qwen/qwen3-coder"] = { name = "Qwen3 Coder", context_window = 262144, reasoning = true },
  },
}
```

よく使うフィールドは、`name`、`context_window`、`max_output`、`reasoning`、`efforts`、`input` (`{ "text", "image", "audio", "video" }` のようなリスト)、`cost` (`input`、`output`、`cache_read`、`cache_write`、`cache_write_1h`。100 万トークンあたり。加えて `tiers`: キャッシュ分を含むプロンプトが `size` を超えるリクエストの価格を表す `{ size = ..., input = ..., ... }` のリスト) です。`input` は画像・音声・動画をモデルに送るかどうかを決めます。`input` のないモデルは画像を受け付けるものとして扱われますが、音声と動画は `input` とアクティブな wire の `media` フィールドの両方で明示的に宣言されている必要があります。音声 MIME のエイリアス（`audio/x-wav`・`audio/wave`・`audio/vnd.wave` → `audio/wav`、`audio/mp3` → `audio/mpeg`、`audio/m4a`・`audio/x-m4a` → `audio/mp4`）は取り込み時とエンコード前に正規化されます。OpenAI Responses は `audio/wav`・`audio/mpeg`・`audio/mp4`・`audio/webm`・`audio/ogg` のみを送信します（その他の形式はプレースホルダーに置換）。OpenAI Chat Completions プロバイダーは `media = { audio = true }` の明示が必要で、`audio/wav` と `audio/mpeg`（エイリアス含む）のみを送信します。それ以外で情報のないモデルには、設定するまで 1,000,000 トークンのコンテキストウィンドウと 16,384 の最大出力が割り当てられます。コンテキストウィンドウは重要です。[自動コンパクション](sessions.md) はこれを基準に発動します。コンテキストウィンドウの半分を超える `max_output` は、組み込みの値でも、プロバイダーの一覧の値でも、プロバイダーと一緒に宣言した値でも半分まで下げられ、残りは会話に使われます。`models` で設定した値はそのまま使われます。

プロバイダーのモデル一覧がモデルに `max_context_window` を示す場合 (ChatGPT の一覧は示します)、それを超えて設定した `context_window` はその値まで下げられます。これは一覧上のすべてのモデルに当てはまり、mare に組み込みエントリのないモデル (お使いの mare より後に公開されたモデルなど) も含みます。そのモデルの `models` のエントリは設定したフィールドだけを上書きし、残りは一覧の値のままです。そのようなモデルが一覧から消えるか、ログアウトすると、上記の情報のないモデル向けの既定値に戻ります。

## カスタムプロバイダーを追加する

mare の組み込みワイヤープロトコルのいずれかに対応するサーバーは、`mare.provider` で追加できます。組み込みでない名前と `base_url` を指定すると、新しいプロバイダーが定義されます。同じサービスの 2 つのアカウントは、2 つの名前になります。

プロトコルは `wire_api` で指定します (既定は `"chat"`):

| `wire_api` | ワイヤー名 (`wire`) | リクエストエンドポイント | ネイティブ認証ヘッダー |
| --- | --- | --- | --- |
| `"chat"` (既定) | `openai-chat` | `<base_url>/chat/completions` | `Authorization: Bearer <key>` |
| `"responses"` | `openai-responses` | `<base_url>/responses` | `Authorization: Bearer <key>` |
| `"anthropic"` | `anthropic-messages` | `<base_url>/v1/messages` (`base_url` がすでに `/v1` で終わる場合は `<base_url>/messages`) | `x-api-key: <key>` + `anthropic-version` |
| `"google"` | `google-generate` | `<base_url>/models/<model>:streamGenerateContent?alt=sse` | `x-goog-api-key: <key>` |

例 — OpenAI Chat Completions エンドポイント (既定の `wire_api = "chat"`):

```lua
mare.provider("lab", {
  base_url = "http://10.0.0.5:8080/v1",
  api_key = "LAB_API_KEY",            -- 環境変数名、{ cmd = {...} } ヘルパー、またはリテラル
  default_model = "qwen3",
  default_context = 131072,
  models = {
    { model_id = "qwen3", context_window = 131072, max_output = 8192, reasoning = true, efforts = { "low", "medium", "high" } },
  },
})
```

例 — Anthropic Messages エンドポイント (`wire_api = "anthropic"`):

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

例 — RFC 8628 デバイスコード OAuth に対応したゲートウェイ:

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

4 つのワイヤー共通の主なフィールド: 認証のないサーバー向けの `no_key = true`、サブスクリプション制コーディングプラン向けの `plan = true` (レスポンスに `subscription = true` を付け、`/usage`・ヘッドレス費用・`usage/changed` に `subscription, not billed` を表示)、RFC 8628 デバイスコードログイン向けの `oauth` (オーバーレイで `false` を指定すると無効)、モデル一覧取得 (`GET /models` や `GET /v1/models`) を無効化する `list_models = false`、`api_key`、`api_key_env`、`default_model`、`default_context`、`default_max_output`、`default_reasoning`、`key_prefixes`、`models_dev` (models.dev のプロバイダー ID、または補完を無効化する `false`)、`headers`、`query_params`、`retries`、`stream_idle_timeout_ms`、`connect_timeout_ms`、`drop_fields`、`transport`、`proxy`。`anthropic` (`anthropic-messages`) エンドポイントでは、プロバイダー単位の `auth` (`"x-api-key"` または `"bearer"`)、`replay_unsigned_reasoning`、`fine_grained_tool_streaming`、`reasoning_budgets`、`reasoning_display`、`supports_long_cache_retention`、および明示的に有効化する `tool_update = "addition_only"` (カスタムエンドポイントでは既定で無効) も利用できます。WebSocket (`transport = "websocket"`) を使う `responses` (`openai-responses`) エンドポイントでは、`incremental = true` にすると、前回のリクエストに追記するだけのリクエストは新しい項目だけを `previous_response_id` 付きで送ります (既定は無効。サーバー側の対応が必要で、HTTP では常に完全な入力を送ります)。`providers.openai` ではこのフィールドが `provider-openai` のオプション `incremental` より優先されます。このオプションが既定で有効になるのは `api.openai.com` と `chatgpt.com` だけです。`chat` (`openai-chat`) エンドポイントではさらに、`dialect` (`"deepseek"`、`"openrouter"`、`"kimi"`、`"cerebras"`、`"zai"`、`"together"`、`"qwen"` など)、`effort_param` (`"reasoning_effort"` または `"openrouter"`)、`reasoning_format`、`max_tokens_key` (`"max_tokens"` または `"max_completion_tokens"`、既定は `"max_tokens"`)、`cache_control_format`、`needs_reasoning_placeholder`、およびモデル単位の `structured_output` (`false` の場合は `output_schema` リクエストを `json_schema` から `{ type = "json_object" }` へフォールバックして調整履歴に記録) によりプロバイダー名に依存せずプロトコル固有の挙動を指定できます。より具体的なフィールドが `dialect` に優先し、その次にホストやモデル ID からの自動判定が適用されます。

新しいプロバイダーでも組み込みプロバイダーへのオーバーレイでも、`mare.provider` の `headers` と `query_params` の各値は `api_key` と同じく環境変数やコマンドを指定でき、リクエストのたび (モデル一覧の取得を含む) に解決されます。大文字・数字・`_` だけからなり英字で始まる文字列 (`"MY_TENANT"` など) は環境変数名として読み取られ、その変数が未設定または空のときはそのヘッダーやパラメーターを送りません。`{ env = "NAME" }` は変数を明示的に読み取り、未設定のときは送りません。`{ cmd = { ... }, refresh_interval_ms = n }` はコマンドの出力の前後の空白を除いて送り、コマンドが失敗したか何も出力しなかったときは送りません。それ以外の文字列はそのまま送ります。

### オーバーレイと地域エンドポイント

既存の組み込み名に対して `mare.provider` を呼ぶと、プリセットの上にフィールド単位で重ね書きされます (`models` を指定するとシード一覧全体を置き換えます。データエントリで `wire` や `wire_api` を変更すると指定したワイヤーへ移動します。コード実装プロバイダーへの `wire`/`wire_api` は無視され `mare doctor` に警告が出ます)。組み込みプリセットは既定で国際エンドポイントを指します。中国本土エンドポイントや社内ゲートウェイへ向ける場合は、方言や環境変数を保ったまま `base_url` だけを上書きします。

```lua
mare.provider("kimi", { base_url = "https://api.moonshot.cn/v1" })
mare.provider("anthropic", { base_url = "https://gateway.example.com", headers = { ["x-team"] = "infra" } })
```

### カスタムエンドポイントとプロバイダープラグイン

既存のワイヤーと互換性のあるサービスは `mare.provider` で設定できます。独自の認証、署名、またはリクエスト形式が必要な場合は、プロバイダープラグインを作成してください。

## `state.json` に保存される実行時の選択

セッション内でモデルや effort を選ぶと、mare は `init.lua` を編集せずに `~/.local/state/mare/state.json` に保存します。このファイルには、`model`、`recent_models`、`model_params` (モデルごとに記憶された effort と速度) のほか、ステータスラインのセグメントなどの選択が入ります。次回の実行はそれらから始まります。ただし、`init.lua`、環境変数、フラグが同じ項目を設定している場合を除きます。無視するには、キーを削除するか、`--clean` で実行します。`/config` は各オプションの値と、その由来を表示します。
