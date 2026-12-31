# ACP サーバー

`mare acp` は、mare を stdio 上の Agent Client Protocol サーバーとして実行します。ACP に対応したエディターから mare を起動し、パネル内で対話できます。このページでは、mare の登録方法、サーバーが実装している内容、プロトコル全体に対して実装されていない部分を説明します。

## エディターに mare を登録する

ACP クライアントはエージェントをサブプロセスとして起動し、その stdin と stdout 上で JSON-RPC をやり取りします。どのクライアントでも、必要なのは次の 2 つ、コマンドとその引数です。

```json
{
  "command": "mare",
  "args": ["acp"]
}
```

このブロックを書く場所はエディターによって異なります。カスタムまたは外部の ACP エージェントの設定を探し、コマンドに `mare`、引数に `acp` を入力してください。エディターが参照する `PATH` に `mare` が含まれていることを確認してください。含まれていない場合は、フルパスを指定します。

`mare acp` は stdin でプロトコルメッセージを待ち、最初のメッセージを受け取るまで何も出力しません。`mare acp --help` でオプションを確認できます。

## オプション

`mare acp` は、起動オプションの一部を受け付けます。`args` に追加してください。

| オプション | 効果 |
|---|---|
| `-m`、`--model <MODEL>` | モデル。例: `openai/gpt-6.1-terra`。 |
| `--agent <NAME>` | 初期セッションに指定の登録済みエージェント種別を使います。 |
| `-e`、`--effort <EFFORT>` | 推論の強度。 |
| `--tools <TOOLS>` | これらのツールだけを有効にします (カンマ区切り)。 |
| `--exclude-tools <TOOLS>` | これらのツールを除外します (繰り返し指定・カンマ区切り可、`*` 対応)。 |
| `--append-system-prompt <TEXT>` | システムプロンプトにテキストを追加します。 |
| `--name <NAME>` | セッションに名前を付けます。 |
| `--set <KEY=VALUE>` | 設定値を上書きします。例: `--set plugins.permissions.preset=read-only`。 |
| `--strict-config` | 設定に警告がある場合は起動を拒否します。 |
| `--trust`、`--no-trust` | 今回の実行に限りプロジェクトの信頼判断を上書きします (保存しません)。 |
| `--approve-mcps` | 確認なしでプロジェクトおよび `$MARE_MCP_CONFIG` の MCP サーバーを承認します。 |
| `--login` | ターミナルでプロバイダーのログインフローを実行して終了します (ACP クライアントのターミナルログイン用)。 |
| `--clean` | ユーザー設定とプロジェクト設定、ユーザープラグイン、パッケージを使いません。 |
| `--startuptime <FILE>` | 起動時間の計測結果をファイルに書き出します。 |
| `-C`、`--cwd <CWD>` | 既定の作業ディレクトリ。 |

たとえば、1 つのモデルに固定した読み取り専用のサーバーは次のとおりです。

```json
{ "command": "mare", "args": ["acp", "--model", "openai/gpt-6.1-terra", "--set", "plugins.permissions.preset=read-only"] }
```

セッションフラグ (`-c`、`-r`、`--no-session`) と `--permission` は `mare acp` のオプションではありません。`--set plugins.permissions.preset=...` は信頼済みフォルダーの初期モードを設定します。セッション中は、エディターのモードピッカーで切り替えてください ([権限モード](#権限モード) を参照)。

## 実装されている内容

サーバーは次のメッセージを実装しています。

| メッセージ | 種類 | 動作 |
|---|---|---|
| `initialize` | リクエスト | クライアントの要求バージョンとサーバーの `ProtocolVersion::LATEST` のうち低い方を返し、HTTP MCP、画像・音声・埋め込みコンテキストのプロンプト、`loadSession`、セッションの一覧・再開・終了・削除・フォークを宣言します。 |
| `authenticate` | リクエスト | クライアントがターミナル認証を宣言すると、`initialize` はターミナルログイン方式 (`mare-login`) を返します。`authenticate` 自体は常に空の成功応答を返します。 |
| `session/new` | リクエスト | クライアントが送った `cwd` で新しい mare セッションを開始し、その ID を返します。 |
| `session/load` | リクエスト | 保存済みの非アクティブなセッションを元の `cwd` で再開し、応答前に `session/update` で履歴を再生します（現在のブランチを、コンパクションより前の会話も含めて再生します）。 |
| `session/resume` | リクエスト | 保存済みの非アクティブなセッションを元の `cwd` で再開します。 |
| `session/fork` | リクエスト | このサーバーでアクティブなセッション、または保存済みの非アクティブなセッションの履歴から、元のセッションの `cwd` で新しいセッションを開始し、その ID を返します。元のセッションは変わりません。履歴は再生されません。履歴を見るには、フォークを終了してから `session/load` を呼び出します。このメソッドは ACP ではまだ不安定 (unstable) とされています。 |
| `session/list` | リクエスト | 保存済みの非アクティブなセッションを一覧表示します。`cwd` で絞り込むこともできます。 |
| `session/close` | リクエスト | アクティブなセッションを終了します。 |
| `session/delete` | リクエスト | `session/list` に出る保存済みの非アクティブなセッションを、その子エージェントセッションとともに完全に削除します。このサーバーでアクティブなセッションはビジーとして拒否されます。先に終了してください。 |
| `session/set_config_option` | リクエスト | セッションのモデル、推論の強度、または権限モードを変更します。 |
| `session/set_mode` | リクエスト | セッションの権限モードを変更します。`session/set_config_option` の `mode` と同じ操作です。 |
| `session/prompt` | リクエスト | 1 ターンを実行し、終了時に停止理由を返します。コンパクション中に送ったプロンプトは、コンパクション終了後に実行されます。 |
| `session/cancel` | 通知 | そのセッションで実行中のターンを中止します。 |
| `session/request_permission` | サーバーからのリクエスト | ツールまたはネットワーク操作の承認をクライアントに求めます。選択肢は `allow-once`、`reject-once` と、提示された場合の `allow-always` です。 |

`session/new` のたびに、指定された `cwd` に対して別個の mare ホストが作られるため、異なるフォルダーの複数のセッションを並行して実行できます。プロジェクトの信頼はセッションのワークスペースごとに判定されます。ACP は明示的な `--trust` と `--no-trust` を最優先で尊重し、指定がなければ `trust.json` の保存済み判断または `MARE_TRUST_DEFAULT` を使います ([権限](../use/permissions.md) を参照)。ACP は対話的に信頼を確認しません。フォルダーが信頼されるまで、そのプロジェクトのプラグイン、スキル、プロンプトは読み込まれません。そのフォルダーで `mare trust` を実行して記録するか、明示的に `--trust` / `--no-trust` を渡してください。

`session/new`、`session/load`、`session/resume`、または `session/fork` で指定された `mcpServers` は、HTTP(S) と stdio トランスポートを受け付けます。stdio のコマンドには絶対パスが必要です。SSE トランスポートには対応していません。mare 自身の MCP 設定については [MCP](../use/mcp.md) を参照してください。

### 権限モード

`session/new`、`session/load`、`session/resume`、`session/fork` は、[権限プリセット](../use/permissions.md)を ACP のセッションモード (`modes`) として、また `configOptions` の `mode` 項目として返します。`read-only`、`auto`、`full-access` に続いて、自分で追加したプリセットが並びます。エディターはこれらをモードピッカーに表示します。現在の状態がプリセットでないときは、それも `custom` または `off` として一覧に入ります。

- 信頼済みのフォルダーでは、モードを選ぶとすぐに切り替わります。選択そのものが確認とみなされるため、`full-access` でも mare が改めて確認することはありません。
- 信頼されていないフォルダーでは、`untrusted_preset` (既定は `read-only`) までのプリセットと現在のモードだけが提示され、それ以外のモードは拒否されます。残りを使えるようにするには、そのフォルダーで `mare trust` を実行してから、新しいセッションを開いてください。

TUI と同じく、切り替えるとそのセッションで与えた承認は消えます。すでに現在のモードを選んだ場合は何も変わりません。モードはセッションとともに保存されます。`/permission` と `/yolo` は ACP では使えません。

### エディターからログインする

クライアントが `clientCapabilities.auth.terminal` を宣言すると、`initialize` は `args: ["--login"]` のターミナル認証方式 (`mare-login`) を 1 つ返します。代わりに旧形式の `_meta["terminal-auth"]: true` を送った場合は、実行中の `mare` バイナリと `args: ["login"]` (および設定されていれば `env` に `MARE_HOME`) を指す `_meta["terminal-auth"]` も付けます。どちらも宣言しない場合、`authMethods` は空になりますが、`-32000` エラーには実行するコマンドが含まれます。

`mare acp --login` は `mare login` と同じログインフローを実行し、`mare login` の終了コードで終了します (stdout に ACP を出力することはありません)。既定モデルのプロバイダーがログイン対応ならそれを選び、そうでなければターミナルでピッカーを開きます。TTY がなく既定モデルもない場合は `2` で終了します。OAuth やデバイスコード対応のプロバイダーでは、ログイン完了時に `0` で終了します。

API キーのみを受け付けるプロバイダーでは、`mare login` はターミナルから入力されたキーを読み取りません。`-32000` のエラー文と `mare acp --login` (既定モデルがそのプロバイダーならピッカーを出さず `2` で終了) のどちらも、次の正確なコマンドを表示します。

```sh
printenv <VAR> | mare login <provider> --with-api-key
```

シェルでこのコマンドを実行するとキーが `auth.json` に保存され、実行中のエージェントサーバーは再起動なしで次の確認時に読み込みます。代わりに環境変数 `<VAR>` を設定する場合は、サーバーの環境が起動時に固定されているため、エージェントサーバーを再起動する必要があります。

### プロンプト

プロンプトでは、テキストブロック、埋め込みテキストリソース（空でない URI を保持）、リソースリンク、画像、音声ブロックを元の順序で受け付けます。音声と動画のブロック（最大 8 MiB）は ACP 側で宣言された種別とエンコード長の上限のみを確認し、共有の agent 受付処理で検証・正規化（base64・空チェック・MIME エイリアス・コンテナ署名）してからセッションの spill に保存します（生の base64 は JSONL に保存しません）。非対応の種別や不正なペイロードはターン開始前に Invalid params を返します。MIME タイプが `image/png`・`image/jpeg`・`image/gif`・`image/webp` の埋め込みバイナリ blob は画像として扱い、`audio/*`・`video/*` blob は同じメディア検証を行います。その他の埋め込みバイナリリソースは拒否されます。リソースリンクはテキストとして表され、隣接するテキストは空行で連結されます。

セッションの現在のモデルが画像入力を宣言していない場合、画像ブロックは不正なパラメーターとして拒否されます。モデルはセッションごとに選択され変更もでき、mare はセッションホストがまだ存在しない初期化時にモデルからこのフラグを決められないため、`initialize` では接続の画像対応を宣言し、画像を含むプロンプトごとに対応を確認します。

ターンは、次のいずれかの停止理由で終了します。

| 停止理由 | 条件 |
|---|---|
| `end_turn` | ターンが完了した。 |
| `cancelled` | `session/cancel` で中止された。 |
| `max_tokens` | 最後のアシスタントメッセージが、長さの制限で停止した。 |
| `max_turn_requests` | `agent.max_turns` に達した。 |
| `refusal` | プロバイダーが応答を拒否またはフィルターした。 |

プロバイダーのエラーと永続化の失敗は、成功した `end_turn` ではなく、JSON-RPC の内部エラーとして返されます。例外はプロバイダーの認証情報がないか拒否された場合で、理由を `error.data` に入れた `-32000`（Authentication required）が返されます。`session/prompt` のほか、セッションのモデルに認証情報がない場合、またはモデルが設定されておらずどのプロバイダーにもログインしていない場合は、`session/new`、`session/load`、`session/resume`、`session/fork` もこのエラーを返します。未知のセッション ID は JSON-RPC エラー `-32002`（Resource not found）になります。すでにこのサーバーでアクティブなセッション、または別の mare プロセスにロックされているセッションに対して `session/load`、`session/resume`、または `session/delete` を呼び出すと、JSON-RPC エラー `-32602`（`Invalid params`）とともに構造化された `error.data`（`{ "code": "session_busy", "reason": "already_loaded" | "locked", "busy": true, "sessionId": "<id>", "message": "<detail>" }`）が返されます。

### ストリーミング更新

ターンの実行中、mare は `session/update` 通知を送ります。

| ACP の更新 | 送信元 |
|---|---|
| `agent_message_chunk` | アシスタントのテキストのデルタ。 |
| `agent_thought_chunk` | 推論のデルタ。 |
| `tool_call` | ツール呼び出しの開始。`status` は `in_progress`、`title` はツール名とその `path` または `command` 引数、`rawInput` は引数です。 |
| `tool_call_update` | ツール呼び出しの完了。`status` は `completed` または `failed` で、内容はツールのテキストおよび画像出力です。 |
| `usage_update` | `last_context` と正の `context_window` を含む `usage/changed` を受けたときに、`used` と `size` を付けて送信します。 |
| `current_mode_update` | セッションの権限モードが変わったとき（エディターによる変更でもプラグインによる変更でも）に、`currentModeId` を付けて送信します。 |
| `config_option_update` | セッション中にモデル、推論強度、または権限モードが変更されたときに、更新後の `configOptions` を付けて送信します。 |
| `session_info_update` | セッションの名前が変わったとき（`/name` やタイトルプラグインなど）に、新しい `title` を付けて送信します。空の名前では `title: null` を送ります。 |

ツール呼び出しの `kind` はカーネルのツールメタデータから導出されます（`command_tool` が真なら `execute`、`side_effect` に応じて `read` / `edit`、それ以外や履歴再生でメタデータがない場合は `other`）。

## 制限事項

- **追加ディレクトリの検証。** `session/new` は `additionalDirectories`（`cwd` 外の実在する物理ディレクトリ、再開時に再検証）を受け付けます。`session/load` と `session/resume` は再検証を通った記録済みの `additionalDirectories` を受け付け、未記録または無効なディレクトリには `Invalid params` を返します。
- **任意のバイナリプロンプトは使えません。** メディア以外の埋め込みバイナリリソースは拒否されます（`image/png`・`image/jpeg`・`image/gif`・`image/webp` の blob は画像として受け付け、最大 8 MiB の `audio/*`・`video/*` ブロック/blob はアクティブなモデルと wire が対応している場合に受け付けます）。
- **クライアントのファイル操作やターミナルのメソッドはありません。** mare は自分でファイルを読み書きし、コマンドを実行します。エディターの `fs/*` や `terminal/*` メソッドは呼び出しません。

承認、ホストツール、完全なセッション API を備えたプログラムからの制御には、[RPC](rpc.md) インターフェースを使ってください。
