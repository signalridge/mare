# クライアント SDK（TypeScript・Python）

公式クライアント SDK はこのリポジトリの [`sdk/typescript`](../../../sdk/typescript/README.md) と [`sdk/python`](../../../sdk/python/README.md) に配置されており、`mare rpc schema` から直接生成したワイヤー型（`scripts/gen_sdk.py`）を使って [mare RPC 3.3](rpc.md) をラップします。どちらも**ランタイム依存はゼロ**で、TypeScript は **Node.js >= 22**、Python は **Python >= 3.11**（`asyncio` コア、`mare_sdk`）が必要です。

> **ステータス:** 両パッケージとも現在リポジトリ内に留まっており、npm・PyPI への公開はまだ行われていません。TypeScript SDK は stdio 起動、`mare --web` への WebSocket 接続、カスタムトランスポート、型付き・型なし `call()`、SDK 管理のイベント購読、`startSession`/`resumeSession`/`forkSession`、セッション操作、`Session.run`、ストリーミング `TurnHandle`、動的な `approval`/`elicitation`/`ui.*` コールバック、ホストツール（`tool()`）、および実行時 `mode` に基づくフック（`hook()`）を対象とします。Python SDK（`mare_sdk`）は同じ API を `snake_case` と `asyncio` で完全にミラーし、さらにオプションの WebSocket extra（`mare-sdk[ws]`）と同期ファサード（`mare_sdk.sync`）を提供します。両パッケージのパッケージングと公開は今後のフェーズで追加予定です。

## ローカルでのビルドとテスト

リポジトリルートから次を実行します。

```sh
just sdk
```

または `sdk/typescript` 内で次を実行します。

```sh
npm ci --prefer-offline --ignore-scripts --no-audit --no-fund
npm run build
npm test
```

Python のみ実行する場合（リポジトリルート）：

```sh
PYTHONPATH=sdk/python/src python3 -X dev -W error -m unittest discover -s sdk/python/tests
```

コンパイルされた TypeScript の JavaScript と `.d.ts` 型定義は `sdk/typescript/dist/` に出力されます。両方のテストスイートは、このリポジトリの debug バイナリ（`MARE_BIN` または `target/debug/mare`）とスクリプト化された `faux` プロバイダーを使用します。

## mare の起動とカスタムトランスポート

stdio パイプ経由で `mare --rpc` を起動するには `Mare.spawn()` を使います。

```ts
import { Mare } from "@signalridge/mare-sdk";

await using mare = await Mare.spawn({
  model: "faux/echo",
  persist: false,
  onApproval: async (req) => ({ decision: "deny", reason: "interactive approval disabled" }),
});

const session = await mare.startSession();
const result = await session.run("Summarize this repository.");
console.log(result.text ?? "");
```

Python（`asyncio`、`snake_case`）：

```python
import mare_sdk

async with await mare_sdk.spawn(
    model="faux/echo",
    persist=False,
    on_approval=lambda _req, _ctx: {"decision": "deny", "reason": "interactive approval disabled"},
) as mare:
    session = await mare.start_session()
    result = await session.run("Summarize this repository.")
    print(result.get("text") or "")
```

バイナリの探索順序は `mareBin`/`mare_bin`、`$MARE_BIN`、`PATH` 上の `mare`（Windows では `mare.exe`）です。起動オプションは既存の CLI フラグにそのまま対応します（`cwd` → `-C`、`model` → `--model`、`permission` → `--permission`、`approvalPolicy`/`approval_policy` → `--approval-policy`、`trust` → `--trust` / `--no-trust`、`persist: false`/`persist=False` → `--no-session`、`set`/`set_options` → `--set k=v`、追加の `args`）。`home` は `MARE_HOME` を設定します。`env` を指定すると、子プロセスの環境変数を継承せず**置き換えます**。

`send`・`onMessage`/`on_message`・`onClose`/`on_close`・`close` を実装する任意のカスタムトランスポート上で同じハンドシェイクと JSON-RPC ピアを使うには、`Mare.fromTransport(transport, options)`（TypeScript）または `mare_sdk.from_transport(transport, ...)`（Python）を使います。

## WebSocket で `mare --web` に接続する

稼働中の `mare --web` リスナー（`/rpc` で終わる `ws://` または `wss://`）に接続するには `Mare.connect()` を使います。

```ts
import { Mare } from "@signalridge/mare-sdk";

await using mare = await Mare.connect({
  url: "ws://127.0.0.1:7432/rpc",
  tokenFile: process.env.MARE_TOKEN_FILE,
});

const session = await mare.startSession();
const result = await session.run("Summarize this repository.");
console.log(result.text ?? "");
```

- **ランタイム要件:** **Node.js >= 22** ではカスタム `socketFactory` なしで動作します（グローバル `WebSocket` は Node.js 22.0.0 でフラグなし有効化、22.4.0 で安定版となり、Undici の `headers` オプションに対応）。
- **トークンの扱い:** `token` または `tokenFile` のいずれかを指定します（両方同時は不可）。`tokenFile` は接続時に読み込み、読み込みエラーにはファイルパスのみを含め内容は含めません。エラーメッセージ・クローズ理由・`toString()` からはトークンと URL のユーザー名・パスワードが伏せられるか除去されます。
- **Header と Query 認証:** 既定（`authTransport: "auto"`）では、ランタイムまたは `socketFactory` がハンドシェイクヘッダーに対応している場合（Node.js >= 22、Bun、カスタム `socketFactory`）に `Authorization: Bearer <token>` を送り、それ以外の場合のみ `?token=` にフォールバックします。非対応環境で `authTransport: "header"` を指定すると `UsageError` になります。**警告:** `?token=` クエリ文字列はプロキシやサーバーのアクセスログに記録される可能性があります。可能な限りヘッダー認証を使用してください。
- **認証失敗と自動再接続なし:** クローズコード `4001` は `AuthError` になります。トークンファイルが外部でローテーションされた場合（`mare token rotate` など）、開いている WebSocket 接続はサーバーの次の失効チェック時——次の受信フレーム（`Text`・`Ping`・`Pong`）、送信フレーム、またはサーバーの keepalive ping 間隔（既定 `15 s`）——で `4001` 切断されます。プロセス内ローテーションは watch チャネルでポンプを起こします。接続拒否・パス不正（HTTP 404）・TLS エラー・無応答サーバーは `connectTimeoutMs`（既定 `10000` ms）以内に長さ制限付きエラーで失敗します。Node のグローバル `WebSocket` は HTTP ハンドシェイク拒否（401/404 を含む）をステータスコードなしの汎用クローズコード `1006` として通知します。**自動再接続は行いません。** ソケットが閉じると保留中の呼び出しとイテレーターは stdio と同様に終了します。
- **制限:** stdio およびサーバーの `MAX_LINE` と同じです。UTF-8 メッセージ上限は送受信とも `64 MiB`（`maxMessageBytes`、クローズ `1009`）、バイナリフレームはクローズ `1003` で拒否、送信バッファ上限は `64 MiB`（`maxBufferedBytes`、クローズ `1013`）です。
- **クローズ:** `mare.close()` はその WebSocket クライアントのみを切断し、`mare --web` サーバーや他クライアントのセッションを終了させません。

完全な例は [`examples/websocket-connect.ts`](../../../sdk/typescript/examples/websocket-connect.ts) を参照してください。

## セッションと `run()`

- `mare.startSession({ cwd?, name?, requestId?, onApproval? })` は `request_id`（既定は UUID）付きで `session.create` を呼び出し、応答時に同期的に `Session` を登録します。
- `mare.resumeSession(sessionId, { onApproval? })` は `session.load` を呼び出します。存在しないセッション ID はエラーになり、新規作成へフォールバックすることはありません。
- `mare.forkSession(sessionId, { beforeItemId?, name?, requestId?, onApproval? })` は `request_id`（既定は UUID）付きで `session.fork` を呼び出し、応答時に同期的に分岐した `Session` を登録します。同じホストで同じ `requestId` を再送すると重複作成せず元の分岐セッションを返します。
- `mare.listSessions(params?)`、`mare.archiveSession(id)`、`mare.unarchiveSession(id)`、`mare.deleteSession(id)` は各 RPC メソッドへの 1 行ラッパーです。**`deleteSession` は取り消し不能**で、クライアント側の確認ガードはありません。
- `session.setOptions(values)`、`session.setPermission(name, { confirm? })`、`session.close({ ifUnused? })` は `options.set`、`permissions.set`、`session.close` をラップします。`session.close()` が実際にセッションを閉じたとき（`result.closed !== false`）、アクティブな `events()` イテレーターは終了し、保留中の `TurnHandle` は `TransportClosedError` で終了し、そのセッションが最後の承認ハンドラーを持っていた場合はクライアント能力も更新されます。
- `session.run(input, { outputSchema?, parse?, signal?, requestId?, effort? })` は `when_busy: "reject"` と `request_id` 付きで `agent.prompt` を送信し、`agent.wait` で待機します。
  - **構造化出力:** `outputSchema` を渡すと、mare がサーバー側で最終出力を検証します。`run()` は `wait` の結果をそのまま返します（`structured` を含む）。`parse` を指定した場合、完了かつ `structured !== undefined` のターンでのみ呼ばれ、戻り値が `result.parsed` に設定されます。SDK は不正な出力を修復せず、失敗したターンは `parse` を呼ばずにそのまま返します。
  - **ビジー時:** `when_busy: "reject"` によりビジー状態は `BusyError` になります（ターン終了後に再試行できます）。キューに入れたい場合は `session.stream(input, { whenBusy: "queue" })` または `mare.call("agent.prompt", { session_id, input, when_busy: "queue" })` を使ってください。
  - **キャンセル:** 開始前に `signal` が中断されている場合は `agent.prompt` を送らず `AbortError` を投げます。ターン実行中に中断された場合は該当 `turn_id` に `agent.cancel` を送り、`AbortError` で reject します。

## ターンストリーミング・steer・`events()`

`TurnHandle` を取得するには `session.stream(input, { whenBusy?, outputSchema?, effort?, requestId?, signal?, maxBuffer? })` を使います。

```ts
import { isEvent, isLaggedEvent } from "@signalridge/mare-sdk";

const turn = await session.stream("Refactor the parser.");
for await (const ev of turn) {
  if (isEvent(ev, "item/delta") && typeof ev.data.delta === "string") {
    process.stdout.write(ev.data.delta);
  } else if (isLaggedEvent(ev)) {
    console.error(`missed events ${ev.from_seq}..${ev.to_seq}`);
  }
}
const result = await turn.wait();
```

- **応答前バッファリング:** [RPC の制限](rpc.md#limits) のとおり、mare は `agent.prompt` の応答より前に `turn/started` などのイベントを配信することがあります。セッション上で `stream()` の要求が飛行中の間、ルーターは未割当イベントをバッファし、新しい `turn_id` のイベントだけを順序通りに新しい `TurnHandle` へ渡します。他ターンや過去ターンのイベントは混入しません。
- **キュー投入されたプロンプト:** `when_busy` が `"queue"`（`stream()` の既定）のときやコンパクション実行中は、`agent.prompt` が `{ status: "queued", input_id }` を返します。`TurnHandle` は `queue/changed` およびその `input_id` を含む `item/started`/`item/completed` を追跡し、開始後に実際の `turn_id` に紐付けてバッファ済みの `turn/started` を再生し、その実際のターンに対して `wait()` を解決します。キュー待ち中に `turn.cancel()` を呼ぶと `agent.delete_queued` を送信します。開始前にキューから削除された場合、イテレーターと `wait()` は `AbortError` で終了します。直前のターンが失敗または停止した場合、mare はプロンプトを開始せずキューに残します。`mare.call("agent.continue", { session_id })` で再開するか、ハンドルをキャンセルしてください。
- **途中参加:** `session.turn(turnId, { maxBuffer? })` は将来のイベントのみを受け取り、初期値は `complete === false` です。イテレーション開始時に `agent.wait { timeout_ms: 0 }` で状態を確認するため、既に終了したターンはハングせず正常終了し、存在しないターンは `MareRpcError` を投げます。
- **上限付きバッファと `lagged`:** 各 `TurnHandle` と `session.events()` のキュー上限は `maxBuffer`（既定 `1024`）です。読み取りが遅れると古いイベントは `{ type: "lagged", from_seq, to_seq }` マーカーへ統合され、`handle.complete` が `false` になります。`turn/completed` は別スロットに保持されるため、イテレーターは確実に終了します。紐付け済みターンにサーバーから `lagged` が届くと `agent.wait`（ポーリングなし）で終了を確認するため、`turn/completed` が欠落区間に入っていてもハングしません。未紐付けのキュー待ちプロンプトは `agent.list_messages`（`input_id` と `turn_id`）および `agent.list_queue` を確認し、メッセージ側にあれば紐付けて `agent.wait` で終了、キューに残っていれば待機を継続、どちらにもなければハングせず `MareError` で終了します。
- **イベントフィルタ:** `events`（`include`/`exclude`）が `turn/completed` を除外している場合、`TurnHandle` は一致する配信済みイベントを受け取った後、`agent.wait`（ポーリングなし）で正常終了します。`item/started` と `item/completed` の両方を除外している場合、キュー待ちプロンプトの開始を観測できないため `stream()` は即座に `UsageError` で失敗します。どちらかを含めるか `whenBusy: "reject"` を指定してください。
- **単一リーダー:** 各 `TurnHandle` は 1 つの `for await` リーダーのみをサポートします。2 回目のイテレーションは `UsageError` を投げます。別のリーダーが必要な場合は `session.events()` または `session.turn(id)` を使ってください。
- **早期離脱:** `for await` を途中で `break` するとリスナーは即座に解除されバッファも解放されますが、**ターンはキャンセルされません**。キャンセルする場合は `turn.cancel({ halt?, clearQueue? })` を呼んでください。
- **制御メソッド:** `turn.steer(input, { requestId?, clientId?, source? })` は `expected_turn_id` と `request_id` 付きで `agent.steer` を送信します（キュー待ち中は `UsageError`）。`session.steer(...)` と `session.cancel(...)` も利用できます。
- **`session.events({ maxBuffer? })`:** そのセッションの全イベント（`PublicEvent`、`UnknownEvent`、`{ type: "lagged", ... }`、`{ type: "snapshot", snapshot }`）を返します。`TurnHandle` は `snapshot` マーカーを無視し、未知のプラグイン／将来イベントをそのまま届けます。
- **終了保証:** 正常完了・エラー・中断・他クライアントによるキャンセル・拒否されたプロンプト・`session.close()`・`mare.close()`・接続切断・プロセス終了（`TransportClosedError`）のすべての終端状態でイテレーターが終了し、`wait()` が確定します。切断やクローズ時は、バッファ済みの未読イベントをすべて返した後にエラーを投げます。

ストリーミングと steer の完全な例は [`examples/stream-steer.ts`](../../../sdk/typescript/examples/stream-steer.ts) を参照してください。

## 承認・elicitation・UI コールバック

`Mare.spawn` / `Mare.fromTransport` に `onApproval`・`onElicitation`・`ui` を渡すか、`mare.onApproval(handler)`・`mare.onElicitation(handler)`・`mare.ui({ select?, input?, confirm?, editor?, questions? })` で動的に更新できます。セッション単位の承認ハンドラーは `startSession` / `resumeSession` / `forkSession` または `session.onApproval(handler)` で指定します。

- `approval.request` は一致する `session_id` のセッションハンドラーへルーティングされ、なければクライアントハンドラーにフォールバックします。
- `mare.ui(...)` は指定されたキーをマージし、`undefined` を渡したキーを削除します。
- 能力（`approvals`・`ui`・`elicitation`）は、その種類のハンドラーが 1 つ以上インストールされているとき**のみ**宣言されます。ハンドラーの追加・削除時は 4 つの真偽値すべてを含む `connection.set_capabilities` を順次送信して更新します。ハンドラーがない場合、mare はコールバックを送らず応答待ちもしません。
- ハンドラーが例外を投げる／reject すると、スタックトレースや環境変数を含まない長さ制限付き JSON-RPC エラーを返します。mare はエラー・タイムアウト・切断をハングさせず拒否／キャンセルとして扱います。
- 保留中のコールバックに対して `$/cancel_request` が届くと、`ctx.signal` を abort し、遅れて返った応答は破棄します。

## ホストツールとフック

ホストツールは `mare.tool(def)`（`scope: "all"`）または `session.tool(def)`（`scope: "session"`）で登録し、フックは `mare.hook(event, handler, opts?)` または `session.hook(event, handler, opts?)` で購読します。どちらも冪等な `release()`（`[Symbol.asyncDispose]` も実装）を持つ `Registration` を返します。登録が 1 つ以上ある間のみ `capabilities.callbacks` を有効にし、最後が解放されると取り下げます。

> **セキュリティ警告:** ホストツールは**ユーザー側**のプロセス内でその権限のまま実行され、**mare のサンドボックス外**で動作します。RPC 経由で登録されたすべてのホストツールは `sideEffect` の値に関わらず `unconfined = true` になります。`read-only` と `auto` のいずれの権限プリセットでも、一致するセッション/保存済みルール（「許可して記憶」はツール単位の恒久的なグローバル許可ルールを保存）または `full-access` プリセットでない限り、実行前に確認（`unconfined: true` の `approval.request`）が求められます。さらに `mare.tool()` / `mare.hook()`（`scope: "all"`）は**そのサーバーの全アクティブセッション**に登録され、他クライアントが開始したセッションも含まれます。あなたのプロセスは自分が開始していないセッションからの呼び出しも実行します。1 セッションに限定するには `session.tool()` / `session.hook()`（または `{ session }`）を使ってください。

- **戻り値とエラー:** `execute(args, ctx)` は文字列、コンテンツブロック配列（`text`/`image`）、`{ content, is_error?, terminate?, details? }`、`undefined`（`{ content: "" }` として送信）、または任意の JSON シリアライズ可能な値（`content` に JSON エンコード）を返せます。例外や reject はスタックトレースを含まない長さ制限付きの `{ content, is_error: true }` に変換されます。各呼び出しは必ず 1 回だけ終了します。
- **進捗通知:** `ctx.progress(partial)` は `callback.update` を送ります。終了・abort 後の通知は無視され、1 呼び出しあたりの上限は `maxProgressUpdates`（既定 `1024`、サーバーの更新チャネル容量に一致）です。
- **中断とタイムアウト:** `ctx.signal` は `$/cancel_request`・`reg.release()`・`session.close()`・接続切断・`timeoutMs` 到達時に abort されます。中断・タイムアウト後の遅れた解決や拒否は無視され、未処理 rejection になりません。注記: `turn.cancel()`（`mode: "cancel"`）は即座にターンを停止し `$/cancel_request` を送ります。`turn.cancel({ halt: true })`（`mode: "halt"`）は実行中のツールを完了させてからターンを終了させる設計のため、戻らないホストツールはタイムアウト（`timeoutMs` または `callback_timeout_ms`）まで停止待ちを保持します。
- **スコープとセッション再オープン:** `mare.tool()` / `mare.hook()`（`scope: "all"`）は接続に残り、サーバー上の全アクティブセッション（他クライアント作成のものを含む）に適用され、接続中は新規・再開セッションへ自動再注入されます。`session.tool()` / `session.hook()`（`scope: "session"`）はそのセッションが閉じられると削除され、`resumeSession()` では復元され**ません**（必要に応じて再登録してください）。接続切断時にその接続の全登録が解放されます。`replace: true` なしの重複名・不正な名前（`^[A-Za-z0-9_-]+$`、1–64 文字）・不正なスキーマはサーバーの `MareRpcError` で失敗します。
- **フックは実行時 `mode` に従う:** mare は各 `callback.call` でディスパッチ `mode`（`{ event, mode, args }`）を送ります。SDK はその実行時 `mode` のみから応答を組み立てます（`BuiltinHookModes` はコンパイル時の型ヒントであり、非 `waterfall` の組み込みモードでの `stop()` もコンパイル時に拒否します）。
  - `emit`: 戻り値は無視（`null` を送信）。発行側は応答または `timeout_ms` まで待機します。
  - `serial` / `parallel` / `policy`: `{ value }`（`undefined` は `{}` を送り、`policy` では棄権、他では `nil` になります）。
  - `waterfall`: `undefined` は `{ next: true }`、通常値は `{ next: true, value }`、`stop(value)` は後続リスナーを短絡する `{ value }` を送ります（`stop()` は非 null 値が必要で、`waterfall` 以外では `UsageError`）。
  - 未知のモード: 推測せず、そのモード名を含む JSON-RPC エラーを返します。
- **失敗時の挙動:** `policy` フックは**フェイルクローズ**（エラー・タイムアウト・切断・不正応答は `deny`）。`serial`・`parallel`・`waterfall` はエラー・タイムアウト・切断を呼び出し元へ伝播します。プロセス内イベント（`agent/queue` など）はサーバーが `-32602`（`invalid_arguments`）で拒否します。リモート参加を許可したプラグイン定義イベント（`--clean` カタログ外）も同様に動作します。

完全な例は [`examples/tools-and-hooks.ts`](../../../sdk/typescript/examples/tools-and-hooks.ts) を参照してください。

## イベント購読

mare では `events.subscribe` は接続全体の状態です。セッション単位の明示的な `events.subscribe` を 1 回送ると接続全体が明示購読されたセッションだけに狭められ、他セッションの `scope: "all"` 購読が落とされます。

他セッションのストリームが意図せず切れるのを防ぐため、SDK が `events.subscribe` を管理します。

1. `initialize` の直後に、ライブ専用の `events.subscribe { scope: "all", include?, exclude? }` を **1 回だけ**送ります。フィルタは `Mare.spawn` / `Mare.fromTransport` の `events: { include, exclude }` で指定します。
2. `session.create`・`session.load`・`session.fork` は mare の既定の自動購読に依存します（SDK は `subscribe: false` やセッション単位の購読を送りません）。
3. `event`・`lagged`・`snapshot` 通知は `session_id` ごとに対応する `Session` にルーティングされます。生の `mare.on("event", ...)` では `startSession`/`resumeSession`/`forkSession` で登録していないセッションを含む全イベントを受け取れます。
4. `mare.call("events.subscribe", ...)` は予約されており、ローカルで `UsageError` になります。`events.subscribe` を直接制御したい場合はカスタムトランスポートを使ってください（その場合 SDK のルーティングは置き換えられます）。

## メソッド呼び出しとプラグインサービス

`mare.call()` には 2 つのオーバーロードがあります。

- **型付きオーバーロード**: `mare rpc schema` から生成された組み込みコントラクトメソッド（`Methods`）。
- **型なしオーバーロード**: `call(method: string, params?: unknown)`。実行時に登録されるプラグインサービス（`/reload` 後など `initialize` 後に追加されたものを含む）向けです。

プラグインサービスは `initialize` 後にも追加され得るため、型なしオーバーロードはローカルで `supports()` による制限を行いません。mare が返す `-32601`（`method_not_found`）が正となり、`MareRpcError` として表面化します。事前に確認したい場合は `mare.supports(method)` または `mare.call("services.list")` を使ってください。

## エラーと安全な再送

すべてのエラーは `MareError` を継承します。

- `MareRpcError`: `code`、`dataCode`（`error.data.code`）、`data`、`retryableBeforeCommit`、任意の `requestId` を持ちます。
- `BusyError`: `dataCode === "busy"` のときの `MareRpcError` サブクラス。
- `TransportClosedError`: 最大 64 KiB の `stderrTail`、`exitCode`、`signal`、任意の `requestId` を持ちます。
- `IncompatibleServerError`: サーバーの RPC メジャーバージョンが異なる場合に送出されます（子プロセスは回収されます）。
- `UnsupportedError`: `supports(method)` が `false` のとき、型付きラッパーが送信前に送出します。
- `UsageError`: 予約済みの `events.subscribe` を呼ぶ、キュー待ちプロンプトに `turn.steer()` を呼ぶなど、SDK の誤った使用。
- `AbortError`: `AbortSignal` による中断、または開始前にキュー待ちプロンプトがキャンセル／削除された場合。
- `AuthError`: WebSocket 認証失敗（クローズコード `4001`、または `tokenFile` の欠損・空）。任意の `closeCode` と `reason` を持ち、トークンは一切含みません。

SDK は自動リトライを行いません。`agent.prompt`・`agent.steer`・`session.create`・`session.fork` には常に `request_id`（指定値または生成した UUID）が付与されます。コミット前拒否リスト外のエラー（`isRejectedBeforeCommit(code)`）と `TransportClosedError` には `requestId` が添付されます。同じホストへ再送する際は同じ `requestId` を使って重複実行を防いでください。新しい stdio プロセスを起動し直した場合（レシートはプロセス内メモリのみ）は、再送前に `agent.list_messages` または `session.list` を確認してください。

## バージョン互換性

この SDK はプロトコル `3.3`（`PROTOCOL_VERSION`）を使用します。メジャーバージョンが異なるサーバーとのハンドシェイクは `IncompatibleServerError` で失敗します。マイナーバージョンが古いサーバーは受け入れられ、`mare.supports(method)` が `initialize.result.capabilities.methods` を確認し、存在しないメソッドに対する型付きラッパーは送信前に `UnsupportedError` を送出します。

## クローズ

`mare.close()` は冪等（並列呼び出しは同じ Promise を共有）で、`[Symbol.asyncDispose]` も実装しています。

1. `shutdown` を送信（`shutdownTimeoutMs` で制限、既定 1000 ms）。
2. stdin を閉じて mare を正常終了させる。
3. Unix では `SIGTERM` を送信（`killTimeoutMs` で制限、既定 1000 ms）。
4. まだ終了していなければ `SIGKILL` を送信（上限付き待機）。

`close()` は子プロセスの終了後に resolve し、アクティブな `TurnHandle` と `events()` イテレーターを `TransportClosedError` で終了し、以降の要求を `TransportClosedError` で拒否します。

## 関連リンク

- [RPC ガイド](rpc.md) — プロトコル仕様と依存ゼロの Python 最小クライアント
- [RPC リファレンス](../reference/rpc.md) — 生成されたメソッド・コールバック・通知・エラーコード一覧
- [`sdk/typescript/README.md`](../../../sdk/typescript/README.md) — TypeScript パッケージのクイックスタート（英語）
- [`sdk/python/README.md`](../../../sdk/python/README.md) — Python パッケージのクイックスタート（英語）

### Python API

Python SDK（`mare_sdk`）は同じカタログから生成された Python 3.11+ の `TypedDict` 型（`py.typed` 同梱）を使い、`asyncio` と `snake_case` で TypeScript API をミラーします。サンプルは `sdk/python/examples/` にあります：[`basic.py`](../../../sdk/python/examples/basic.py)、[`stream_steer.py`](../../../sdk/python/examples/stream_steer.py)、[`tools_and_hooks.py`](../../../sdk/python/examples/tools_and_hooks.py)、[`websocket_connect.py`](../../../sdk/python/examples/websocket_connect.py)、[`sync_basic.py`](../../../sdk/python/examples/sync_basic.py)。

- **主要 API:** `spawn`・`connect`・`from_transport`・`start_session`・`resume_session`・`fork_session`・`list_sessions`・`archive_session`・`unarchive_session`・`delete_session`・`on_approval`・`on_elicitation`・`ui(...)`・`tool`・`hook`・`call`・`on`・`supports`・`close`。`Session` は `run`・`stream`・`turn`・`events`・`steer`・`cancel`・`set_options`・`set_permission`・`on_approval`・`tool`・`hook`・`close`、`TurnHandle` は `async for ev in handle`・`steer`・`cancel(halt=...)`・`wait`・`turn_id`・`input_id`・`complete`・`ended`・`status`。
- **述語とエラー:** `is_event`・`is_lagged_event`・`is_snapshot_event`・`MareError`・`MareRpcError`・`BusyError`・`TransportClosedError`・`IncompatibleServerError`・`UnsupportedError`・`UsageError`・`AbortError`・`AuthError`。
- **キャンセル:** `call()` のキャンセルは `$/cancel_request`、`run()` のキャンセルは `agent.cancel` を送ります。`async for ev in turn` の途中離脱はターンをキャンセルせずにデタッチします。`asyncio` クライアントでは同期の承認／elicitation／UI／フックハンドラーはイベントループをブロックします（待機やブロックが必要な場合は `async def` を使ってください）。
- **プロセスグループ:** `StdioTransport` は `mare` を独自のプロセスグループで起動します（POSIX は `start_new_session=True`、Windows は `CREATE_NEW_PROCESS_GROUP`）。そのため端末の `Ctrl+C` でも、`SIGINT` を扱うホストは `mare` を落とさずにターンだけをキャンセルできます。POSIX の `close()` はプロセスグループ全体にシグナルを送ります。

#### Python ホストツール

```python
async def echo(args: dict[str, Any], ctx: mare_sdk.ToolExecutionContext) -> str:
    ctx.progress({"step": "formatting"})
    return f"host:{args['text']}"

async with await mare.tool(
    name="echo",
    description="Echo text from the host process.",
    side_effect="read",
    parameters={"type": "object", "properties": {"text": {"type": "string"}}, "required": ["text"]},
    execute=echo,
) as reg:
    result = await session.run("Call echo.")
```

- `parameters` は通常の `dict` です（`pydantic` 依存なし）。
- **ホストツールはあなたの Python プロセス内で、mare のサンドボックス外で実行されます**（`side_effect` に関わらず `unconfined = true`）。`mare.tool()` は他クライアントが開始したものを含むサーバー上の全アクティブセッションに適用されます。1 セッションに限定するには `session.tool()` を使ってください。
- 同期 `execute` 関数は専用のデーモンスレッドで実行され、イベントループを止めません。Python はスレッドを強制終了できないため、キャンセル・タイムアウト後に速やかに終了するよう `ctx.is_cancelled` または `ctx.cancel_event` を確認してください。
- `ctx.progress(partial)` はスレッドセーフで呼び出し時に内容をスナップショットし、終了・キャンセル後は無視され、`max_progress_updates`（既定 `1024`）で制限されます。

#### Python フック

```python
def guard(args: list[Any], ctx: mare_sdk.HookContext) -> object:
    if ctx.mode == "waterfall":
        return mare_sdk.stop({"text": "short-circuited"})
    return {"decision": "deny", "reason": "blocked"}

async with await mare.hook("tool/before", guard) as reg:
    ...
```

- 応答は mare が実行時に送る `mode` から組み立てます。`emit` は戻り値を無視、`serial`/`parallel`/`policy` は `None` を `{}`（棄権）・その他を `{"value": value}`、`waterfall` は `None` を `{"next": True}`・通常値を `{"next": True, "value": value}`・`mare_sdk.stop(value)`（非 `None` のみ）を `{"value": value}` とします。
- 未知の `mode` や `waterfall` 以外での `stop()` は `UsageError` を送出します。

#### Python WebSocket（`mare-sdk[ws]`）

```python
async with await mare_sdk.connect(url="ws://127.0.0.1:7432/rpc", token_file=path) as mare:
    session = await mare.start_session()
    print((await session.run("Hello")).get("text") or "")
```

- `pip install "mare-sdk[ws]"`（`websockets>=15,<18`）で導入します。`mare_sdk` の import だけでは `websockets` を読み込まず、未導入時の `connect()` は導入方法を案内する `ImportError` を送出します。
- 既定（`proxy=None`）ではループバック（`127.0.0.1`・`localhost`・`::1`・`::ffff:127.0.0.1`）に対して環境変数のプロキシ（`HTTP_PROXY`・`HTTPS_PROXY`・`WS_PROXY`・`WSS_PROXY`・`ALL_PROXY`）をバイパスし、トークンがプロキシへ送られないようにします。リモートホストは既定で環境プロキシに従い、`proxy=False` で無効化、`proxy=True` または URL 指定で明示的に有効化できます。
- 3xx リダイレクトは一切追跡しません。`connect_timeout_ms` はアップグレードと `initialize` ハンドシェイクの両方を覆い、`4001` は `AuthError`、その他のハンドシェイク失敗は `HTTP 404` など実際のステータスコード付き `TransportClosedError` になります。
- `websockets` 未導入時はライブテストがインストール案内付きでスキップされます。CI ではハッシュ固定の `sdk/python/requirements-ws.txt` を導入し、`MARE_REQUIRE_WS_TESTS=1` を設定してスキップさせません。

#### Python 同期クライアント（`mare_sdk.sync`）

```python
from mare_sdk import sync

with sync.spawn(persist=False, on_approval=lambda req, ctx: {"decision": "allow"}) as mare:
    session = mare.start_session()
    print(session.run("Summarize this repo.").get("text") or "")
```

- 1 本のプライベートなデーモンイベントループスレッド上で非同期クライアントを駆動します（`spawn`・`connect`・`from_transport`・`Mare`・`Session`・`TurnHandle`・`Registration`）。複数スレッドからの同時利用に対応しています。
- `run()` 中の `Ctrl+C`（`KeyboardInterrupt`）はアクティブターンをキャンセルして速やかに `KeyboardInterrupt` を送出します。`mare` が別プロセスグループで動くため、同じクライアント上の後続呼び出しも継続できます。
- 同期の `on_approval`・`on_elicitation`・`ui`・`hook` ハンドラーは専用のデーモンスレッドで動くため、`input("allow? ")` のようなブロック処理でも他スレッドや WebSocket keepalive を止めず、ハンドラー内から `session.set_permission(...)` などの再入呼び出しも可能です。
- 実行中の `asyncio` ループ内から `mare_sdk.sync` を呼ぶと `UsageError` を送出します。`close()` せずに終了すると `atexit` がクライアントを閉じて実行中ツールに `ctx.is_cancelled` を通知します。ツールはデーモンスレッドで動くため終了を止めませんが、プロセス終了時に中断されます。
- アクティブな `mare_sdk.sync.Mare` を `os.fork()` や `multiprocessing` の `"fork"` モードで共有しては**いけません**（子プロセス内で作成するか `"spawn"` を使ってください）。
- イテレーションを途中でやめる場合は `with iter(turn) as it:`（または `.close()`）でターンをキャンセルせずに即座にデタッチできます。
- 今後のフェーズで追加予定：PyPI パッケージングと公開。
