# RPC

`mare --rpc` は、mare を stdin と stdout 上の JSON-RPC 2.0 サーバーとして実行します。プロセスを起動して行を読める任意のプログラムから、セッションの操作、ツールとフックの登録、承認への応答ができます。このページでは、トランスポート、ハンドシェイク、メソッドのグループ、mare が送り返すコールバック、ピアソケットを扱います。

## サーバーを起動する

```sh
mare --rpc --no-session
```

`--mode rpc` も同じものです。すべてのメッセージは、1 行に 1 つの JSON オブジェクトです。stdout にはプロトコルメッセージだけが流れ、ログはログファイルに出力されます ([ファイル](../reference/files.md) を参照)。このプロセスは、stdin と stdout 上で 1 つのホストにサービスを提供します。ポートも認証もありません。パイプを保持しているのは親プロセスだけだからです。

stdin を閉じる (または読み取りエラーが起きる) と、セッションが終了し、アクティブなターンが取り消され、終了コード 0 で終了します。1 回限りのプロンプトには、代わりにヘッドレスモードを使ってください ([ヘッドレスモード](../use/headless.md) を参照)。

プロトコルの JSON Schema は、次のコマンドで出力できます。

```sh
mare rpc schema > mare-rpc.schema.json
```

出力はカタログであり、メッセージ全体の単一のスキーマではありません。最上位のキーは `envelope`、`methods`、`callbacks`、`notifications`、`clientNotifications`、`errors`、`headless` と、`protocolVersion` です。エントリ同士は `$ref` で参照し合うため、完全なカタログに対して解決してください。プロトコル全体のワイヤーフィールド名は `snake_case` に統一されています（`protocol_version`、`callback_timeout_ms`、`turn_id`、`session_id`、`registration_id`、イベント、コントラクトサービスメソッド）。

## 最小のクライアント

この Python クライアントは、mare を起動し、ハンドシェイクを行い、プロンプトを 1 つ送って、回答を待ちます。標準ライブラリだけを使います。

```python
import json
import subprocess

proc = subprocess.Popen(
    ["mare", "--rpc", "--no-session"],
    stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, bufsize=1,
)
next_id = 0


def send(msg):
    msg["jsonrpc"] = "2.0"
    proc.stdin.write(json.dumps(msg) + "\n")
    proc.stdin.flush()


def handle(msg):
    """Notifications and callbacks that arrive while we wait for a response."""
    method = msg["method"]
    if method == "event":
        print("event", msg["params"]["type"])
    elif method == "approval.request":
        send({"id": msg["id"], "result": {"decision": "deny"}})
    elif "id" in msg:  # a callback we did not declare support for
        send({"id": msg["id"], "error": {"code": -32601, "message": "not supported"}})


def call(method, params=None):
    global next_id
    next_id += 1
    rid = next_id
    send({"id": rid, "method": method, "params": params or {}})
    for line in proc.stdout:
        msg = json.loads(line)
        if "method" in msg:
            handle(msg)
        elif msg.get("id") == rid:
            if "error" in msg:
                raise RuntimeError(msg["error"])
            return msg["result"]
    raise RuntimeError("mare closed stdout")


call("initialize", {
    "protocol_version": "3.0",
    "client": {"name": "demo", "version": "0.1"},
    "capabilities": {"approvals": True},
})
result = call("prompt", {"text": "Summarize this repository", "wait": True})
print(result["result"]["text"])
call("shutdown")
proc.wait()
```

mare からのリクエスト (コールバック) には `id` と `method` があり、クライアントはそのすべてに応答する必要があります。通知には `method` があり、`id` はありません。上記のループは、自分への応答を待つ間に、その両方を処理します。

## ハンドシェイク

`initialize` は最初のリクエストであり、接続につき 1 回だけ実行できます。接続で `initialize` が成功するまで、`shutdown` を除く他のリクエストは `-32600` で失敗します。後続の能力変更には `connection.set_capabilities` を使ってください。

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{
  "protocol_version":"3.0",
  "client":{"name":"my-host","version":"1.0"},
  "capabilities":{"callbacks":true,"ui":true,"approvals":true,"elicitation":false},
  "callback_timeout_ms":30000,
  "approval_timeout_ms":120000}}
```

| パラメーター | 意味 |
|---|---|
| `protocol_version` | 必須の `major.minor`。欠落、null、文字列以外、不正な値、異なるメジャーバージョンは `invalid_arguments` / `unsupported_version` で失敗します（修正して再試行できます）。 |
| `client` | `{name, version?}`。情報提供用。 |
| `capabilities` | 応答できるコールバック: `callbacks`（ツール、フック、サービス、プロバイダー、Web、レンダラー向けの統一 `callback.call`）、`ui`、`approvals`、`elicitation`。すべて既定は `false` です。mare は、宣言していないコールバックを送りません。 |
| `callback_timeout_ms` | 通常のコールバックの期限（ミリ秒）。既定は 30000、`1..=3600000` にクランプ。 |
| `approval_timeout_ms` | 人による承認の期限。指定しない場合、承認は期限なしで待ちます。 |

結果には、`protocol_version`、`server` (`{name, version}`)、`capabilities`、および起動時にセッションが開かれた場合は `session_id`、`session_epoch`、`session` が含まれます。

| フィールド | 意味 |
|---|---|
| `methods` | この接続が呼び出せる、ホストから mare へのメソッド。 |
| `callbacks` | 宣言した機能のうち有効なもの。ピア接続では、`ui`、`approvals`、`elicitation` は `false` です。 |
| `session_id` | 起動時に開かれたセッション ID（任意）。セッションスコープのメソッドにはこの値を `session_id` として渡します。 |

マイナーバージョンでは、任意のフィールド、メソッド、イベントが追加されます。何かを削除または名前変更する場合は、メジャーバージョンが上がります。`3.0` に `2.x` 互換レイヤーはありません（[2.x → 3.0 移行ガイド](#2x--30-移行ガイド) を参照）。

## ホストから mare へのメソッド

| グループ | メソッド |
|---|---|
| セッション | `session.create`、`session.load` `{session_id}`、`session.get` `{session_id}`、`session.fork` `{session_id, before_item_id?}`、`session.list`、`session.list_items` `{session_id}`、`session.add_record`、`session.list_records`、`session.archive`、`session.unarchive`、`session.delete`、`session.rewind`、`session.search`、`session.snapshot`、`session.close` |
| プロンプト | `agent.prompt` `{session_id, input}`、`agent.wait` `{session_id, turn_id?}`、`agent.steer` `{session_id, input}`、`agent.cancel` `{session_id}`、`agent.continue` `{session_id}`、`agent.get` `{session_id}`、`agent.list_messages` `{session_id}`、`agent.list_queue` / `agent.update_queued` / `agent.delete_queued`、`compact.run` `{session_id, instructions?}` |
| 状態 | `state.get`、`state.snapshot`、`state.compare_exchange`、`status.get`、`models.list`、`flags.list`、`flags.get`、`workspace.get` `{cwd}`、`workspace.set_trust` `{cwd, trusted, save?}`、`commands.run` `{line}` |
| オプション | `options.get` `{keys?, describe?}`、`options.set` `{values}`、`config.describe` `{keys?}` |
| 拡張 | `events.list`、`events.subscribe` `{session_id?, session_epoch?, last_seq?, include?, exclude?}`、`baseline.read`、`tools.register` `{tools, scope?, session_id?}`、`hooks.subscribe` `{event, callbacks: ["handle"], ...}`、`providers.register` |
| サービス | `services.list`、`services.register`、`registrations.release` `{registration_id}`。コントラクトのリモートメソッドはすべて直接 `service.method` として提供（`theme.*`、`llm.*`、`usage.get`、`web.*`、`ui.*`。`mare rpc schema` を参照） |
| 出力の復元 | `spill.list_backends`、`spill.save`、`spill.read`、`spill.delete` |
| ライフサイクル | `initialize`、`shutdown` |
| ピア | `peer.info`、`peer.message` ([ピアソケット](#ピアソケット) を参照) |

### プロンプト

`prompt` は `{session_id?, text, attachments?, content?, wait?, requestId?, outputSchema?}` を受け取り、`{started, queued, turnId?, result?}` を返します。

- `wait` がない場合、レスポンスはすぐに返り、進捗は `event` 通知で追います。`wait: true` の場合は、ターンの後にレスポンスが届き、`result` に `{text, messages, usage, structured?, error?}` が入ります。
- エージェントがビジーの場合、プロンプトはフォローアップとしてキューに入ります。`queued: true` で、`turnId` はありません。
- `attachments` の項目は `{kind?, path?, data?, mime?, url?, name?}` で、`kind` は `file`、`image`、`video`、`audio` のいずれかです。動画または音声の入力は `unsupported` で失敗します。
- `requestId` は、セッションごとに呼び出しを冪等にします。同じ内容で繰り返すと、最初の `turnId` が `duplicate: true` とともに返り、ターンは開始されません。同じ ID で内容が異なると、`request_id_conflict` で失敗します。空の ID や 1024 UTF-8 バイトを超える ID は、何も実行される前に `-32602` で拒否されます。

`steer` は、実行中のターンにテキストを注入します。`follow_up` は、ターンの後に実行されるようテキストをキューに入れます。`abort` はターンを中断し、保留中の `callback.call` をすべて取り消します。

### オプション

`options.get` は、`/config` と同様に、機密の値 (認証情報、プロバイダーのキーとヘッダー) を伏せます。`describe: true` を指定すると、キーごとに `{effective, default?, source?, description?, type?, deprecated?, sensitive, redacted}` を返します。`options.set {values: {model: "...", effort: "..."}}` は、`mare.o.<name>` を設定することの RPC 版です。[オプション](../configure/options.md) を参照してください。

### ホストツール

```json
{"jsonrpc":"2.0","id":2,"method":"tools.register","params":{"tools":[
  {"name":"lookup","description":"Look up a ticket","readonly":true,
   "parameters":{"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}}]}}
```

登録したツールは組み込みのツールと並び、`{ids}` を返します。`capabilities.callbacks: true` が必要で、mare は `callback.call`（`callback: "execute"`、`arguments: {name, call_id, arguments, idempotency_key?, cwd?}`）を呼び出して `{content, is_error?, terminate?}` を期待します。実行中の途中経過は、保留中 `callback.call` の JSON-RPC リクエスト `id` を使って `callback.update {id, partial}` 通知で送ります。解除には `registrations.release {registration_id}`（戻り値 `{}`）を使い、接続が切断された際も登録は削除されます。

### フック

`hooks.subscribe {event, prepend?, timeout_ms?, scope?, session_id?, callbacks: ["handle"]}` の購読には `capabilities.callbacks: true` が必要で、`{registration_id}` を返します（`registrations.release` で解除します）。`prepend: true` は先に登録されたリスナーより前に置きます。`agent/queue` と `status/changed` は `emit`、`request/prepare` は `serial`、`request/build`、`tool/result`、`tool/rewrite` は `waterfall` です。`request/ready`、`tool/before`、`tool/approval`、`net/approval` などの判断点は `policy` です。すべてのモードが `callback.call`（`callback: "handle"`、`arguments: {event, mode, args}`）で配送されます。

## mare からのコールバック

mare はこれらをリクエストとして送ります。それぞれに、結果またはエラーで応答してください。

| コールバック | パラメーター | 結果 |
|---|---|---|
| `callback.call` | `{registration_id, callback, session_id?, turn_id?, call_id?, caller_id?, arguments}` | 登録時に宣言された戻り値（ツールは `{content, is_error?, terminate?}` — バッチのすべてが `terminate: true` なら `agent/turn-stopping` が続行しない限り停止、フックは `null`・`{"next":true}`・`{"value":...}`、サービス/プロバイダー/Web/レンダラーは宣言済み JSON 結果） |
| `approval.request` | `{kind: "tool"\|"network", approval_id?, call_id?, tool?, arguments, command?, diff?, host?, cwd, reason?, side_effect?, unconfined, proposed_amendment?, requested_permissions?, scope?}` | `{decision, permissions?, scope?, amendment?, reason?}` |
| `mcp.elicitation` | `{server, request_id?, mode?, message, requested_schema?, url?, elicitation_id?, _meta?}` | `{action, content?}` |
| `ui.select` | `{title, body?, items: [{label, detail?}], selected?}` | `{index}` (`null` = 取り消し) |
| `ui.input` | `{title, placeholder?, secret?}` | `{text}` (`null` = 取り消し) |
| `ui.confirm` | `{prompt, default?}` | `{confirmed}` |
| `ui.editor` | `{title, prefill}` | `{text}` (`null` = 取り消し) |
| `ui.questions` | `{questions}` | `{answers}` |

長時間実行される `callback.call`（ホストツールや登録プロバイダーのストリームなど）では、クライアントから mare へ `callback.update` 通知 `{id, partial}` を送ります。`id` は実行中の `callback.call` リクエスト `id`、`partial` は JSON 値（ツールでは `{"output": "..."}` のようなオブジェクト）です。

### 承認

`approval.request` は、`capabilities.approvals` を宣言したプライマリ接続にのみ送られます。`decision` の値は次のとおりです。

| 判断 | 効果 |
|---|---|
| `allow` | 1 回だけ実行します。 |
| `allow_session` | 実行します。permissions プラグインがこの許可をセッションの間記憶します。 |
| `allow_amend` | 実行し、`amendment` を permissions プラグインに渡して、ルールとして永続化させます。 |
| `deny` | 拒否します。 |
| `abort` | 拒否して、現在のターンを終了します。 |

応答がない、応答が不正、タイムアウト、切断はいずれも `deny` として扱われます。mare が知らない判断の値は拒否され、`deny` として扱われます。ネットワークアクセスには明示的な肯定の回答が必要で、棄権したリスナーは許可を与えません。

### フックの応答

`waterfall` では、続行に `{"next":true}`、値を書き換えて次のリスナーに渡す場合は `{"next":true,"value":...}`、短絡に `{"value":...}` を返します。`{}` は `invalid_result` です。`tool/rewrite` の `value` は `arguments` を含む呼び出しオブジェクトです。例: `{"value":{"id":"call-1","name":"tool","arguments":{"key":"new"}}}`。`policy` 判断は `{"value":{"decision":"allow"}}` のように返します（`ask`、`deny` や任意の投票フィールドも可）。`value` がない場合は棄権、未知の判断やフィールド、不正な応答、タイムアウト、切断、`capabilities.callbacks` の撤回は deny です。最初の deny でディスパッチが停止します。

### 取り消しとタイムアウト

mare はコールバックがもうアクティブでなくなると、 `$/cancelRequest {id}` を送ります。その UI を閉じ、以降の応答は無視してください。通常のコールバックは `callback_timeout_ms` 後にタイムアウトします。タイムアウトまたは切断時の結果は次のとおりです。

| コールバックの種類 | 結果 |
|---|---|
| ホストツール | ツールエラー。 |
| ポリシーフックと `approval.request` | `deny`。 |
| `serial` と `waterfall` のフック | エラーはディスパッチに伝播します。 |
| UI 呼び出し | 取り消し。 |

## 通知

| 通知 | パラメーター | 備考 |
|---|---|---|
| `event` | `{type, data, session_id?, session_epoch?, seq, turn_id?}` | `turn_id` は `prompt` の結果と一致します。`seq` は `(session_id, session_epoch)` ごとに連続増加します。 |
| `snapshot` | `{session_id?, session_epoch, seq, baseline_id, retained, parts}` | `mode = "baseline"` の `events.subscribe` 応答直後、またはカーソル追い出し時の `lagged` 直後に送られます。 |
| `lagged` | `{from_seq, to_seq}` | 新しい `snapshot` を再作成する前の追い出し範囲。 |
| `dropped` | `{count}` | ストリームから省略された未保持 `lossy` または拒否イベントの件数。 |
| `status/changed` | `{state, message, session, cwd, model, pid, seq}` | `state` は `idle`、`working`、`blocked` のいずれか。`events.subscribe` にかかわらずすべての接続に送られ、`events.subscribe` で購読することもできます。最後に見たものより小さい `seq` は無視してください。 |
| `ui.notify` | `{text, ...}` | ユーザー向けのメッセージ。 |
| `stream.failed` | `{error}` | イベントストリームが不完全で、接続は閉じられます。 |
| `$/cancelRequest` | `{id}` | コールバックが取り消されました。 |
| `peer.message_status` | 後述 | ピアソケットのみ。 |

既定では、`event` は `mare --json` と同じ公開イベントを運びます ([JSON イベントストリーム](json-stream.md) を参照)。`public_events` オプションは、両方にプラグインのイベント名を追加します。`events.subscribe {include: [...]}` は、名前または `prefix*` で、さらに多くの JSON カーネルイベントを購読します。プロセスローカルのイベントとプロバイダー固有のイベントが配信されることはありません。

### 再開とベースライン

`events.subscribe` が `mode = "baseline"` を返したとき（または `lagged` に続いて新しい `snapshot` が `seq = S` で届いたとき）、次の順で状態を復元します。

1. ベースラインのページ取得中に届く **S 以降のイベント（`seq >= S + 1`）をバッファリング**します。
2. `snapshot.parts`（`"entries"`、`"active_items"`）の各パートを、`next_cursor` が返らなくなるまで `baseline.read { baseline_id, part, cursor? }` でページ取得します。60 秒アイドル、エポック変更、再購読、完了後などで `{ status = "stale" }` が返った場合は、再購読して新しいベースラインを取得します。
3. ベースラインを読み終えてから **バッファリングしたイベントを順番に適用**し、`item/delta.offset`（各コンテンツブロックの `offset`）がローカル長と一致することを検証します。一致しない場合は `last_seq` なしで `events.subscribe` を呼び直して再構築してください。

## エラー

すべてのエラーは `error.data.code` を持ちます。これは Lua のエラー値と共通の語彙の名前で、`error.data.data` にそのコードの追加データが入ります。数値は分類だけです。JSON-RPC 標準の 5 つ、取消の `-32800`、それ以外はすべて `-32000` です。サービス独自のコードは `<サービス>.<名前>` で、サービスの契約が宣言し `services.list` に表示されます。宣言されていない、またはエンコードできないエラーは `internal` で、メッセージには長さの上限があります。全一覧は [RPC リファレンス](../reference/rpc.md) にあります。

| `data.code` | 数値 | 意味 |
|---|---|---|
| `parse_error` | `-32700` | パースエラー。 |
| `invalid_request` | `-32600` | 不正なリクエスト。`initialize` 前の呼び出し、実行中 id の重複、サイズ上限を超える行も含みます。 |
| `method_not_found` | `-32601` | 不明なメソッド、または peer ソケットで許可されていないメソッド。 |
| `invalid_arguments` | `-32602` | 不正なパラメーター。 |
| `internal` | `-32603` | 内部エラー。メッセージには上限があり、元のエラー値は含みません。 |
| `cancelled` | `-32800` | 取消 (`$/cancelRequest`、所有者の解放、終了)。 |
| `overloaded` | `-32000` | 実行中のリクエストが 256 を超えた。 |
| `busy` | `-32000` | 接続ごとの上限、または peer の受信キューが満杯。 |
| `unsupported_version` | `-32000` | 非対応のプロトコルバージョン。 |
| `request_id_conflict` | `-32000` | `prompt` の `request_id` が異なる内容で再利用された。 |
| `unsupported` | `-32000` | 非対応の機能またはメディア入力。`data.data.capability` が対象を示します。 |
| `timed_out`、`disconnected`、`denied` | `-32000` | サービス呼び出しのタイムアウト、コールバックの切断、この接続には許可されない。構造化コードのないリモート実装のエラーは `internal` です。 |

## 制限

- リクエストの行は 64 MiB までです。それより長い行はスキップされ、`-32600` で応答されます。
- 接続ごとに、選択されたイベントは最大 4096 件、シリアライズされたイベントレコードは最大 64 MiB まで受け入れられ、出力キューは最大 4096 行と 64 MiB を保持します。予算を超えたレコードや行は、その接続を失敗させます。
- 選択されたイベントは、受け入れられた時点で確定します。`events.subscribe` の変更は、以降のイベントに適用されます。
- レスポンスは、すでに受け入れられたイベントの後にキューイングされます。
- イベントをエンコードまたは配信できない場合、出力がまだ書き込み可能であれば、mare は `stream.failed` を送ります。書き込めない場合は、EOF または途中で切れた行が合図になります。
- stdout の失敗やクローズは、アクティブなターンを取り消します。ピアの失敗は、共有しているセッションを取り消しません。

## ピアソケット

送信用のピアクライアントは Lua の `mare.peers` から作成します（`peers` プラグイン契約が所有し、アイドル待機には `status/changed` を使用します）。各メッセージの `from.session_id` には送信時のセッション ID が入ります。

対話型セッションは `<state>/peers/<pid>.sock` でもリッスンします。`--rpc` またはヘッドレスの実行も、`--peer` を付けて起動するとリッスンします。同じユーザーの他のプログラムが、これを通じて通信できます。ソケットは、このプロトコルの最小権限のサブセットを扱います。

- ソケットは、モード 0700 のディレクトリ内のモード 0600 のファイルです。mare は接続してきたプロセスのユーザー ID を確認し、他のユーザーを切断します。Windows では、トランスポートは現在のユーザーが所有する名前付きパイプで、ランダムな名前がソケットのパスにあるエンドポイントファイルに書かれます。
- ピアが呼び出せるのは、`initialize`、`peer.info`、`status.get`、`peer.message`、`events.subscribe`（`status/changed` 明示指定のみ）、`shutdown` (その接続だけを終了) です。それ以外は `-32601`（またはより広い `events.subscribe` フィルタでは `denied`）で失敗します。
- 許可を広げるには、`peer` オプションに、メソッド名または `prefix*` のエントリと、イベントストリーム用の `"events"` を列挙します。

```lua
mare.setup {
  peer = { name = "main", allow = { "prompt", "tools.register", "events" } },
}
```

`options.set` を許可された peer は、`llm.set_model` / `llm.set_effort` も許可されている場合に限り `model` と `effort` を変更できます。その他のオプションは、定義が peer への付与を宣言している場合（`peer = true`、現在は `reduce_motion`）だけ変更でき、それ以外は owner だけが変更できます。

`peer = false` でソケットを無効にします。ピアが UI や承認を乗っ取ることはありません。ピアソケットのリクエスト行は 1 MiB までに制限され、ユーザーの応答を待てる受信メッセージは同時に 32 件までです。

| メソッド | パラメーター | 結果 |
|---|---|---|
| `peer.info` | `{}` | `{name, pid, cwd, version, allowed}` |
| `status.get` | `{}` | 統合された状態。`status/changed` と同じ形。 |
| `peer.message` | `{from: {name?, pid?, cwd?, session_id?}, text, queue_only?, policy?}` | `{id, status}` |

送信者が `from` と `policy` で自分について述べた内容は、受信側のユーザーに表示されるだけで、何の権限も与えません。`text` が空の場合は `-32602` で失敗します。メッセージは、受信側のユーザーが受け入れるか拒否するまで保留され、その結果は `delivered` または `rejected` を持つ `peer.message_status {id, status}` 通知として届きます。配信されたメッセージは、他のセッションからのものであることを示すデータ境界の中で、フォローアップとしてエージェントに届きます。

### シェルからメッセージを送る

```sh
mare peer send --to main "tests are green on the integration branch"
printf 'see the diff in /tmp/x.patch' | mare peer send --to main
```

`--to` には、ソケットのパスまたは登録されたセッション名を指定します。省略すると、mare は `$MARE_PEER_SOCKET` を使います。これは、mare のセッションが起動したツールとフックが継承します。コマンドは結果のステータス (`held`、`delivered`、`handled`) を出力し、受信側がメッセージを受け入れた場合は 0 で終了します。テキストは引数から、引数がない場合は stdin から取得されます。

## 2.x → 3.0 移行ガイド

プロトコル `3.0` は破壊的変更であり、`2.x` 互換レイヤーはありません。

| 項目 | 3.0 で廃止 | 3.0 の新しい形 |
|---|---|---|
| ハンドシェイク | `"protocolVersion": "2.x"`、`capabilities.{tools, hooks, services}` | `"protocol_version": "3.0"`、`capabilities.callbacks: true`（登録コールバックを一括有効化）、`connection.set_capabilities`。`initialize` は起動時セッションを `session` と `session_epoch` に返します。 |
| 逆方向コールバック | `tool.call`、`hook.call`、`hook.notify`、`hooks.next`、`service.call`、`provider.stream`、`web.call`、`message.validate`、`message.render`、`entry.render`、`markdown.transform_call` | `callback.call {registration_id, callback, session_id?, turn_id?, call_id?, caller_id?, arguments}` に統一 |
| ストリーム途中経過 | `tool.update`、`provider.stream_delta` | 実行中 `callback.call` の `id` を指定するクライアント通知 `callback.update {id, partial}` |
| 登録解除 | `tools.unregister`、`hooks.unregister`、`services.unregister`、`events.unsubscribe`、`fs.unwatch` 等と `{removed}` 戻り値 | `registrations.release {registration_id}` に統一（戻り値 `{}`、`EmptyResult`） |
| サービス呼び出し | `services.call {service, method, arguments}` | すべてのリモートコントラクトメソッドを直接 `service.method` として呼び出す |
| セッションとアドレッシング | `session.new`、`session.resume`、`session.entries`、`session.messages`、`session.record`、`session.records`、`generation` | `session.create`、`session.load`、`session.list_items`、`agent.list_messages`、`session.add_record`、`session.list_records`。`session_id` を明示し、再同期には `session_epoch` + `seq` を使用 |
| イベント語彙 | `agent/start`、`agent/end`、`agent/turn-*`、`agent/message*`、`agent/tool-*`、`agent/stream`、`agent/error`、`llm/retry`、`session/entry`、`session/start`、`pkg/done` | `turn/started`、`turn/completed`、`step/*`、`item/{started,delta,completed}`、`queue/changed`、`subagent/*`、`session/started`、`pkg/completed`。Lua リスナーは `(data, ev)` と `ev.next(...)` に統一 |
| ピア | `peer.client_*`、`peer.idle_*`、`peer.notify_when_idle` | `events.subscribe` 経由の `status/changed` と `status.get` |
