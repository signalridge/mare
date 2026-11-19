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

出力はカタログであり、メッセージ全体の単一のスキーマではありません。最上位のキーは `envelope`、`methods`、`callbacks`、`notifications`、`errors`、`headless` と、`protocolVersion` です。エントリ同士は `$ref` で参照し合うため、完全なカタログに対して解決してください。RPC のパラメーターと結果のフィールド名は camelCase です。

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
    "protocolVersion": "2.3",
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

`initialize` は最初のリクエストでなければなりません。接続で `initialize` が成功するまで、`shutdown` を除く他のリクエストは `-32600` で失敗します。

```json
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{
  "protocolVersion":"2.3",
  "client":{"name":"my-host","version":"1.0"},
  "capabilities":{"tools":true,"hooks":true,"ui":true,"approvals":true,"services":false},
  "callbackTimeoutMs":30000,
  "approvalTimeoutMs":120000}}
```

| パラメーター | 意味 |
|---|---|
| `protocolVersion` | `major.minor`。不正な値や異なるメジャーバージョンは `unsupported_version` で失敗します。省略すると、サーバーの現在のバージョンが選ばれます（[RPC リファレンス](../reference/rpc.md) を参照）。 |
| `client` | `{name, version?}`。情報提供用。 |
| `capabilities` | 応答できるコールバック: `tools`、`hooks`、`ui`、`approvals`、`services`。すべて既定は `false` です。mare は、宣言していないコールバックを送りません。 |
| `callbackTimeoutMs` | 通常のコールバックの期限（ミリ秒）。既定は 30000、`1..=3600000` にクランプ。 |
| `approvalTimeoutMs` | 人による承認の期限。指定しない場合、承認は期限なしで待ちます。 |

結果には、バージョン、`server` (`{name, version}`)、`capabilities` が含まれます。

| フィールド | 意味 |
|---|---|
| `methods` | この接続が呼び出せる、ホストから mare へのメソッド。 |
| `callbacks` | 宣言した機能のうち有効なもの。ピア接続では、`ui` と `approvals` は `false` です。 |

マイナーバージョンでは、任意のフィールド、メソッド、イベントが追加されます。何かを削除または名前変更する場合は、メジャーバージョンが上がります。

## ホストから mare へのメソッド

| グループ | メソッド |
|---|---|
| セッション | `session.new`、`session.resume` `{session}`、`session.fork` `{beforeEntry?}`、`session.list` `{all?}`、`session.messages`、`session.entries` |
| プロンプト | `prompt`、`steer` `{text}`、`follow_up` `{text}`、`abort`、`compact` `{instructions?}` |
| 状態 | `state.get`、`status.get`、`models.list`、`commands.run` `{line}` |
| オプション | `options.get` `{keys?, describe?}`、`options.set` `{values}`、`config.describe` `{keys?}` |
| 拡張 | `events.list`、`events.subscribe` `{include?, exclude?}`、`tools.register` `{tools}`、`hooks.subscribe` `{hooks}` |
| サービス | `services.list`、`services.call`、`services.register`、`services.unregister`、`registrations.release`。コントラクトのリモートメソッドはすべて `service.method` として提供（`theme.*`、`llm.*`、`usage.get`。`mare rpc schema` を参照） |
| 出力の復元 | `spill.list_backends`、`spill.save`、`spill.read`、`spill.remove` |
| ライフサイクル | `initialize`、`shutdown` |
| ピア | `peer.info`、`peer.message`、`peer.notify_when_idle` ([ピアソケット](#ピアソケット) を参照) |

### プロンプト

`prompt` は `{text, attachments?, content?, wait?, requestId?}` を受け取り、`{started, queued, turnId?, result?}` を返します。

- `wait` がない場合、レスポンスはすぐに返り、進捗は `event` 通知で追います。`wait: true` の場合は、ターンの後にレスポンスが届き、`result` に `{text, messages, usage, error?}` が入ります。
- エージェントがビジーの場合、プロンプトはフォローアップとしてキューに入ります。`queued: true` で、`turnId` はありません。
- `attachments` の項目は `{kind?, path?, data?, mime?, url?, name?}` で、`kind` は `file`、`image`、`video`、`audio` のいずれかです。動画または音声の入力は `unsupported` で失敗します。
- `requestId` は、セッションごとに呼び出しを冪等にします。同じ内容で繰り返すと、最初の `turnId` が `duplicate: true` とともに返り、ターンは開始されません。同じ ID で内容が異なると、`request_id_conflict` で失敗します。空の ID や 1024 UTF-8 バイトを超える ID は、何も実行される前に `-32602` で拒否されます。

`steer` は、実行中のターンにテキストを注入します。`follow_up` は、ターンの後に実行されるようテキストをキューに入れます。`abort` はターンを中断し、保留中の `tool.call` をすべて取り消します。

### オプション

`options.get` は、`/config` と同様に、機密の値 (認証情報、プロバイダーのキーとヘッダー) を伏せます。`describe: true` を指定すると、キーごとに `{effective, default?, source?, description?, type?, deprecated?, sensitive, redacted}` を返します。`options.set {values: {model: "...", effort: "..."}}` は、`mare.o.<name>` を設定することの RPC 版です。[オプション](../configure/options.md) を参照してください。

### ホストツール

```json
{"jsonrpc":"2.0","id":2,"method":"tools.register","params":{"tools":[
  {"name":"lookup","description":"Look up a ticket","readonly":true,
   "parameters":{"type":"object","properties":{"id":{"type":"string"}},"required":["id"]}}]}}
```

登録したツールは、組み込みのツールと並びます。`capabilities.tools: true` が必要で、mare は `tool.call` (後述) を呼び出して応答します。接続が登録したツールとフックは、切断時に削除されます。

### フック

`hooks.subscribe {event, priority?, prepend?, timeout_ms?, callbacks: ["handle"]}` の購読には `capabilities.callbacks: true` が必要で、`{registration_id}` を返します（`registrations.release` で解除します）。`prepend: true`（または `priority > 0`）は先に登録されたリスナーより前に置きます。`agent/queue` と `status/changed` は `emit`、`request/prepare` は `serial`、`request/build`、`tool/result`、`tool/rewrite` は `waterfall` です。`request/ready`、`tool/before`、`tool/approval`、`net/approval` などの判断点は `policy` です。すべてのモードが `callback.call`（`callback: "handle"`、`arguments: {event, mode, args}`）で配送されます。

## mare からのコールバック

mare はこれらをリクエストとして送ります。それぞれに、結果またはエラーで応答してください。

| コールバック | パラメーター | 結果 |
|---|---|---|
| `tool.call` | `{name, callId, arguments}` | `{content, isError?, terminate?}`。`content` は文字列、または `{type:"text", text}` と `{type:"image", data, mime}` のブロックのリストです。`content` がない、または不正な場合は、空の成功ではなくツールエラーになります。ツールバッチのすべての結果が `terminate: true` を設定した場合、モデルに再度問い合わせずに実行を停止します（`agent/turn-stopping` が最終決定します）。 |
| `approval.request` | `{kind: "tool"\|"network", callId?, tool?, arguments, command?, diff?, host?, cwd, reason?, sideEffect?, unconfined, proposedAmendment?}` | `{decision, amendment?, reason?}` |
| `callback.call` | `{registration_id, callback, session_id?, turn_id?, call_id?, arguments}` | 宣言された戻り値（`null`、`{"next":true}`、`{"value":...}`） |
| `ui.select` | `{title, body?, items: [{label, detail?}], selected?}` | `{index}` (`null` = 取り消し) |
| `ui.input` | `{title, placeholder?, secret?}` | `{text}` (`null` = 取り消し) |
| `ui.confirm` | `{prompt, default?}` | `{confirmed}` |
| `service.call` | `{registrationId, service, method, arguments, callerId?}` | 宣言された JSON の結果 |

長時間実行される `tool.call` では、`{callId, partial}` という `tool.update` 通知を送ります。`partial` は `{"output": "..."}` のようなオブジェクトです。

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

mare はコールバックがもうアクティブでなくなると、 `$/cancelRequest {id}` を送ります。その UI を閉じ、以降の応答は無視してください。通常のコールバックは `callbackTimeoutMs` 後にタイムアウトします。タイムアウトまたは切断時の結果は次のとおりです。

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
| `status/changed` | `{state, message, session, cwd, model, pid, seq}` | `state` は `idle`、`working`、`blocked` のいずれか。`events.subscribe` にかかわらず、すべての接続に送られます。最後に見たものより小さい `seq` は無視してください。 |
| `ui.notify` | `{text, ...}` | ユーザー向けのメッセージ。 |
| `stream.failed` | `{error}` | イベントストリームが不完全で、接続は閉じられます。 |
| `$/cancelRequest` | `{id}` | コールバックが取り消されました。 |
| `peer.idle`、`peer.message_status` | 後述 | ピアソケットのみ。 |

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
| `request_id_conflict` | `-32000` | `prompt` の `requestId` が異なる内容で再利用された。 |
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

`peer.client_connect` で開いた送信用クライアントは RPC 接続に属し、セッションを切り替えても開いたままです。`peer.client_close` で閉じるか、RPC 接続の切断時に自動的に閉じます。各メッセージの `from.sessionId` には送信時のセッション ID が入ります。

対話型セッションは `<state>/peers/<pid>.sock` でもリッスンします。`--rpc` またはヘッドレスの実行も、`--peer` を付けて起動するとリッスンします。同じユーザーの他のプログラムが、これを通じて通信できます。ソケットは、このプロトコルの最小権限のサブセットを扱います。

- ソケットは、モード 0700 のディレクトリ内のモード 0600 のファイルです。mare は接続してきたプロセスのユーザー ID を確認し、他のユーザーを切断します。Windows では、トランスポートは現在のユーザーが所有する名前付きパイプで、ランダムな名前がソケットのパスにあるエンドポイントファイルに書かれます。
- ピアが呼び出せるのは、`initialize`、`peer.info`、`status.get`、`peer.message`、`peer.notify_when_idle`、`shutdown` (その接続だけを終了) です。それ以外は `-32601` で失敗します。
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
| `peer.message` | `{from: {name?, pid?, cwd?, sessionId?}, text, notifyWhenIdle?, policy?}` | `{id, status}` |
| `peer.notify_when_idle` | `{}` | `{ok}`。その後、セッションが次にアイドルになるか終了したときに、`peer.idle {pid, name, state}` 通知が 1 回届きます。 |

送信者が `from` と `policy` で自分について述べた内容は、受信側のユーザーに表示されるだけで、何の権限も与えません。`text` が空の場合は `-32602` で失敗します。メッセージは、受信側のユーザーが受け入れるか拒否するまで保留され、その結果は `delivered` または `rejected` を持つ `peer.message_status {id, status}` 通知として届きます。配信されたメッセージは、他のセッションからのものであることを示すデータ境界の中で、フォローアップとしてエージェントに届きます。

### シェルからメッセージを送る

```sh
mare peer send --to main "tests are green on the integration branch"
printf 'see the diff in /tmp/x.patch' | mare peer send --to main
```

`--to` には、ソケットのパスまたは登録されたセッション名を指定します。省略すると、mare は `$MARE_PEER_SOCKET` を使います。これは、mare のセッションが起動したツールとフックが継承します。コマンドは結果のステータス (`held`、`delivered`、`handled`) を出力し、受信側がメッセージを受け入れた場合は 0 で終了します。テキストは引数から、引数がない場合は stdin から取得されます。
