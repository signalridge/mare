# サービスとイベント

プラグイン同士がやり取りする方法を説明します。サービスの提供と置き換え、イベントのディスパッチ方式、ポリシーイベントと書き換えイベント、組み込みサービスと主なイベントを扱います。

## サービス

### サービスを使う

必要なサービスを `inject` に指定します。すると `ctx.<name>` または `ctx:inject(name)` で使えるようになります。メソッドはコロンで呼び出します。

```lua
return {
  name = "show-model",
  inject = { "llm", "commands" },
  apply = function(ctx)
    ctx.commands:register("which-model", {
      description = "Show the current model",
      run = function()
        local m = ctx.llm:current()
        ui.notify(m and m.ref or "no model")
      end,
    })
  end,
}
```

サービスへの参照は、特定の実装に固定されません。呼び出しのたびに現在の提供元を解決するため、再読み込みや提供元の置き換えは、再起動なしで反映されます。プラグインがそのサービスなしでも動作できる場合は、`inject` の代わりに `optional` を使い、`nil` かどうかを確認してください。`ctx:with_service(name, fn)` は、サービスが存在すれば今すぐ `fn(svc, scope)` を実行し、新しい提供元が現れるたびに再び実行します。`fn` が登録したものは、その提供元とともに取り下げられます。

### サービスを提供する

`provide` に名前を宣言し、`contracts` に必須のメソッドを宣言して、`apply` で `ctx:provide` を呼び出します。メソッドは、第 1 引数として実装を、第 2 引数として呼び出し元プラグインの `ctx` を受け取ります。

```lua
-- ~/.config/mare/plugins/greeter.lua
return {
  name = "greeter",
  provide = { "greeter" },
  contracts = { greeter = { required = { "greet" }, optional = {} } },
  apply = function(ctx)
    ctx:provide("greeter", {
      greet = function(self, caller, who)
        return ("hello %s (asked by %s)"):format(who, caller.name)
      end,
    })
  end,
}
```

```lua
-- ~/.config/mare/plugins/greeter-user.lua
return {
  name = "greeter-user",
  inject = { "greeter" },
  apply = function(ctx)
    ctx:log("info", ctx.greeter:greet("world"))   -- hello world (asked by greeter-user)
  end,
}
```

`ctx:provide` は、名前が `provide` にない場合、コントラクトが存在しない場合、必須のメソッドが欠けているか関数でない場合に、エラーを発生させます。サービスを取り下げる関数を返します。組み込みがすでに定義している名前のコントラクトを、再宣言することはできません。

コントラクトは Lua の外の呼び出し元にメソッドを公開することもできます。メソッドに `doc`、`params` と `result` の JSON Schema、位置引数の順序 `order`、`expose = "both"` を書くと、カーネルがコントラクトから JSON アダプタを派生し、そのメソッドは RPC メソッド `service.method` になります。他のプラグインは `ctx:call_service(service, method, arguments)` で呼び出します。

### 組み込みサービスを置き換える

1 つのサービスに複数の提供元が存在できます。最も後の由来のものが優先されます (プロジェクト、ユーザー、パッケージ、組み込みの順)。それが破棄されると、次のものが引き継ぎます。組み込みを置き換えるには、同じサービスを提供し、コントラクトの必須メソッドをすべて実装するプラグインを書きます。

```lua
-- ~/.config/mare/plugins/my-status.lua
return {
  name = "my-status",
  provide = { "status" },
  apply = function(ctx)
    ctx:provide("status", {
      get = function() return { state = "idle", message = "", cwd = mare.cwd, pid = mare.pid, seq = 0, session = {} } end,
    })
  end,
}
```

元のプラグインをまったく実行しないようにするには、`mare.plugin("status", { enabled = false })` を追加します (この名前のすべてのソースがオフになり、自分のものも含まれます)。あるいは、自分のプラグインに組み込みプラグインと同じ名前を付けて `override = true` を設定します。その場合、置き換えたプラグインのサービスに対する責任も引き継ぎます。基幹サービスの置き換えが起動に失敗した場合、サービスなしで動作するのではなく、リクエストがブロックされます。

サービスを置き換えずに動作を変えるには、イベントリスナーを使うか、各部分の API で 1 か所だけを変更することをお勧めします。`ctx.tools:shadow(name, def)` は、変更したツールのコピーを再登録し、UI コンポーネントはラップできます ([外観](../configure/ui.md) を参照)。

### 組み込みサービス

| サービス | 提供元 | 役割 |
|---|---|---|
| `agent` | `agent` | エージェントループを実行します: `prompt`、`steer`、`follow_up`、`abort`、`busy`、`messages`。 |
| `llm` | `llm` | プロバイダーのレジストリ、モデルカタログ、パラメーター: `current`、`set_model`、`resolve`、`recent`、`cycle_param`。 |
| `session` | `session` | ディスク上のセッションツリー: `info`、`new`、`load`、`fork`、`list`、`entries`、`record`、`records`。 |
| `context` | `context` | システムプロンプトの組み立て: `section`、`remove`、`variable`、`system_prompt`、`skills`、`templates`。 |
| `compact` | `compact` | 段階的なコンテキストのコンパクション: `run`、`register_stage`、`measure`、`threshold`。 |
| `tools` | `tools` | ツールのレジストリと、保護された唯一の実行経路: `register`、`shadow`、`command`、`get`、`list`、`execute`、`disable`、`enable`。 |
| `permissions` | `permissions` | サンドボックスと承認のプリセット: `preset`、`request`、`grants`。 |
| `approvals` | `approvals` | 独立した承認ポリシーとレビュアー: `policy`、`set`、`request`、`register_reviewer`。 |
| `commands` | `commands` | スラッシュコマンド: `register`、`alias`、`run`、`list`、`get`。 |
| `ui` | `ui` | プラグイン単位のインターフェース部品: `widget`、`status`、`invalidate`、`key`、`action`、`renderer`、`style`。 |
| `theme` | `theme-default` | テーマ: `list`、`get`、`register`、`select`、`preview`、`override`、`reset`。 |
| `jobs` | `jobs` | バックグラウンドプロセス: `start`、`track`、`get`、`list`、`background`、`kill`、`read`。 |
| `usage` | `usage` | トークンとコストの合計: `totals`、`context_tokens`、`cost_text`、`rate_limits`。 |
| `status` | `status` | 統合されたエージェントの状態: `get`。 |
| `mcp` | `mcp` | MCP サーバー: `status`。 |
| `changes` | `changes` | ターンごとのファイル変更と巻き戻し: `turns`、`diffs`、`rewind`。 |
| `review` | `review` | コードレビュー: `run`、`viewer`。 |
| `images`、`copy`、`pkg`、`update-check`、`output` | 同名のプラグイン | 画像表示、クリップボードへのコピー、パッケージのお知らせ、アップデート確認、結果の保存。 |

完全なシグネチャは、ランタイムディレクトリ (`mare runtime`) の Lua 型ファイルにあります。[Lua API](lua-api.md) のページは、これらから生成されています。

## イベント

### リッスン

`ctx:on(event, fn, opts)` で購読します。`opts` には `priority` (大きいほど先に実行。既定は 0、同じ場合は登録順)、`timeout_ms`、`slot`、`once` があります。購読を解除する関数を返します。`ctx:once` は `once = true` を付けた `ctx:on` です。`init.lua` では `mare.on(event, fn)` を使います。これはネイティブのリスナーなので、waterfall のハンドラーは `fn(value, ..., next)` の形を取ります。`tool/before` のような決定点に投票するには `mare.policy.voter(point, fn, opts)` を使います。

```lua
ctx:on("model/changed", function(ev)
  ctx:log("info", "model is now " .. ev.ref)
end)
```

### イベントのディスパッチ方法

ディスパッチ方式は、発行する側が選びます。それによって、あなたの戻り値の意味が決まります。

| 方式 | 発行側の呼び出し | リスナー | あなたの戻り値 |
|---|---|---|---|
| Notify | `ctx:emit` | すべて、順番に。 | 無視されます。エラーは報告され、残りは引き続き実行されます。 |
| Checked notify | `ctx:emit_checked` | すべて、順番に。 | エラーでディスパッチが止まり、発行側に届きます。 |
| Bail | `ctx:bail` | `nil` 以外を返すものが現れるまで、順番に。 | 最初の `nil` 以外の値が結果になります。 |
| Waterfall | `ctx:waterfall` | 順番に。それぞれが現在の値を受け取ります。 | 置き換える値。値を保持するには `nil`。 |
| Policy | `ctx:policy`、`ctx:policy_with` | 順番に。 | 投票。後述。`ctx:policy_with(event, opts, ...)` はプロデューサーのオプションを受け取ります。`require_explicit_approval` を指定すると、リスナーがいない場合やすべて `nil` の場合は `unavailable` の拒否になります。 |
| Rewrite | `ctx:rewrite` | 順番に。 | 引数を保持するには `nil`、または新しい引数のテーブル。 |

プラグインも、同じ呼び出しで独自のイベントを発行できます。`name/verb` の形式の名前を使い、プラグイン内で一意にしてください。既定では、公開イベント一覧 (mare-protocol headless) に載っているイベントだけが RPC や JSON のイベントストリームに届きます。プラグインや `init.lua` の `public_events`（名前の完全一致か `prefix*`）でこの一覧を広げられ、主 RPC 接続は `include` で他のイベントも選べます。したがって、一覧に載せないことは機密性の境界にはなりません。プロセスの外に出してはならないイベントはプロセス内専用リスト（`is_process_only`：旧ローカルイベントと `pipeline/` 以下のすべての名前）に属し、どの設定や購読でも外に出ることはありません。別のローカルチャネルはありません。

### ポリシーイベント

ポリシーイベントは、プラグインに何かを許可するか拒否するかを問います。フェイルクローズ (失敗時は拒否) です。

- リスナーは、`nil` (異議なし)、`"allow"`、`"deny"`、`"ask"`、またはテーブル `{ decision = "deny", reason = "..." }` を返します。未知のフィールドや判断は投票を無効にし、無効な投票は deny です。
- 最初の `deny` でディスパッチが終了し、それが最終結果です。それ以外では、`ask` が `allow` に優先します。
- エラーを発生させたリスナー、またはタイムアウト内に答えないリスナーは `deny` と数えられます。既定のタイムアウトは 30 秒です。変更するにはリスナーに `timeout_ms` を設定します。`0` または `false` は制限をなくし、人の応答を待つリスナーにはこれが必要です。
- `slot = "name"` は、状態を持つチェックに 1 つの判断スロットを与えます。そのスロットで最初に登録されたリスナーだけが実行されます。
- 投票が何かを書き換えることはありません。引数は投票の前に凍結されます。

```lua
ctx:get("policy"):voter("tool/before", function(call, info)
  local command = call.name == "bash" and call.arguments.command or ""
  if command:find("rm%s+%-rf%s+/%s*$") then
    return { decision = "deny", reason = "refusing rm -rf /" }
  end
end)
```

ネイティブプラグイン (`cordis = true`) は上のように policy サービスの `voter` で投票します。決定点のリスナー (`ctx:on`) は投票者ではありません。リスナーで投票するのはレガシー層が残っている間のレガシープラグインだけです。`init.lua` では `mare.policy.voter(point, fn, opts)` が同じものです。

書き換えは、それより前の `tool/rewrite` のチェーンで行われます。各リスナーは、その時点の引数を持つ呼び出しのコピーを受け取り、`nil` または新しい引数のテーブルを返します。エラー、タイムアウト、テーブル以外の結果は書き換えの失敗となり、呼び出しは拒否されます。

```lua
ctx:on("tool/rewrite", function(call)
  if call.name == "bash" then
    local args = {}
    for k, v in pairs(call.arguments) do args[k] = v end
    args.command = (args.command or ""):gsub("^%s+", "")
    return args
  end
end)
```

ポリシーイベントは、`tool/before`、`tool/approval`、`net/approval`、`request/ready`、`permission/verdict` に加え、編集ツールが書き込む前の `fs/edit-intent` と `fs/write-intent` です。

### 主なイベント

ペイロードは Lua のテーブルです。これは完全な一覧ではありません。残りは、ランタイムディレクトリの `types/mare/events.lua` のコメントに記載されています。

| イベント | 方式 | ペイロードと意味 |
|---|---|---|
| `app/ready` | notify | UI の準備ができました。 |
| `app/shutdown` | notify | 正常終了。リスナーの完了が待たれます。 |
| `session/start` | notify | `{ id, path, resumed }` |
| `session/changed` | notify | `{ id, path, reason }`。reason は `resume`、`new`、`fork` のいずれか。 |
| `agent/start` | notify | ターンの開始: `{ text, continue?, turn_id }`。 |
| `agent/turn-start` | notify | `{ turn, step_id, turn_id }`。コンテキストとリクエストの組み立ての前。 |
| `agent/step-ready` | policy | `{ id, step, cancel, turn_id }`。各モデルリクエストの前。deny で実行を止める。 |
| `agent/step-committed` | notify | `{ id, step, turn_id }`。ステップの参加者状態のコミット後。 |
| `agent/stream` | notify | ストリームされるモデルの出力。 |
| `agent/message` | notify | `{ message }` が追加されました。 |
| `agent/tool-start` | notify | `{ call = { id, name, arguments } }` |
| `agent/tool-end` | notify | `{ call, result }` |
| `agent/turn-end` | notify | `{ message, results, usage }` |
| `agent/end` | notify | `{ messages, error }` |
| `agent/settled` | notify | `{ turn_id, busy }`。その実行の `agent/end` リスナーがすべて戻った後に発行。別の実行や外側の `agent/end` 配信が続いている間は `busy` が true。 |
| `agent/error` | notify | `{ error }` |
| `agent/turn-stopping` | bail | メッセージを返すと、ループが続行されます。 |
| `request/prepare` | checked notify | `{ model, cancel }`。プロンプトの最初のリクエストの前。エラーはリクエストを止めます。 |
| `request/ready` | policy | deny はリクエストを止めます。`not sent: <reason>` と表示されます。 |
| `input/submit` | notify | ユーザーが入力を送信しました。 |
| `input/transform` | waterfall | 送信前に入力を変更します。 |
| `context/transform` | waterfall | リクエストの前にメッセージを変更します。 |
| `request/build` | waterfall | リクエストを変更します。 |
| `context/system` | waterfall | システムプロンプトを変更します。 |
| `tool/rewrite` | rewrite | 投票の前に、呼び出しの引数を変更します。 |
| `tool/before` | policy | `(call, { side_effect, idempotent, unconfined })` |
| `tool/approval` | policy | `ask` に対して `{ decision = "allow" }`、`{ decision = "allow", grant = "allow_session" }` (`amendment` を伴う `"allow_amend"` も同様)、`{ decision = "deny" }`、`{ decision = "deny", abort = true }` で答えます。 |
| `tool/result` | waterfall | 既定の切り詰めの前に、結果を変更します。 |
| `tool/after` | waterfall | ツールの実行後に、結果を変更します。`result.sandbox_denials` は拒否の一覧です。 |
| `provider/request` | waterfall | 送信前の `{ provider, url, headers, body, model }`。 |
| `model/changed` | notify | `{ ref, provider, id }` |
| `usage/changed` | notify | トークンまたはコストの合計が変わりました（`input`、`output`、`cache_read`、`cache_write`、`cache_write` の内数としての `cache_write_1h?`、`cost`、`cost_unknown?` 等）。 |
| `llm/usage` | notify | プロバイダーへのリクエストごとの使用量（`usage.cache_write_1h?` は `cache_write` の内数、`usage.cost?`）。 |
| `compact/before` | bail | `false` でコンパクションを取り消します。 |
| `compact/end` | notify | `{ summary, tokens_before, tokens_after, error, ... }` |
| `option/changed` | notify | `mare.o.<name> = value` または再読み込みの後の `{ name, value }`。 |
| `option/apply` | checked | 実行時のプラグインオプション書き込みで、通知の前に送られる `{ name = "plugins.<p>.<path>", value }`。所有プラグインがここで適用し、エラーなら書き込みは失敗してすべて元に戻ります。 |
| `theme/changed` | notify | テーマのスナップショット。 |
| `theme/palette` | waterfall | スタイルが組み立てられる前に、フレーバーのパレットを調整します。 |
| `ui/caps` | waterfall | ターミナルの機能を追加または上書きします。 |
| `ui/commit:before` | waterfall | スクロールバックに入ろうとしている `{ lines }`。 |
| `jobs/changed` | notify | `{ job }` が開始、完了、または変更されました。 |
| `status/changed` | notify | 統合された状態 (`idle`、`working`、`blocked`)。 |
| `pkg/done` | notify | パッケージ操作の後の `{ action, ok }`。 |
| `reload/done` | notify | `/reload` の後の `{ added, removed, replaced, reloaded, notices }`。 |
| `kernel/reloaded` | notify | プラグインが再読み込みされました。 |
| `kernel/error` | notify | `{ message, plugin, event, what, error }`: リスナー、タスク、タイマー、破棄フックが失敗しました。 |

外部プログラムは、RPC 経由でイベントを購読できます。[RPC](../integrate/rpc.md) を参照してください。`public_events` オプションを使うと、自分のイベント名を公開ストリームに追加できます。
