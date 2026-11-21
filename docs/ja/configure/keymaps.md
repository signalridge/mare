# キーバインド

mare.keymap でキーを割り当て、削除します。キー表記、コンテキストと条件、keys の省略記法、Lua アクション、既定のバインドを扱います。

## キーを割り当てる

`mare.keymap.set(context, key, action, opts)` は、`context` の中の `key` をアクションに割り当てます。アクションは、組み込みアクションの名前、Lua アクションの名前、または Lua 関数です。

```lua
-- ~/.config/mare/init.lua
mare.keymap.set("editor", "<C-o>", "transcript", { desc = "open the transcript" })

mare.keymap.set("editor", "<M-n>", function()
  ui.notify("hello from a key")
end, { desc = "say hello" })
```

`opts` では次を指定できます。

| フィールド | 意味 |
|---|---|
| `desc` | `/hotkeys` と `?` のヘルプに表示されるテキスト。 |
| `unique` | `true` のとき、そのコンテキストでキーがすでに割り当てられていればエラーにします。無効化（`false`）では無視されます。 |
| `when` | 述語、または述語のリスト。すべてが成り立つ間だけ、バインドがキーを受け取ります。無効化（`false`）には条件を付けられません。 |

`set` はハンドルを返します。`handle:remove()` で、そのバインドを取り消せます。

バインドはキーごとに積み重なります。読み込み順に関係なく、プラグインのバインドよりユーザーの `init.lua` が、さらにプロジェクトの `.mare/init.lua` が優先されます。同じレイヤーでは登録順を保ち、参照時は上から順に一致を試します。削除すると下のバインドが戻り、一番下にはエディター自身の処理があります。

## キー表記

次の表記はすべて同じキーを表し、`<C-t>`、`C-t`、`Ctrl+T`、`ctrl+t` は `ctrl+t` に正規化されます。

| 書き方 | 意味 |
|---|---|
| `<C-t>`、`ctrl+t`、`C-t` | Ctrl+T |
| `<M-CR>`、`alt+enter` | Alt+Enter |
| `<S-Tab>`、`shift+tab` | Shift+Tab |
| `<Esc>`、`<Space>`、`<Up>`、`<F5>` | Escape、Space、Up、F5 |

修飾キー: `ctrl` (`c`、`control`)、`alt` (`m`、`meta`、`opt`、`option`)、`shift` (`s`)、`super` (`cmd`、`command`、`win`)。名前付きのキー: `esc`、`enter` (`return`、`cr`)、`tab`、`backspace` (`bs`)、`delete` (`del`)、`insert`、`up`、`down`、`left`、`right`、`home`、`end`、`pageup` (`pgup`)、`pagedown` (`pgdn`)、`space`、`f1` から `f12`。1 文字はそのまま、その文字を表します。

キーシーケンスは、1 つの文字列に複数のキーを並べたものです。`"<C-x>g"`、`"<C-x> g"`、`"ctrl+x g"` は同じです。最初のキーを押すと、mare は続きの候補を表示します。シーケンスは `editor`、`transcript` とそのサブコンテキストで使えます。

```lua
mare.keymap.set("editor", "<C-x>t", "transcript", { desc = "transcript (chord)" })
```

どのキーが mare に届くかは、そもそもターミナルによって異なります。`mare doctor` は Windows Terminal での Alt+Enter のような既知の競合を説明します。また、[オプション](options.md) の `key_conflicts` と `terminal_caps` オプションで、mare が把握している内容を拡張できます。

## コンテキスト

キーは、フォーカスと状態によって決まる検索チェーンに沿って解決されます。

| コンテキスト | 検索チェーン | 適用される場所 |
|---|---|---|
| `global` | `global` | `editor` と `transcript` が共有する非モーダルのフォールバック。 |
| `text` | `text` | テキスト入力欄 (`editor`、`input`) が共有する行編集コンテキスト。 |
| `editor` | `editor` → `text` → `global` | プロンプトの入力欄。 |
| `editor.completion`、`editor.queue`、`editor.history`、`editor.selection` | サブコンテキスト → `editor` → `text` → `global` | 補完メニュー表示中、キュー選択・編集中、履歴閲覧中、マウス選択中に有効。 |
| `input` | `input` → `text` | `mare.ui.input` の入力ダイアログ (行編集キーは `text` にフォールバック)。 |
| `transcript` | `transcript` → `global` | トランスクリプトのオーバーレイ (`Ctrl+T`) と、サブエージェントのビューのようにプラグインが開くビュー。 |
| `transcript.search` | `transcript.search` → `transcript` → `global` | トランスクリプトで `/` 検索を入力中に有効 (印字可能文字は `transcript` や `global` より先に検索語へ追加されます)。 |
| `select` | `select` | 選択ダイアログ (`mare.ui.select`)。キーシーケンスを利用できます。 |
| `select.vim` | `select.vim` → `select` | `vim = true` で開いた選択ダイアログで検索入力中でないときに有効。 |
| `select.search` | `select.search` → `select` | 選択ダイアログで `/` 検索を入力中に有効 (印字可能文字は `select` より先にフィルターへ追加されます)。 |
| `confirm` | `confirm` | 確認ダイアログ (`mare.ui.confirm`)。 |
| `help` | `help` | キーヘルプのモーダル (`?`)。 |
| `info` | `info` | スクロール可能な情報オーバーレイ (`mare.ui.overlay`)。 |

印字可能文字のルール: チェーンに `text` が含まれ、`Ctrl` / `Alt` を伴わない印字可能文字が押された場合、検索は `text` の後で止まります (`global` のバインドに入力を奪われません)。

`context` はリストでも構いません: `mare.keymap.set({ "editor", "transcript" }, "<F2>", "redraw")`。プラグインは `mare.keymap.context(name, { parent })` でサブコンテキストを宣言できます (`name` は `parent .. "." .. seg`、`seg` は `^[a-z][a-z0-9_-]*$` に一致)。`handle:remove()` でそのコンテキスト、子孫、バインドをすべて削除します。未知のコンテキスト名はエラーです。インストール画面と起動エラー画面はキーマップを経由しません。

## 予約キー

`Ctrl+C` はコアの予約キーで、バインドや解除はできません。最上位のフォーカスに作用します。

| フォーカス | 動作 |
|---|---|
| モーダル | 閉じて理由 `interrupted` を返します。Esc などの通常のキャンセルは `cancelled` です。 |
| 待機中のプレフィックスまたは補完 | プレフィックスを取り消すか、補完メニューを閉じます。 |
| トランスクリプトまたはプラグインビュー | 入力中の検索を取り消し、それ以外ではビューを閉じます。 |
| 入力欄 | 選択範囲のコピー、下書きの消去、作業の中断、または 2 回目の押下で終了します。 |

## 条件

`when` を使うと、1 つのキーに異なる動作をさせられます。述語は固定で、プラグインから追加することはできません。名前の前に `!` を付けると否定になります。

| 述語 | 真になる条件 |
|---|---|
| `editor_empty` | 入力欄にテキストがない。 |
| `completion_open` | 補完メニューが開いている。 |
| `paste_burst` | 高速に連続したキー入力が貼り付けとして扱われている。 |
| `working` | エージェントが実行中。 |

```lua
-- F6 queues a follow-up, but only while the agent is busy
mare.keymap.set("editor", "<F6>", "follow-up", { when = "working" })

-- "?" opens the key help only on an empty input
mare.keymap.set("editor", "?", "keymap-help", { when = { "editor_empty", "!completion_open" } })
```

## アクション

文字列のアクションは、コアアクション、次に名前付きの Lua アクションの順で検索されます。登録されていないアクションはキーを次のバインドまたはエディターに渡します。コアアクションは対応コンテキストを持ち、対応外のコンテキストへの割り当てはエラーになります。`mare.keymap.actions()` で登録済みアクション一覧を取得できます。

`editor` コンテキストのコアアクション:

| アクション | 動作 |
|---|---|
| `interrupt` | 補完を閉じる、または実行中の作業を停止します。アイドル時に 2 回押すと巻き戻しピッカー。 |
| `quit-if-empty` | 入力が空のとき、終了します。 |
| `quit` | 終了します。 |
| `transcript` | トランスクリプトのオーバーレイを開きます。 |
| `toggle-expand` | ツール出力をコンパクト表示と展開表示で切り替えます。 |
| `steer` | 入力を実行中のターンに送ります。 |
| `follow-up` | 現在のターンの後に実行されるよう、入力をキューに入れます。 |
| `history-search` | 入力履歴を検索します。 |
| `external-editor` | エディターで入力を編集します。 |
| `paste-image` | クリップボードの画像を貼り付けます。 |
| `complete` | `@file` や `/command` を補完します。 |
| `newline` | 改行を挿入します。 |
| `redraw` | 画面を再描画します。 |
| `suspend` | mare を一時停止します (Windows では不可)。 |
| `select-mode` | マウスでライブ領域のテキストを選択します。 |
| `keymap-help` | すべてのバインドを検索できる一覧を開きます。 |
| `editor.submit` | 入力を送信します (直前が `\` なら改行を挿入)。 |

`text` コンテキスト (`editor` と `input` が共有) の行編集アクションは、`text.newline`、`text.left`、`text.right`、`text.word_left`、`text.word_right`、`text.line_start`、`text.line_end`、`text.up`、`text.down`、`text.delete_back`、`text.delete_word_back`、`text.delete_forward`、`text.delete_word_forward`、`text.kill_line_start`、`text.kill_line_end`、`text.yank`、`text.yank_pop`、`text.undo` です。

`input` コンテキストのダイアログアクションは、`input.accept` (入力を確定) と `input.cancel` (`cancelled` で閉じる) です。

`transcript` コンテキストのアクションは、`view.close`、`view.back`、`view.up`、`view.down`、`view.page_up`、`view.page_down`、`view.top`、`view.bottom`、`view.search`、`view.copy`、`view.next_match`、`view.prev_match` です。

モーダルコンテキストのアクションと既定キー (`keymap-default` が登録):
- `select` (`select.vim` は `k`/`j`/`g`/`<S-g>`/`l`/`h` を追加): `select.up` (`<Up>`)、`select.down` (`<Down>`)、`select.page_up` (`<PageUp>`)、`select.page_down` (`<PageDown>`)、`select.top` (`<Home>`)、`select.bottom` (`<End>`)、`select.accept` (`<CR>`)、`select.back` (`<Esc>`)、`select.search` (`/`)、`select.tab_next` (`<Tab>`、`<Right>`、`]`)、`select.tab_prev` (`<S-Tab>`、`<Left>`、`[`)、`select.help` (`?`)、`select.preview_up`/`down`/`page_up`/`page_down`/`top`/`bottom` (`<S-Up>`/`<S-Down>`/`<S-PageUp>`/`<S-PageDown>`/`<S-Home>`/`<S-End>`)、`select.body_up`/`down`/`page_up`/`page_down`/`top`/`bottom` (`<C-Up>`/`<C-Down>`/`<C-PageUp>`/`<C-PageDown>`/`<C-Home>`/`<C-End>`)。
- `confirm`: `confirm.yes` (`y`、`<S-y>`)、`confirm.no` (`n`、`<S-n>`)、`confirm.toggle` (`<Left>`、`<Right>`、`<Tab>`、`<S-Tab>`、`h`、`l`)、`confirm.accept` (`<CR>`)、`confirm.cancel` (`<Esc>`、`q`)、`confirm.scroll_up`/`scroll_down`/`page_up`/`page_down`/`top`/`bottom` (`<Up>`/`k`、`<Down>`/`j`、`<PageUp>`、`<PageDown>`、`<Home>`、`<End>`)。
- `help`: `help.up` (`<Up>`)、`help.down` (`<Down>`)、`help.accept` (`<CR>`)、`help.cancel` (`<Esc>`)。
- `info`: `info.up` (`<Up>`、`k`)、`info.down` (`<Down>`、`j`)、`info.page_up` (`<PageUp>`)、`info.page_down` (`<PageDown>`、`<Space>`)、`info.top` (`<Home>`)、`info.bottom` (`<End>`)。

プラグインはさらにアクションを追加します。組み込みの `copy` プラグインは、既定のキーを持たない `copy.last` を定義します。`agents` プラグインは `agents`、`agents.back`、`agents.prev`、`agents.next` を定義します。

```lua
mare.keymap.set("editor", "<M-c>", "copy.last", { desc = "copy the last response" })
```

### Lua アクション

`mare.keymap.action(name, fn, opts)` は名前付きのアクションを登録します。これにより、ユーザーは名前で再割り当てでき、ヒントもそのキーを見つけられます。`fn(ev)` は `{ key, context }` を受け取ります。最初の yield まで即座に実行されるため、何かを待つ前に判断してください。ちょうど `false` を返すと辞退となり、キーは下にあるバインドと検索チェーンへ、次にエディターへと渡ります。それ以外の結果は、キーを受け取ったことになります。

`opts.keys` ではコンテキストごとに既定キーを指定します。値はキー文字列、`{ key = "<F5>", when = "working" }` のようなレコード、または文字列とレコードのリストです。単一レコードには文字列の `key` が必要で、空のテーブルはキーなしを表します。アクションを解除すると既定バインドも解除されます。

```lua
mare.keymap.action("greet", function(ev)
  if ev.context ~= "editor" then return false end   -- decline: the key falls through
  ui.notify("pressed " .. ev.key)
end, { desc = "show the key that ran this action" })

mare.keymap.set("editor", "<M-d>", "greet")
```

`set` に直接渡した関数も、同じように動作します。

## keys の省略記法

`mare.setup { keys = { ... } }` は、テーブルからエディターのキーを割り当てます。値が `false` または `"none"` の場合、それ以前にプラグインレイヤーで登録されたバインド（`keymap-default` や `commands` など）を無効にします。後から読み込まれるプラグインを無効にするには、`init.lua` で `mare.keymap.set` を使ってください。

```lua
mare.setup {
  keys = {
    ["<C-o>"] = "transcript",
    ["<M-p>"] = false,          -- free Alt+P (the model picker's default key)
  },
}
```

1 つのキーを、異なるアクションで 2 通りに書く (`"<C-o>"` と `"ctrl+o"`) とエラーになり、どちらも割り当てられません。`editor` 以外のコンテキスト、`when`、関数が必要な場合は `mare.keymap.set` を使ってください。

## バインドの削除と確認

| 呼び出し | 動作 |
|---|---|
| `mare.keymap.set(context, key, false)` | 呼び出し元のレイヤー以下とチェーン後続コンテキストにある、このコンテキストのキーのバインドを無効にします。返されたハンドルを削除すると解除されます。 |
| `mare.keymap.del(context, key)` | 呼び出し元のレイヤーにある `context` 内の `key` の最も新しいバインドだけを削除します。下にあったものが戻ります。 |
| `mare.keymap.context(name, { parent })` | `parent` の下にプラグイン用サブコンテキストを宣言します。`handle:remove()` で子孫とバインドごと削除します。 |
| `mare.keymap.remove(handle)` | `set` の呼び出しが返したバインドを削除します。 |
| `mare.keymap.list()` | 各コンテキストの無効化されていないキーの最上位のバインドを `{ key, context, desc, action, when }` として返します。 |
| `mare.keymap.hint(action, context)` | `context` がフォーカスのとき `action` を起動できるキーを返します (project > user > runtime、同層内は登録順)。 |
| `mare.keymap.actions()` | 登録済みのコアアクションと Lua アクション (`{ name, desc, contexts, core, essential }`)。 |

```lua
mare.keymap.set("editor", "<C-z>", false) -- disable suspend
```

`/hotkeys` は TUI で同じ一覧を表示します。入力が空のときに `?` を押すと、検索できる一覧が開きます。`init.lua` で行ったバインドは、`/reload config` で破棄され、作り直されます。

必須アクション (`editor.submit`、`input.accept`、`input.cancel`) にキーが割り当てられていない場合 (`keymap-default` 無効化や明示的な解除など)、暗黙に既定キーを復活させず、`/hotkeys` の `No key` と `mare doctor` の警告で報告します。

## 既定のバインド

コアアクションの既定キーは組み込みプラグイン `keymap-default` が登録します。`mare.plugin("keymap-default", { enabled = false })` でこの既定キーをすべて無効にできます。他のプラグインが登録したキーは変わらず、予約キー `Ctrl+C` もそのまま使えます。

エディターコンテキスト:

| キー | アクション |
|---|---|
| `Enter` | `editor.submit` |
| `Esc` | `interrupt` |
| `Ctrl+D` | `quit-if-empty` |
| `Ctrl+O` | `toggle-expand` |
| `Ctrl+T` | `transcript` |
| `Ctrl+S` | `steer` |
| `Alt+Enter` (Windows では `Ctrl+Q` も) | `follow-up` |
| `Ctrl+R` | `review` プラグインのレビュービューアー。その下に `history-search` があります。 |
| `Ctrl+G` | `external-editor` |
| `Ctrl+V` (Windows では `Alt+V`) | `paste-image` |
| `Tab` | `complete` |
| `Ctrl+L` | `redraw` |
| `Ctrl+Z` | `suspend` |
| `Ctrl+B` | コマンドの実行中は `tools` プラグインの `background`、それ以外はカーソルを左へ |
| `Alt+S` | `select-mode` |
| `?` | `keymap-help`。入力が空のときのみ |
| `Left` | サブエージェントの一覧を開く。入力が空のときのみ (`agents` プラグイン) |
| `Alt+P` | モデルピッカー (`commands` プラグインのオプション `model_picker_key`) |
| `Alt+M` | 次のお気に入りのモデル (`model_cycle_key`) |
| `Alt+,` と `Alt+.` | 推論の強度を下げる、上げる (`effort_down_key`、`effort_up_key`) |

`text` コンテキスト (`editor` と `input` 共用):

| キー | アクション |
|---|---|
| `Shift+Enter`、`Alt+Enter`、`Ctrl+J` | `text.newline` |
| `Left`、`Ctrl+B` / `Right`、`Ctrl+F` | `text.left` / `text.right` |
| `Ctrl+Left`、`Alt+Left`、`Alt+B` / `Ctrl+Right`、`Alt+Right`、`Alt+F` | `text.word_left` / `text.word_right` |
| `Home`、`Ctrl+A` / `End`、`Ctrl+E` | `text.line_start` / `text.line_end` |
| `Up`、`Ctrl+P` / `Down`、`Ctrl+N` | `text.up` / `text.down` |
| `Backspace`、`Ctrl+H` / `Ctrl+Backspace`、`Alt+Backspace`、`Ctrl+W` | `text.delete_back` / `text.delete_word_back` |
| `Delete`、`Ctrl+D` / `Ctrl+Delete`、`Alt+Delete`、`Alt+D` | `text.delete_forward` / `text.delete_word_forward` |
| `Ctrl+U` / `Ctrl+K` | `text.kill_line_start` / `text.kill_line_end` |
| `Ctrl+Y` / `Alt+Y` | `text.yank` / `text.yank_pop` |
| `Ctrl+Z`、`Ctrl+_` | `text.undo` |

`input` ダイアログコンテキスト:

| キー | アクション |
|---|---|
| `Enter` | `input.accept` |
| `Esc` | `input.cancel` |

これらのキーのいくつかはプラグインのオプションです。`mare.plugin` で変更します。`model_picker_key`、`model_cycle_key`、review の `key` を `""` に設定すると、そのキーは割り当てなしになります。

```lua
mare.plugin("commands", { model_picker_key = "<M-o>", model_cycle_key = "" })
mare.plugin("review", { key = "<C-y>" })
mare.plugin("agents", { keys = { open = "<M-a>" } })
```

トランスクリプトコンテキスト:

| キー | アクション |
|---|---|
| `Ctrl+T`、`q` | `view.close` |
| `Esc` | `view.back` (先に検索を解除) |
| `k`、`Up` / `j`、`Down` | `view.up` / `view.down` |
| `b`、`PageUp` / `Space`、`f`、`PageDown` | `view.page_up` / `view.page_down` |
| `g`、`Home` / `Shift+G`、`End` | `view.top` / `view.bottom` |
| `/` | `view.search` |
| `n` / `Shift+N` | `view.next_match` / `view.prev_match` |
| `y` | `view.copy` |
| `Esc`、`Alt+Left`、`Alt+Right` | サブエージェントのビューで、一覧に戻る、前へ、次へ |
