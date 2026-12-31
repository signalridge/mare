# ローカル WebSocket / HTTP リスナー

mare には認証付きのホスト HTTP/WebSocket リスナー (`--web` / `webserver`) が組み込まれており、WebSocket 越しの mare RPC プロトコル 3.3 (JSON-RPC 2.0 エンベロープ)、プラグインの HTTP ルート、宣言的な静的アセット (`web = { dir }`) を公開できます。`mare` バイナリ自体はフロントエンドアプリを内蔵していませんが、`--web` または `--web-listen` を起動した際に `/` や `/ui` をマウントする Web UI プラグインが見つからない場合、`--no-web-ui`、`webserver.auto_install = false`、または（未クローン時の）`MARE_OFFLINE=1` が指定されていなければ自動的に `signalridge/mare-web` (`webserver.ui_package`) をインストールします。`/` にも `/ui` にも Web UI プラグインがマウントされていない場合、`/`、`/ui`、`/ui/` への `GET`/`HEAD` は組み込みのリカバリーページを直接 `200 OK` で返します（`/` が `/ui/` へ `303 See Other` リダイレクトするのは、プラグインが `/` をマウントせずに `/ui` をマウントしている場合のみです）。

ブラウザーでのログインと利用については [Web UI](web-ui.md) を参照してください。

## リスナーの起動

対話端末では、`--web`、`--web-listen`、信頼済み `init.lua` の `webserver.enabled = true`、および `/web on` は TUI セッション内で**閲覧専用**のリスナーを起動します。ブラウザーはトランスクリプト、ストリーミング出力、ウィジェット、ステータス、作業中表示、端末と同期される入力欄のテキストとカーソル位置、情報オーバーレイを閲覧できますが、操作権は端末に残ります。responder リース、承認、プロンプト送信、ステアリング、キャンセル、オプション変更などの書き込み系 RPC メソッドはサーバー側で拒否されます。端末タイトル、端末ダイアログ（承認や選択など）、ローカルパス画像の内容は閲覧者には表示されません。閲覧専用リスナーでは、プラグインが登録したルートは `GET` と `HEAD` のみ応答し、その他のメソッドは `403` を返します。`/web on` は Web UI パッケージを自動インストールしません。未インストールの場合は起動時に `--web` を指定するか手動でインストールしてください。`/web` でアドレスと閲覧者数を確認し、`/web off` でリスナーを停止して接続中の閲覧者を切断し、`mare web url` で認証付きログイン URL を取得できます。ポートが既に使用中の場合、TUI はエラーを通知してそのまま続行します。

非対話端末（標準入出力がパイプなど）で `mare --web` / `mare --web-listen` を実行するか、`--rpc` / `--mode rpc` を指定した場合は RPC モードとなり、ブラウザーから完全な操作が可能です。

```sh
mare --web                          # TTY では TUI 閲覧専用、非対話では RPC サーバー (127.0.0.1:0)
mare --web --no-web-ui              # signalridge/mare-web の自動インストールをスキップ
MARE_OFFLINE=1 mare --web           # オフライン時はクローンをスキップし /ui/ リカバリーページを提供
mare --web-listen 127.0.0.1:7432    # 指定した HOST:PORT にバインド
mare --web-listen "[::1]:7432"      # IPv6 リテラルは [...] で囲む
mare --rpc                          # RPC モード (webserver.enabled = true ならリスナーも起動)
```

`--web-listen` で IPv6 リテラルを指定する場合は `[HOST]:PORT` のように角括弧で囲む必要があります (囲まない場合は終了コード `2` で失敗します)。

```lua
-- ~/.config/mare/init.lua
mare.setup {
  webserver = {
    enabled = true,
    auto_install = true,            -- false にすると mare-web の自動取得を無効化
    host = "127.0.0.1",
    port = 7432,
  },
}
```

RPC モードでは起動時にリッスン URL、`/readyz` の URL、WebSocket RPC の URL (`ws://.../rpc` または `wss://.../rpc`)、およびホストトークンファイルのパスが出力されます（生のトークンや `?token=` 付き URL は出力しません）。TUI モードでは stderr に出力せず、リッスンアドレスやトークンを `mare.log`、セッションファイル、`/report` に記録しません。実行中のリスナーに対する認証付きログイン URL を表示するには次を実行してください。

```sh
mare web url
```

その `?token=...` URL をブラウザーで開くとセッション Cookie が発行されてリダイレクトでアドレスバーから `?token=` が消えますが、トークン自体は使い捨てではなく、ローテーションするまで再利用できます。

## 組み込みエンドポイント

| パス | 認証 | 役割 |
|---|---|---|
| `/readyz`, `/healthz` | 不要 | ヘルスチェック (`GET` は `{"status":"ready"}` を返し、`HEAD` はステータス `200`・空ボディを返す) |
| `/rpc`, `/` (WebSocket upgrade) | 必要 | JSON-RPC 2.0 エンベロープによる双方向 mare RPC プロトコル 3.3 ストリーム (1 テキストフレーム 1 JSON オブジェクト、メッセージ上限 `64 MiB`、バイナリフレームは `1003` で切断)。接続終了や切断時は待機中のコールバックをキャンセルし、その接続が所有する購読と登録を解放する |
| プラグインルート (`webserver.register_route`) | 必要 | Lua プラグインまたは RPC から登録された動的 HTTP ハンドラー (`GET`、`POST`、`PUT`、`PATCH`、`DELETE`、`HEAD`、`ANY`、上限 256 件、既定のリクエストボディ上限 `16 MiB`) |
| 静的アセット (`web = { dir }`) | 必要 | プラグイン定義または `webserver.register_assets` でマウントされた静的ファイル (上限 64 マウント、1 ファイル最大 `32 MiB`) |
| `/`, `/ui`, `/ui/` リカバリーページ | 必要 | `/` や `/ui` に Web UI プラグインがマウントされていない場合に直接 (`200 OK` で) 提供されるセットアップ案内ページ (プラグインが `/` なしで `/ui` をマウントしている場合、`/` は `/ui/` へ `303` リダイレクト) |

プラグインルートで `/readyz`、`/healthz`、`/rpc` を上書きすることはできません。画像リソースおよびプロンプト添付画像は 1 枚あたり最大 `8 MiB` (画像キャッシュ上限 `32 MiB`) です。

## 認証とトークンローテーション

`/readyz` と `/healthz` 以外のリクエストには認証が必要です。

1. **ホストトークン**: 既定では OS の CSPRNG で生成した 32 バイトのトークンを `~/.local/state/mare/host/token` (Unix では `0600`、Windows では制限付き ACL) に保存します。`init.lua` で固定文字列の `webserver.token` を指定することもできますが、`webserver.token = false` は拒否されます。
2. **ブラウザーの Cookie 交換**: `GET <url>/?token=<token>` を開くと `HttpOnly; SameSite=Strict` のセッション Cookie (TLS 有効時は `Secure` 付き) をセットし、`303` リダイレクトで URL から `?token=` を消します。URL からパラメーターを隠す処理であり、トークンを 1 回限りにするわけではありません。
3. **API / WebSocket クライアント**: `Authorization: Bearer <token>` ヘッダー、`X-Mare-Token: <token>` ヘッダー、セッション Cookie、または WebSocket 接続時の `?token=<token>` を渡します。

ランタイムのトークンファイルを差し替えるにはシェルから次を実行します。

```sh
mare token rotate
```

`mare token rotate` は `~/.local/state/mare/host/token` を更新し、以前のファイルトークンを即座に無効化します。そのファイルトークンで認証済みだったアクティブな WebSocket 接続は、失効チェック時にクローズコード `4001` で切断されます。`webserver.token` に固定文字列を設定しているリスナーはその文字列を使い続けるため、ファイルローテーションの影響を受けません。

### 起動・ローテーション時の保護チェック (`fs_host_protect`)

リスナー起動時と `mare token rotate` では、サンドボックスバックエンドが `<state>/host/` と `<state>/web/` をサンドボックス内コマンドから隠せるか (`fs_host_protect`) を検査します。保護できない環境 (Linux で `bubblewrap` がない場合や、Windows で拡張サンドボックス層が未導入の場合など) では、ファイル作成やリスナー起動の前に `SANDBOX_INSUFFICIENT` で拒否されます。

解決するには Linux で `bwrap` を導入するか Windows で `mare sandbox setup` を実行してください。用途に応じて固定トークンへ切り替えるか、保護不足を明示的に受け入れることもできます。

```lua
mare.setup {
  webserver = { accept_partial = { "fs_host_protect" } },
}
```

```sh
mare token rotate --accept-partial fs_host_protect
```

## Host、Origin、TLS の検証

認証前に `Host` と `Origin` ヘッダーを検証します。

- 非ループバックの TLS / 平文 HTTP: 非ループバックのバインド (ワイルドカード `0.0.0.0`、`[::]`、`*` およびホスト名を含む) には `tls_cert` と `tls_key`、または `plain_http = true` が必要です。ループバック (`127.0.0.1`、`[::1]`、`localhost`) では TLS も `plain_http = true` も不要です。ワイルドカードバインド時の `mare web url` はローカルのループバック URL (`127.0.0.1` または `[::1]`) を出力します。
- `Host` 検証: ループバックではループバックの `Host` を許可します。具体的な非ループバックではバインドした IP とポートを自動信頼し、リバースプロキシ・ワイルドカード経由・独自ホスト名は `trusted_hosts` に追加します。
- `Origin` 検証: `Sec-Fetch-Site: cross-site` は `allowed_origins` 確認前に `403` を返します。その他のクロスオリジン要求は `allowed_origins` に登録が必要です。

### コンテナでの利用と公開デプロイ

- **コンテナ**: `--web-listen` (または `webserver.host`) を TLS または `plain_http = true` と組み合わせて指定してください (例: `0.0.0.0:7432` やコンテナのインターフェース IP):

```sh
mare --web-listen 0.0.0.0:7432 --set webserver.plain_http=true
```

- **公開デプロイ**: リスナーをインターネットへ直接公開しないでください。ループバック (`127.0.0.1`) またはプライベートインターフェースにバインドしたまま、SSH トンネル (例: `ssh -L 7432:127.0.0.1:7432 user@host`) やプライベートなメッシュネットワーク (Tailscale、WireGuard など) 越しに接続するか、具体的なインターフェース上で TLS と明示的な `trusted_hosts` / `allowed_origins` を設定して運用してください。

```lua
mare.setup {
  webserver = {
    enabled = true,
    host = "192.168.1.20",
    port = 8443,
    tls_cert = "/etc/mare/cert.pem",
    tls_key = "/etc/mare/key.pem",
    trusted_hosts = { "mare.internal:8443" },
    allowed_origins = { "https://mare.internal:8443" },
  },
}
```

## プラグインのアセットとルートの提供

プラグインは自身の定義テーブルの `web` フィールド (または `mare-plugin.toml` の `[web]`) で静的ディレクトリ、`build_manifest` (例: `web-build.json`)、宣言的な `panels` を公開したり、`webserver` サービスからハンドラーを登録したりできます。

```lua
return {
  name = "my-panel",
  web = {
    dir = "dist",
    prefix = "/panel",
    index = "index.html",
    fallback = "index.html",
    build_manifest = "web-build.json",
    panels = {
      {
        panel_id = "overview",
        title = "Overview",
        slot = "sidebar",
        entry = "panels/overview.html",
        scope = "session",
      },
    },
  },
  inject = { "webserver" },
  apply = function(ctx)
    ctx.webserver:register_route("/api/ping", {
      method = "GET",
      handle = function()
        return { status = 200, headers = { ["content-type"] = "application/json" }, body = '{"ok":true}' }
      end,
    })
  end,
}
```

- **検証済みアセットインデックス (`web-build.json`) とキャッシュ制御**: `build_manifest` (`schema_version = 1`、正規ダイジェスト `mare-dist-v1`) が有効なアセットはメモリ上で検証され、`/_mare/assets/v1/<dist-hex>/<path>` の不変 URL から配信されます。この不変パスの非 HTML アセットには `Cache-Control: private, max-age=31536000, immutable` が付与され、HTML・パネルエントリ・SPA フォールバックは常に `Cache-Control: no-store` を返します。同一ソース・同一アセットルートで正規化仕様が衝突したパネルは `webserver.panel_conflict` を報告して公開を停止します。
- **来歴状態 (`provenance_status`)**: `webserver.list_assets` は各マウントの `dist_digest`、`asset_epoch`、`content_hash_status` (`matched` / `mismatch` / `skipped` / `absent`)、`provenance_status` (`release_verified` / `commit_pin` / `local_dev` / `unverified` / `mismatch`) を返します。`web-build.json` の検証に失敗したマウントはファイルを配信しません。
- **予約済み名前空間**: 動的ルートやアセットの `prefix` で `/_mare` 配下を登録することはできません。

登録されたマウントとルートは `HostManager` 全体で有効になり、所有するプラグインまたはセッションが破棄されると自動で解除されます。

## 関連項目

- [mare RPC プロトコル 3.3](../integrate/rpc.md): `/rpc` で使われるプロトコル仕様
- [オプション](../configure/options.md): `webserver` の全オプションと既定値
- [プラグイン](../extend/plugins.md): プラグインのライフサイクルと `web` 定義
