# サービスとイベント

プラグイン同士がやり取りする方法を説明します。サービスの提供と置き換え、イベントのディスパッチ方式、ポリシーイベントと書き換えイベント、組み込みサービスと主なイベントを扱います。

## サービス

### サービスを使う

必要なサービスを `inject` に指定します。すると `ctx.<name>` または `ctx:get(name)` で使えるようになります。メソッドはコロンで呼び出します。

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

`ctx.llm` は読むたびに現在の提供元に届きます。その提供元が再読み込みされたり置き換えられたりすると、それを inject しているプラグインも一緒に再起動します。

なくても動作できるサービスは `inject` に入れません。`ctx:get(name)` はそのサービスを返し、提供元がない間は `nil` を返します。そこに何かを登録するには `ctx:inject({ name }, fn)` を使います。サービスに提供元がある間 `fn(ctx)` が実行され、その `ctx` を通じて登録したものはサービスがなくなると取り下げられ、次の提供元が現れると `fn` が再び実行されます。組み込みの `profile` プラグインは、この方法で `/profile` を追加しています。

```lua
return {
  name = "show-model",
  inject = { "llm" },
  apply = function(ctx)
    -- /which-model exists while the commands service does
    ctx:inject({ "commands" }, function(sub)
      sub.commands:register("which-model", {
        description = "Show the current model",
        run = function()
          local m = ctx.llm:current()
          ui.notify(m and m.ref or "no model")
        end,
      })
    end)
  end,
}
```

### サービスを提供する

`provide` に名前を、`contracts` にメソッドを宣言し、`apply` で `mare.Service` クラスとして提供します。コンストラクターがサービス名を指定し、コントラクトの各メソッドがクラスのメソッドになり、`ctx:plugin(Class)` がそれを提供します。メソッドの中では `self.ctx` が呼び出し元プラグインの `ctx` です。そのため、メソッドが `self.ctx` の effect として登録したものは呼び出し元に属し、呼び出し元がなくなると取り下げられます。組み込みの `commands` サービスは、この方法でコマンドを登録しています。

```lua
-- ~/.config/mare/plugins/greeter.lua
return {
  name = "greeter",
  provide = { "greeter" },
  contracts = { greeter = { required = { "greet", "remember" } } },
  apply = function(ctx)
    local known = {}
    local Greeter = require("cordis").class("Greeter", mare.Service)
    function Greeter:constructor(c)
      Greeter.super.constructor(self, c, "greeter")
    end
    function Greeter:greet(who)
      return known[who] and ("hello again, " .. who) or ("hello " .. who)
    end
    -- remembered until the calling plugin goes away
    function Greeter:remember(who)
      return self.ctx:effect(function()
        known[who] = true
        return function() known[who] = nil end
      end)
    end
    ctx:plugin(Greeter)
  end,
}
```

```lua
-- ~/.config/mare/plugins/greeter-user.lua
return {
  name = "greeter-user",
  inject = { "greeter" },
  apply = function(ctx)
    ctx.greeter:remember("world")
    ui.notify(ctx.greeter:greet("world"))   -- hello again, world
  end,
}
```

サービスは公開される前にコントラクトと照合されます。コントラクトがない場合や必須のメソッドが欠けている場合は拒否されます。サービスは提供されず、理由はそのプラグインの問題として記録されます。組み込みがすでに定義している名前のコントラクトを、再宣言することはできません。

コントラクトはメソッドを 1 つずつ記述することもでき、そうすると Lua の外の呼び出し元にメソッドが公開されます。`required` の一覧の代わりに `methods` を書き、メソッドごとに `doc`、`params` と `result` の JSON Schema、位置引数の順序 `order`、`expose = "both"` を指定します。カーネルは引数と結果をスキーマで検査し、コントラクトから JSON アダプタを派生します。そのメソッドは RPC メソッド `service.method` になります。

### 組み込みサービスを置き換える

1 つのサービスの提供元は 1 つです。同じ名前を `provide` に宣言した 2 つ目のプラグインは実行前に拒否され、エラーは両方のファイルを示し、最初のものがサービスを持ち続けます。フォールバックはありません。提供元がなくなると、どれかのプラグインが再び提供するまでサービスは存在しません。

組み込みサービスを置き換えるには、`init.lua` で `mare.plugin("status", { enabled = false })` としてそのプラグインをオフにし (この名前のすべてのソースがオフになり、自分のものも含まれます)、自分のプラグインからサービスを提供して、コントラクトの必須メソッドをすべて実装します。

```lua
-- ~/.config/mare/plugins/my-status.lua
return {
  name = "my-status",
  provide = { "status" },
  apply = function(ctx)
    local Status = require("cordis").class("Status", mare.Service)
    function Status:constructor(c)
      Status.super.constructor(self, c, "status")
    end
    function Status:get()
      return { state = "idle", message = "", cwd = mare.cwd, pid = mare.pid, seq = 0, session = {} }
    end
    ctx:plugin(Status)
  end,
}
```

あるいは、自分のプラグインに組み込みプラグインと同じ名前を付けて `override = true` を設定します。その場合、置き換えたプラグインのサービスに対する責任も引き継ぎます。基幹サービスの置き換えが起動に失敗した場合、サービスなしで動作するのではなく、リクエストがブロックされます。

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

`ctx:on(event, fn, opts)` で、プラグインが存続する間イベントを購読します。リスナーは登録順に実行され、`opts.prepend = true` で先頭に置けます。購読を解除する関数を返します。`ctx:once(event, fn)` は最初の呼び出しの後に取り除かれます。`init.lua` では同じ種類のリスナーである `mare.on(event, fn)` を使います。`tool/before` のような決定点に投票するには `mare.policy.voter(point, fn, opts)` を使います。

```lua
ctx:on("model/changed", function(ev)
  ui.notify("model is now " .. ev.ref)
end)
```

waterfall のリスナーは、現在の値とイベントのその他の引数を受け取り、最後に `next` を受け取ります。引数付きの `next(...)` は後続リスナーに渡す引数全体を置き換え、`next()` は現在の引数を保ちます。後続の結果が返され、リスナーの戻り値が結果になります。`next` を呼ばないリスナーは、そこでチェーンを終わらせます。

```lua
ctx:on("context/system", function(text, model, next)
  return next(text .. "\nAnswer in English.", model)
end)
```

### イベントのディスパッチ方法

ディスパッチ方式は、発行する側が選びます。それによって、あなたの戻り値の意味が決まります。

| 方式 | 発行側の呼び出し | リスナー | あなたの戻り値 |
|---|---|---|---|
| Notify | `ctx.bus:emit` | すべて、順番に。 | 無視されます。エラーは報告され、残りは引き続き実行されます。 |
| Checked notify | `ctx.bus:emit_checked` | すべて、順番に。 | エラーでディスパッチが止まり、発行側に届きます。 |
| Bail | `ctx.bus:bail` | `nil` 以外を返すものが現れるまで、順番に。 | 最初の `nil` 以外の値が結果になります。 |
| Waterfall | `ctx.bus:waterfall`、`ctx.bus:waterfall_checked` | 最初に登録されたものが最も外側で、それぞれが `next` で残りを実行します。 | `next` に渡した値が先へ進みます。最も外側のリスナーの戻り値が結果です。`waterfall_checked` は、エラーを発生させたリスナーのエラーを発行側に渡します。 |
| Policy | `ctx.policy:decide(point, args, opts)` | 投票者、順番に。 | 投票。後述。`opts.require_explicit_approval` を指定すると、投票者がいない場合やすべて `nil` の場合は `unavailable` の拒否になります。 |
| Rewrite | `ctx.policy:rewrite(point, call)` | 書き換え者、順番に。 | 引数を保持するには `nil`、または新しい引数のテーブル。 |

プラグインも、同じ呼び出しで独自のイベントを発行できます (`inject = { "bus" }`)。`name/verb` の形式の名前を使い、プラグイン内で一意にしてください。既定では、公開イベント一覧 (mare-protocol headless) に載っているイベントだけが RPC や JSON のイベントストリームに届きます。プラグインや `init.lua` の `public_events`（名前の完全一致か `prefix*`）でこの一覧を広げられ、主 RPC 接続は `include` で他のイベントも選べます。したがって、一覧に載せないことは機密性の境界にはなりません。プロセスの外に出してはならないイベントはプロセス内専用リスト（`is_process_only`：旧ローカルイベントと `pipeline/` 以下のすべての名前）に属し、どの設定や購読でも外に出ることはありません。別のローカルチャネルはありません。

### ポリシーイベント

決定点は、プラグインに何かを許可するか拒否するかを問います。フェイルクローズ (失敗時は拒否) です。

- 投票者は、`nil` (異議なし)、`"allow"`、`"deny"`、`"ask"`、またはテーブル `{ decision = "deny", reason = "..." }` を返します。未知のフィールドや判断は投票を無効にし、無効な投票は deny です。
- 最初の `deny` でディスパッチが終了し、それが最終結果です。それ以外では、`ask` が `allow` に優先します。
- エラーを発生させた投票者、またはタイムアウト内に答えない投票者は `deny` と数えられます。既定のタイムアウトは 30 秒です。変更するには投票者のオプションに `timeout_ms` を設定します。`0` は制限をなくし、人の応答を待つ投票者にはこれが必要です。
- `slot = "name"` は、状態を持つチェックに 1 つの判断スロットを与えます。そのスロットで最初に登録された投票者だけが実行されます。
- 投票が何かを書き換えることはありません。引数は投票の前に凍結されます。

```lua
ctx.policy:voter("tool/before", function(call, info)
  local command = call.name == "bash" and call.arguments.command or ""
  if command:find("rm%s+%-rf%s+/%s*$") then
    return { decision = "deny", reason = "refusing rm -rf /" }
  end
end)
```

プラグインは上のように policy サービスの `voter` で投票します (`inject = { "policy" }`)。決定点のリスナー (`ctx:on`) は投票者ではありません。`init.lua` では `mare.policy.voter(point, fn, opts)` が同じものです。

書き換えは、それより前の `tool/rewrite` のチェーンで行われます。各書き換え者は、その時点の引数を持つ呼び出しのコピーを受け取り、`nil` または新しい引数のテーブルを返します。エラー、タイムアウト、テーブル以外の結果は書き換えの失敗となり、呼び出しは拒否されます。

```lua
ctx.policy:rewriter("tool/rewrite", function(call)
  if call.name == "bash" then
    local args = {}
    for k, v in pairs(call.arguments) do args[k] = v end
    args.command = (args.command or ""):gsub("^%s+", "")
    return args
  end
end)
```

決定点は、`tool/before`、`tool/approval`、`net/approval`、`request/ready`、`permission/verdict` に加え、編集ツールが書き込む前の `fs/edit-intent` と `fs/write-intent` です。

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
| `usage/changed` | notify | トークン、コストの合計、またはレート制限が変わりました（`input`、`output`、`cache_read`、`cache_write`、`cache_write` の内数としての `cache_write_1h?`、`cost`、`cost_unknown?`、`rate_limits?` 等）。 |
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
