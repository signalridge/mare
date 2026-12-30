# TypeScript SDK

公式 TypeScript SDK はこのリポジトリの [`sdk/typescript`](../../../sdk/typescript/README.md) に配置されており、`mare rpc schema` から直接生成したワイヤー型（`scripts/gen_sdk.py`）を使って [mare RPC 3.3](rpc.md) をラップします。**ランタイム依存はゼロ**で、**Node.js >= 22** が必要です。

> **ステータス（v1）:** このパッケージは現在リポジトリ内で非公開（`"private": true`）であり、npm への公開はまだ行われていません。v1 は stdio での mare 起動、カスタムトランスポート、型付き・型なしの `call()`、SDK 管理のイベント購読、`startSession`/`resumeSession`、`Session.run`、および承認コールバックを対象とします。ターンストリーミング、steer、ホストツール、フック、WebSocket 接続、Python SDK は今後のフェーズで追加予定です。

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
- `session.run(input, { outputSchema?, parse?, signal?, requestId?, effort? })` は `when_busy: "reject"` と `request_id` 付きで `agent.prompt` を送信し、`agent.wait` で待機します。
  - **構造化出力:** `outputSchema` を渡すと、mare がサーバー側で最終出力を検証します。`run()` は `wait` の結果をそのまま返します（`structured` を含む）。`parse` を指定した場合、完了かつ `structured !== undefined` のターンでのみ呼ばれ、戻り値が `result.parsed` に設定されます。SDK は不正な出力を修復せず、失敗したターンは `parse` を呼ばずにそのまま返します。
  - **ビジー時:** `when_busy: "reject"` によりビジー状態は `BusyError` になります（ターン終了後に再試行できます）。キューに入れたい場合は `mare.call("agent.prompt", { session_id, input, when_busy: "queue" })` を使ってください。
  - **キャンセル:** 開始前に `signal` が中断されている場合は `agent.prompt` を送らず `AbortError` を投げます。ターン実行中に中断された場合は該当 `turn_id` に `agent.cancel` を送り、`AbortError` で reject します。

## イベント購読

mare では `events.subscribe` は接続全体の状態です。セッション単位の明示的な `events.subscribe` を 1 回送ると接続全体が明示購読されたセッションだけに狭められ、他セッションの `scope: "all"` 購読が落とされます。

他セッションのストリームが意図せず切れるのを防ぐため、SDK が `events.subscribe` を管理します。

1. `initialize` の直後に、ライブ専用の `events.subscribe { scope: "all", include?, exclude? }` を **1 回だけ**送ります。フィルタは `Mare.spawn` / `Mare.fromTransport` の `events: { include, exclude }` で指定します。
2. `session.create` と `session.load` は mare の既定の自動購読に依存します（SDK は `subscribe: false` やセッション単位の購読を送りません）。
3. `event` 通知は `session_id` ごとに対応する `Session` にルーティングされます。生の `mare.on("event", ...)` では `startSession`/`resumeSession` で登録していないセッションを含む全イベントを受け取れます。
4. `mare.call("events.subscribe", ...)` は予約されており、ローカルで `UsageError` になります。`events.subscribe` を直接制御したい場合はカスタムトランスポートを使ってください（その場合 SDK のルーティングは置き換えられます）。

## 承認コールバック

`Mare.spawn` / `Mare.fromTransport` の `onApproval` でクライアント全体のハンドラーを設定でき、`startSession` / `resumeSession` または `session.onApproval(handler)` でセッションごとに上書きできます。

- `approval.request` は一致する `session_id` のセッションハンドラーへルーティングされ、なければクライアントハンドラーにフォールバックします。
- ハンドラーが設定されている場合のみ `capabilities.approvals: true` を宣言します。ハンドラーがない場合、mare は `approval.request` を送らず拒否として扱います。
- 初期状態で `capabilities.approvals` が `false` のときにセッションハンドラーを追加すると、4 つの真偽値すべてを含む `connection.set_capabilities` を呼び出します。
- ハンドラーが例外を投げると、スタックトレースや環境変数を含まない長さ制限付き JSON-RPC エラーを返します。mare はエラー・タイムアウト・切断を `deny` として扱います。
- 保留中の承認に対して `$/cancel_request` が届くと、`ctx.signal` を abort し、遅れて返った応答は破棄します。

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
- `UsageError`: 予約済みの `events.subscribe` を呼ぶなど、SDK の誤った使用。
- `AbortError`: `AbortSignal` による中断。

SDK は自動リトライを行いません。`agent.prompt` と `session.create` には常に `request_id`（指定値または生成した UUID）が付与されます。コミット前拒否リスト外のエラー（`isRejectedBeforeCommit(code)`）と `TransportClosedError` には `requestId` が添付されます。同じホストへ再送する際は同じ `requestId` を使って重複実行を防いでください。新しい stdio プロセスを起動し直した場合（レシートはプロセス内メモリのみ）は、再送前に `agent.list_messages` または `session.list` を確認してください。

## バージョン互換性

この SDK はプロトコル `3.3`（`PROTOCOL_VERSION`）を使用します。メジャーバージョンが異なるサーバーとのハンドシェイクは `IncompatibleServerError` で失敗します。マイナーバージョンが古いサーバーは受け入れられ、`mare.supports(method)` が `initialize.result.capabilities.methods` を確認し、存在しないメソッドに対する型付きラッパーは送信前に `UnsupportedError` を送出します。

## クローズ

`mare.close()` は冪等（並列呼び出しは同じ Promise を共有）で、`[Symbol.asyncDispose]` も実装しています。

1. `shutdown` を送信（`shutdownTimeoutMs` で制限、既定 1000 ms）。
2. stdin を閉じて mare を正常終了させる。
3. Unix では `SIGTERM` を送信（`killTimeoutMs` で制限、既定 1000 ms）。
4. まだ終了していなければ `SIGKILL` を送信（上限付き待機）。

`close()` は子プロセスの終了後に resolve し、クローズ済みのクライアントへの以降の要求は `TransportClosedError` で拒否されます。

## 関連リンク

- [RPC ガイド](rpc.md) — プロトコル仕様と依存ゼロの Python 最小クライアント
- [RPC リファレンス](../reference/rpc.md) — 生成されたメソッド・コールバック・通知・エラーコード一覧
- [`sdk/typescript/README.md`](../../../sdk/typescript/README.md) — パッケージのクイックスタート（英語）
