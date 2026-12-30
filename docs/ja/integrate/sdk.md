# TypeScript SDK

公式 TypeScript SDK はこのリポジトリの [`sdk/typescript`](../../../sdk/typescript/README.md) に配置されており、`mare rpc schema` から直接生成したワイヤー型（`scripts/gen_sdk.py`）を使って [mare RPC 3.3](rpc.md) をラップします。**ランタイム依存はゼロ**で、**Node.js >= 22** が必要です。

> **ステータス（v2）:** このパッケージは現在リポジトリ内で非公開（`"private": true`）であり、npm への公開はまだ行われていません。stdio での mare 起動、カスタムトランスポート、型付き・型なしの `call()`、SDK 管理のイベント購読、`startSession`/`resumeSession`/`forkSession`、セッション操作（`list`/`archive`/`unarchive`/`delete`/`close`/`setOptions`/`setPermission`）、`Session.run`、ストリーミング `TurnHandle`（`stream`/`turn`/`events`/`steer`/`cancel`/`wait`）、および動的な `approval`/`elicitation`/`ui.*` コールバックを対象とします。ホストツール、フック、WebSocket 接続、Python SDK は今後のフェーズで追加予定です。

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

コンパイルされた JavaScript と `.d.ts` 型定義は `sdk/typescript/dist/` に出力されます。テストは `dist-test/` のコンパイル済み出力を実行し、このリポジトリの debug バイナリ（`MARE_BIN` または `target/debug/mare`）とスクリプト化された `faux` プロバイダーを使用します。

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

バイナリの探索順序は `mareBin`、`$MARE_BIN`、`PATH` 上の `mare` です。起動オプションは既存の CLI フラグにそのまま対応します（`cwd` → `-C`、`model` → `--model`、`permission` → `--permission`、`approvalPolicy` → `--approval-policy`、`trust` → `--trust` / `--no-trust`、`persist: false` → `--no-session`、`set` → `--set k=v`、追加の `args`）。`home` は `MARE_HOME` を設定します。`env` を指定すると、子プロセスの環境変数を継承せず**置き換えます**。

`{ send, onMessage, onClose, close }` を実装する任意のカスタムトランスポート上で同じハンドシェイクと JSON-RPC ピアを使うには、`Mare.fromTransport(transport, options)` を使います。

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
- [`sdk/typescript/README.md`](../../../sdk/typescript/README.md) — パッケージのクイックスタート（英語）
