# プラグインを書く

小さな mare プラグインを順を追って作ります。ツール、スラッシュコマンド、イベントリスナー、設定オプション、ステータスラインのセグメントを作り、テストして公開します。

定義のフィールドについては、先に [プラグイン](plugins.md) を読んでください。

## プラグインは必要か

コマンドを実行するツールには、プラグインは不要です。`init.lua` で宣言します。

```lua
mare.tool.command {
  name = "grep",
  description = "Search file contents with ripgrep.",
  command = { "rg", "--line-number", "--no-heading", "--regexp={pattern}", "--", "{path}" },
  params = {
    pattern = { type = "string", required = true },
    path = { type = "string", default = "." },
  },
  readonly = true,
}
```

`command` 内の各 `{name}` は、モデルの引数で埋められます。`readonly = true` がない場合、mare はそのコマンドに副作用があるものとして扱います。Lua のロジック、イベント、コマンド、インターフェースの部品が必要な場合に、プラグインを使います。

## ステップ 1: 骨組み

`~/.config/mare/plugins/tally.lua` を作成します。

```lua
return {
  name = "tally",
  inject = { "tools", "commands", "ui" },
  apply = function(ctx, cfg)
    ctx.commands:register("tally", {
      description = "Show how many tool calls the current turn has made",
      run = function()
        ui.notify("tally is loaded")
      end,
    })
  end,
}
```

mare を起動するか、実行中のセッションで `/reload` を実行して、`/tally` と入力します。通知が表示されます。`/plugins` には、由来が `user` の `tally` が一覧表示されます。

`inject` は、プラグインが使うサービスを指定します。それぞれが `ctx` のフィールドになります。`ctx.commands`、`ctx.tools`、`ctx.ui` です。`ctx.` を付けない `ui` は、ノードや通知を作るためのグローバルな名前空間です。

## ステップ 2: ツール

`ctx.tools:register(name, def)` でツールを登録します。次の例は、モデルが渡したテキストの行数、単語数、文字数を数えます。

```lua
ctx.tools:register("text_stats", {
  snippet = "Count lines and words in a piece of text",
  description = "Count the lines, words and characters of the given text.",
  parameters = {
    type = "object",
    properties = { text = { type = "string", description = "The text to measure" } },
    required = { "text" },
  },
  side_effect = "read",
  summary = function(args)
    return ("TextStats(%d chars)"):format(#(args.text or ""))
  end,
  execute = function(args)
    local text = args.text or ""
    local _, lines = text:gsub("\n", "\n")
    local words = 0
    for _ in text:gmatch("%S+") do words = words + 1 end
    return { content = ("lines: %d\nwords: %d\nchars: %d"):format(lines + 1, words, #text) }
  end,
})
```

このツールは、組み込みのツールと同じパイプラインを通ります。`tool/rewrite`、引数のチェック、`tool/before` の投票、承認、そして `execute` の順です。プラグインが破棄されると、ツールは取り下げられます。

ツール定義のフィールド:

| フィールド | 意味 |
|---|---|
| `description`、`parameters` | モデルに見える内容。`parameters` は JSON Schema オブジェクトです。どちらも `(model, mode)` の関数にできます。 |
| `execute(args, tctx)` | 呼び出しを実行します。yield できます。結果のテーブルまたは文字列を返します。 |
| `snippet`、`guidelines` | システムプロンプト向けの 1 行の説明と、追加のルール。 |
| `summary(args)` | トランスクリプトに表示されるヘッダー。例: `Read(src/main.rs)`。 |
| `render(args, result, expanded)` | 結果のためのカスタムノード。 |
| `readonly` | 副作用がありません。連続する読み取り専用の呼び出しは並列に実行されます。 |
| `side_effect` | `"read"`、`"write"` (ローカルファイルのみ)、`"external"`。`readonly` の場合の既定は `"read"`、それ以外は `"external"`。`"read"` 以外の副作用を持つ呼び出しが開始後にクラッシュした場合、`idempotent` の値にかかわらず結果不明として再開され、再実行されることはありません。 |
| `idempotent` | 2 回実行しても安全です。 |
| `unconfined` | この外部プロセスで実行されるため、ローカルのサンドボックスでは制限できません。 |
| `enabled(model, edit_mode)` | `false` を返すと、そのモデルに対してツールを隠します。 |
| `timeout_ms` | 呼び出しの制限時間。 |

`tctx` には、`cancel` (ブロッキング呼び出しに渡すトークン)、進捗用の `update(partial)`、`cwd`、`tool_call_id` が入ります。結果のテーブルには `content` (文字列、またはコンテンツブロックのリスト) があり、任意で `is_error`、`details`、`display` (ノード)、`no_truncate`、`max_line_chars` を指定できます。

## ステップ 3: イベントリスナー

`item/completed` でツール呼び出しを数え、各ターンの開始時にリセットします。

```lua
local calls = 0

ctx:on("turn/started", function() calls = 0 end)
ctx:on("item/completed", function(data)
  if data.item and data.item.type == "tool_call" then
    calls = calls + 1
  end
end)
```

リスナーは、プラグインが破棄されると削除されます。`/tally` コマンドを、この数を報告するように変更します。

```lua
run = function()
  ui.notify(("%d tool call(s) in this turn"):format(calls))
end,
```

イベント名と、戻り値の効果については、[サービスとイベント](services-and-events.md) を参照してください。

## ステップ 4: 設定オプション

各オプションを `config_schema` で宣言します。既定値とユーザーの設定が `cfg` として渡されます。型が違う値や範囲外の値は報告され、既定値が残ります。

```lua
config_schema = {
  warn_after = { type = "integer", default = 25, min = 1, desc = "notify when one turn makes more tool calls than this" },
  show_in_status = { type = "boolean", default = true, desc = "show the count in the status line" },
},
```

リスナー内で使います。

```lua
ctx:on("item/completed", function(data)
  if data.item and data.item.type == "tool_call" then
    calls = calls + 1
    if calls == cfg.warn_after + 1 then
      ui.notify(("tally: more than %d tool calls in this turn"):format(cfg.warn_after), "warning")
    end
  end
end)
```

ユーザーは `init.lua` で変更します。宣言していないキーには、提案付きの警告が出ます。

```lua
mare.plugin("tally", { warn_after = 10 })
```

`/reload config` は、オプションが変わったプラグインを再読み込みします。

## ステップ 5: ステータスラインのセグメント

`ctx.ui:status(id, def)` はセグメントを追加します。`render` はノードを返すか、隠すには `nil` を返します。内容が変わったら `ctx.ui:invalidate(id)` を呼び出します。mare は要求されたときにだけ描画します。

```lua
if cfg.show_in_status then
  ctx.ui:status("tally", {
    align = "right",
    order = 20,
    render = function()
      if calls == 0 then return nil end
      return ui.Line({ ui.Span(("calls: %d"):format(calls)):hl("MareDim") })
    end,
  })
end
```

`calls` を変更するたびに、`ctx.ui:invalidate("tally")` を追加してください。`ctx.ui:widget(id, { slot = "above-editor", render = function(width, max_height) ... end })` は、代わりに入力の上または下にブロックを描画します。

上記のスニペットはすべて `apply` の中に順番に入れ、先頭に `local calls = 0` を置きます。`inject` と `config_schema` は、返すテーブルの中で `apply` の隣に置きます。結果は約 55 行の 1 つのファイルになります。

### プラグインのテキストを翻訳する

インターフェースのテキストは英語で書き、`mare.i18n` を通します。英語のテキストがキーになるので、翻訳のないテキストは書いたとおりに表示されます:

```lua
-- lua/tally/lang/ja.lua
return {
  ["{count} calls"] = "{count} 回の呼び出し",
}
```

```lua
apply = function(ctx)
  mare.i18n.register("tally", "ja", function() return require("tally.lang.ja") end)
  local T = mare.i18n.bind("tally")
  -- テキストを描画する場所で
  ui.notify(T("{count} calls", { count = calls }))
end
```

最初の引数は名前空間で、プラグイン名を使います。関数はその言語が有効なときにだけ実行されます。`T` はロード時に 1 度だけではなく、テキストを描画する場所で呼び出してください。そうすれば言語の切り替えに追従します。切り替えの後、mare は再描画します。翻訳の中でも `{プレースホルダー}`、`/コマンド`、キー名はそのまま残し、ツールの説明や結果のようにモデルも読むテキストは翻訳しないでください。

言語パックは、言語を追加し、ほかの名前空間を翻訳するプラグインです。`core` は mare 自身が描画するテキストで、内蔵プラグインはそれぞれ自分の名前を使います:

```lua
-- lang-ko.lua
return {
  name = "lang-ko",
  inject = { "locale" },
  apply = function(ctx)
    mare.i18n.register("core", "ko", function() return require("lang-ko.core") end)
    ctx.locale:add_language({ code = "ko", label = "한국어", fallback = "en" })
  end,
}
```

`label` はその言語自身の名前で、`/language` に表示されます。`fallback` はインストール済みの言語で、パックにない翻訳を補います。言語はプラグインと一緒に取り除かれます。

### サブエージェントの子 VM (`mare.mode == "child"`)

同じ信頼済みワークスペース内で動作するサブエージェントはプロジェクトの信頼状態を引き継ぐため、プロジェクトプラグインは各子 VM の内部でも `apply(ctx)` を再実行します（別のワークスペースではそのワークスペース自身の信頼状態が評価されます）。ツールと権限フックは `mare.mode` を確認する前に登録し、親セッションでのみ実行すべき起動時処理はガードしてください:

```lua
apply = function(ctx)
  register_tools(ctx)

  if mare.mode == "child" then
    return
  end

  ctx:on("app/ready", start_parent_workflow)
end
```

これにより、親セッションの自動化処理はサブエージェントへ再帰することなく 1 度だけ実行され、サブエージェント側でもプロジェクトのツールと権限フックを受け取れます。

## テストする

- **再読み込み。** ファイルを編集し、このプラグインには `/reload tally`、すべてには `/reload` を実行します。読み込みに失敗したプラグインは、以前のバージョンのまま動き続けます。
- **状態の確認。** `/plugins` は、プラグインが有効かどうかを示し、失敗した場合はトレースバック付きでエラーを表示します。失敗はステータスラインにも `plugin tally failed · /reload` と表示されます。
- **Lua コンソール。** `/lua` は、実行中のセッションで Lua を実行します。たとえば `/lua mare.plugins.status("tally")` や `/lua mare.o.border` です。コードを指定しない場合は、複数行を受け付けるプロンプトが開きます。TUI にのみ存在し、RPC 経由では使えません。
- **ログ。** `ctx.logger:warn("...")` は、`~/.local/state/mare/log/` のログに書き込みます。`/debug` は最近の行を表示します。
- **TUI なしで。** ヘッドレスセッションでプラグインを読み込み、stderr を読みます。読み込めない定義は `mare: warning: plugin ...` と報告されます。

```sh
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocol_version":"3.3","client":{"name":"t"},"capabilities":{}}}' \
  '{"jsonrpc":"2.0","id":2,"method":"shutdown","params":{}}' | mare --rpc >/dev/null
```

空の設定に対してテストするには、先頭に `MARE_HOME=$(mktemp -d)` を付けます。

### `mare test` で自動テストを実行する

`mare test` は指定したパス (省略時は現在のディレクトリ。`.git`、`target`、`node_modules`、`snapshots` は除外) から `*_spec.lua` ファイルを探索し、組み込みの `mare.test` ハーネス (`require("mare.test")`) で実行します。

`t.host()` を使うと、本番と同じ Cordis ライフサイクルツリー・loader・イベントバス・コントラクト検証を備えた隔離テストホストを起動できます (必要に応じて `builtins` を読み込んだり、`host:provide(name, impl, opts?)` でコントラクト検証済みのモックサービスを差し込めます)。

`plugins/tally.lua` と並べて `tests/tally_spec.lua` を作成します。

```lua
local t = require("mare.test")

t.describe("tally", function()
  t.it("counts lines, words, and chars via text_stats", function()
    local host = t.host({ builtins = { "tools", "commands", "ui" } })
    local plugin = dofile("plugins/tally.lua")
    host:load(plugin, { warn_after = 25, show_in_status = false })
    t.expect.settled(host)
    t.expect.eq(host:state("tally"), "ACTIVE")

    local tool = assert(host:get("tools"):get("text_stats"))
    local res = tool.execute({ text = "alpha beta\ngamma" })
    t.expect.eq(res.content, "lines: 2\nwords: 3\nchars: 16")
    t.expect.snapshot(res.content, "text_stats_sample")

    host:dispose()
    t.expect.eq(host:get("tools"), nil)
  end)
end)
```

`host` は実際のプラグインライフサイクルを動かすため、依存欠如時の `"PENDING"` 状態、`host:provide(...)` によるコントラクト検証、`host:dispose()` 時のクリーンアップ、`host:reload(name, def, cfg)` の失敗ロールバックまで同じフィクスチャで検証できます。明示的に `dispose()` しなかったテストホストも、各 `t.it` ケース終了時に自動で破棄されます。

`tests/tally_spec.lua` にはスナップショット検証が含まれるため、初回は `-u` で基準スナップショットを作成して内容を確認したうえで、プラグインリポジトリのルートから通常のテストを実行します。

```sh
mare test -u tests/tally_spec.lua # 初回は snapshots/*.snap を作成・更新 (コミット前に内容を確認)
mare test                         # すべての *_spec.lua を探索し保存済みスナップショットと照合
mare test tests/tally_spec.lua    # 単一の spec ファイルを実行
mare test -f "text_stats"         # ケース名 (部分一致) で絞り込み
```

`expect.snapshot(value, name?)` は `<spec_dir>/snapshots/<spec_stem>__<name>.snap` にスナップショットを保存します。`-u` (`--update-snapshots`) を付けない場合、不一致があるとケースは失敗し比較用の `.snap.new` が書き出されます。終了コードは `0` (全件成功)、`1` (テスト失敗)、`2` (引数・探索・構文/ロードエラー) です。

mare リポジトリのチェックアウトで組み込みプラグインに取り組む場合、`just run` はデバッグビルドを起動し、起動のたびに `crates/mare-plugin/preset/plugins/*.lua` をディスクから読み込みます。ファイルを編集して `/reload` するだけで、再コンパイルは不要です。

## ローカル開発パッケージのワークフロー（同梱の `plugin-authoring` スキル）

mare には `plugin-authoring` スキルが同梱されており（`~/.local/share/mare/runtime/skills/plugin-authoring/SKILL.md` に展開され、`/skills` や `<available_skills>` に表示されます）、公開エントリーポイントだけを使ってローカル Lua プラグインツールを作成・読み込み・リロードする手順を案内します:

1. **承認済みのローカル開発パッケージを宣言する**: `~/.config/mare/init.lua`（または信頼済み `.mare/init.lua`）に設定します:

   ```lua
   mare.plugins.add {
     { dir = "~/code/my-tools" },
   }
   ```

2. **プラグインを書いてツールを登録する**: `~/code/my-tools/plugins/local_tagger.lua` に記述します:

   ```lua
   return {
     name = "local_tagger",
     inject = { "tools" },
     apply = function(ctx)
       ctx.tools:register("tag_text", {
         snippet = "Tag text with a versioned prefix",
         description = "Return the input text prefixed with a tag.",
         parameters = {
           type = "object",
           properties = { text = { type = "string", description = "Text to tag" } },
           required = { "text" },
         },
         side_effect = "read",
         execute = function(args)
           return { content = "v1:" .. tostring(args.text or "") }
         end,
       })
     end,
   }
   ```

3. **読み込んで次のリクエストで呼び出す**: `plugins` ツールを `{ action = "reload", name = "local_tagger" }` で呼び出します (または `/reload` を実行します)。承認後、mare はターンの終了時に再読み込みを行い (新しいファイルは完全な再読み込みになります)、結果を添えて新しいターンを開始して `tag_text` を呼び出せるようにします (`"v1:hello"`)。
4. **編集してリロードする**: `"v1:"` を `"v2:"` に変更し、`plugins` ツールを `{ action = "reload", name = "local_tagger" }` で呼び出します (または `/reload local_tagger` を実行します)。すでに読み込まれたプラグインの再読み込みは、エントリファイルと自身の `lua/` から `require` したモジュールを再読み込みし、そのモジュールを `require` しているプラグインはその後にリロードされます。キャッシュに残るのはコアモジュールだけです。再度 `tag_text` を呼び出し、`"v2:hello"` になることを確認します。
5. **リロード失敗時のロールバックを確認する**: `local_tagger.lua` に意図的な構文エラーを入れるか `apply()` 内でエラーを投げて `local_tagger` をリロードします。mare は開始されたターン・通知・`/plugins` に読み込みエラーを報告しつつ、直前に動作していた `v2` ツールを維持し（旧バージョン自体も再起動できない場合を除く）、ファイルを修正して再度リロードするまで後続のリクエストで `tag_text` を呼び出し続けられます。

## パッケージとして公開する

パッケージは git リポジトリです。プラグインを `plugins/` に置きます。

```
mare-tally/
  plugins/tally.lua
  mare-plugin.toml        # optional
```

```toml
# mare-plugin.toml
name = "mare-tally"
description = "Count tool calls per turn"
version = "0.1.0"
requires = ">=0.1"     # a mare older than this will not load the package
```

プッシュして、semver タグでリリースにタグを付けます。

```sh
git tag v0.1.0 && git push --tags
```

誰でも、`init.lua` で宣言して `mare plugin sync` を実行すればインストールできます。オプションはプラグイン名の下に指定します。

```lua
mare.plugins.add {
  { "you/mare-tally", opts = { tally = { warn_after = 10 } } },
}
```

1 つのリポジトリに複数のプラグインを含めることができ、ユーザーは `only = { "tally" }` でその一部だけを読み込めます。パッケージは `skills/`、`prompts/`、`themes/`、`types/` (Lua の型定義) を同梱することもできます。[パッケージ](../configure/packages.md) を参照してください。

### MCP サーバーを同梱する

パッケージは、ルートの `mcp.json` で MCP サーバーを提供できます。プラグインの有無は問いません。

```
mare-issues/
  mcp.json
  server/main.py
```

```json
{
  "mcpServers": {
    "issues": {
      "command": "python3",
      "args": ["${MARE_PACKAGE_ROOT}/server/main.py"],
      "env": { "ISSUES_TOKEN": "${ISSUES_TOKEN}" }
    }
  }
}
```

サーバーはパッケージのルートで起動し、`${MARE_PACKAGE_ROOT}` はそのディレクトリの絶対パスです。ユーザーは自分の `mcp.json` で、名前を指定して `tier` を変えたり無効にしたりできます。このファイルは `only` で選んだプラグインではなくパッケージ全体に適用されるため、目的が 1 つのパッケージにだけ置き、カタログのリポジトリには決して置かないでください。[MCP サーバー](../use/mcp.md#パッケージのサーバー) を参照してください。
