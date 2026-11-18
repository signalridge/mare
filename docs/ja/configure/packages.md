# パッケージ

mare.packages で git からプラグイン、テーマ、スキルをインストールします。宣言とバージョンの固定、ロックファイル、mare pkg コマンド、起動時の動作を扱います。

## パッケージを宣言する

`mare.packages` はリストを受け取ります。各エントリは文字列またはテーブルです。

```lua
-- ~/.config/mare/init.lua
mare.packages {
  "someone/mare-git-tools",                              -- newest semver tag, else the default branch
  { "someone/mare-extras", version = "^1.2" },           -- a semver range over the tags
  { "someone/monorepo:mare", only = { "tidy" } },        -- a subdirectory; load only some plugins
  { "git@example.com:team/internal-tools.git", branch = "main" },
  { dir = "~/code/my-plugin" },                          -- a local directory, never installed
  { import = "packages" },                               -- more declarations from lua/packages.lua
}
```

短い名前 `owner/repo` は、`pkg.url_format` オプション (既定は `https://github.com/%s.git`) で展開されます。完全なアドレス (URL、`ssh` アドレス、パス) も使えます。使われるトランスポートは `https`、`ssh`、`file` だけで、git がパスワードを尋ねることはありません。プレーンな `http://` と `git://` には `pkg = { allow_insecure = true }` が必要です。

テーブルエントリのフィールド:

| フィールド | 意味 |
|---|---|
| `[1]` | ソース。`owner/repo`、`owner/repo:subdir`、または git アドレス。 |
| `name` | 表示名。`[1]` がない場合は、これがソースになります。 |
| `only` | パッケージから読み込むプラグインの名前。残りは無視されます。 |
| `subdir` | リポジトリのサブディレクトリ (`owner/repo:subdir` と同じ)。 |
| `version`、`tag`、`branch`、`commit`、`rev` | チェックアウトする対象。後述。 |
| `pin` | `true`: `upgrade` はその位置のままにします。 |
| `submodules` | `false`: git サブモジュールを取得しません。 |
| `dir` | ローカルディレクトリ。そこから読み込まれ、インストールもロックもされません。 |
| `dependencies` | 先に読み込まれるパッケージ (文字列または完全なエントリ)。 |
| `enabled` | `false`、または真偽値を返す関数。無効なパッケージはインストールも読み込みもされず、ロックのエントリは残ります。 |
| `optional` | 他の場所でもそのパッケージが宣言されている場合にのみ、このエントリが有効になります。 |
| `opts` | プラグインごとの既定値 `{ pluginname = { ... } }`、またはそれを返す関数。 |
| `opts_extend` | `opts` 内のドット区切りパス。宣言をまたいでリストを置き換えるのではなく連結します。 |
| `init` | `function(pkg)`。パッケージのプラグインが読み込まれる前に実行されます。 |
| `config` | `function(pkg, opts)`。プラグインの読み込み後に実行され、`/reload` でも再度実行されます。 |
| `import` | さらに宣言を返す、`lua/` 配下のモジュール。 |

複数回宣言されたパッケージはマージされます。単一のフィールドは最後の値が優先され、`opts` は深くマージされ、`dependencies` と `only` は累積され、`enabled = false` が 1 つでもあれば無効になります。`opts` のオプションは `mare.plugin` の下に位置づけられ、`mare.plugin` で設定した値が常に優先されます。

```lua
mare.packages {
  {
    "someone/mare-extras",
    version = "^1.2",
    opts = { tidy = { max_lines = 80 } },
    config = function(pkg, opts)
      mare.log("info", pkg.name .. " ready")
    end,
  },
}
```

### 宣言を複数のファイルに分ける

`{ import = "packages" }` は、`lua/packages.lua`、`lua/packages/init.lua`、`lua/packages/*.lua` のすべてを読み込みます。各ファイルは宣言のリストを返します。インポートは最大 16 階層まで入れ子にでき、各モジュールは 1 回だけインポートされ、循環は警告付きでスキップされます。

```lua
-- ~/.config/mare/lua/packages/git.lua
return {
  "someone/mare-git-tools",
  { "someone/mare-extras", enabled = function() return mare.os ~= "windows" end },
}
```

## バージョンを固定する

次のフィールドのうち、最初に指定されたものが対象を決めます。順序は次のとおりです。

| フィールド | 対象 |
|---|---|
| `commit = "<sha>"` | そのコミット。`upgrade` が動かすことはありません。 |
| `tag = "v1.4.0"` | そのタグ。 |
| `branch = "main"` | そのブランチの先頭。 |
| `version = "^1.2"` | semver の範囲内で最も新しいタグ。 |
| `rev = "<ref>"` | 任意の git リビジョン。`rev = "=<sha>"` は厳密な固定です。 |
| なし | 最も新しい semver タグ。なければ既定のブランチ。 |

宣言を変更するまでパッケージをその位置に留めるには、`pin = true` を追加します。

## ロックファイル

`~/.config/mare/mare-lock.json` には、パッケージごとに、その URL、コミット、ロック時の制約、追跡しているブランチ、チェックアウトの内容ハッシュが記録されます。dotfiles と一緒にコミットすると、どのマシンでも同じパッケージが得られます。mare は各パッケージの処理が終わるたびに書き込むため、失敗したパッケージがあっても他の記録は失われません。解析できないロックファイルがあると、何も変更せずにすべての `mare pkg` コマンドが停止します。ファイルを修正するか、削除して `mare pkg upgrade` を実行してください。

チェックアウトは `~/.local/share/mare/packages/<host>/<path>` にあります。

## コマンド

| コマンド | 動作 |
|---|---|
| `mare pkg sync` | 足りないパッケージを、ロックされたコミットでインストールします。`init.lua` の制約が変わった場合は、再解決します。 |
| `mare pkg upgrade [name]` | パッケージ (または 1 つ) を、制約が許す最も新しいリビジョンに移し、新しいコミットを一覧表示して、ロックを書き換えます。厳密な固定はそのままです。 |
| `mare pkg restore` | すべてのパッケージを、ロックされたコミットでチェックアウトします。ロックは変更されません。 |
| `mare pkg list` | 宣言されたパッケージを状態とともに一覧表示します。 |
| `mare pkg clean` | 宣言されなくなったチェックアウトと、古いロックのエントリを削除します。 |

```sh
mare pkg sync
mare pkg upgrade someone/mare-extras
mare pkg list
```

取得は並列で実行され (`pkg.concurrency`、既定は 8)、各 git 操作にはタイムアウトがあり (`pkg.timeout`、既定は 120 秒)、Ctrl-C で取り消せます。ローカルに編集があるチェックアウトには印が付き、`clean` が削除することはありません。これらのコマンドが読み取るのはユーザーの `init.lua` だけで、プロジェクトの `init.lua` は読みません。

TUI 内では、`/pkg` が、すべてまたは 1 つのパッケージに対する同じ操作に加え、ログと差分のビュー、カタログ化されたパッケージのオンとオフを切り替える Extras タブ (`~/.config/mare/extras.json` に保存) を備えたパネルを開きます。各行の状態も報告されます。インストール済み、ロックより遅れている、または進んでいる、ローカルの変更、欠落、無効、ローカルディレクトリ、または未読み込みとその理由です。`pkg` のオプションは [オプション](options.md) にあります。

初めて対話モードで開くと、mare は公式 extras カタログの取得と任意のプラグインの選択を提案します。最初から選択されている項目はありません。スキップして後から `/pkg` → Extras で選ぶこともできます。`mare.plugin("onboarding", { extras = false })` で案内を無効にできます。`extras.json` がない場合は、`state.json` の `onboarding.extras` を削除すると再び案内されます。

```lua
mare.setup {
  pkg = { url_format = "https://git.example.com/%s.git", timeout = 60, concurrency = 4 },
}
```

## 起動と再読み込み

起動時、プラグインを読み込む前に、mare は足りない宣言済みのパッケージをロックされたコミットでインストールし、進行状況を TUI に表示します。その後、各パッケージの `init` フックを実行し、インストール済みの各パッケージのプラグインを依存関係の順に読み込み、最後に各パッケージの `config` フックを実行します。

有効なパッケージがまだ利用できない場合 (オフラインやアドレスの誤りでインストールされていない、`mare-pkg.toml` がより新しい mare を要求している)、または `init` や `config` のフックが失敗した場合、修復できるよう mare はそのまま起動しますが、モデルへのリクエストは理由とともに拒否されます。たとえば `required packages unavailable: ... run /pkg to install them, then /reload` です。完全な `/reload` が成功すると、ブロックは解除されます。内容がロックのハッシュと一致しなくなったチェックアウトは、起動時の問題として報告され、`mare pkg restore` で修正します。パッケージ由来のプラグインが失敗した場合も同様にリクエストがブロックされます。一方、自分の `plugins/` ディレクトリのプラグインが失敗しても、`required = true` を宣言していない限り、警告にとどまります。

パッケージの変更 (同期、アップグレード、`init.lua` の編集) は `/reload` で反映されます。新しいパッケージはインストールされて開始され、削除されたものはアンロードされ、`config` フックが再度実行されます。mare はディスク上で `init.lua` や `extras.json` が変更されたことにも気づき、`/reload` を実行するよう知らせます。

`--no-plugins` と `--clean` は、パッケージを完全にスキップします。

## パッケージの内容

| ディレクトリ | 読み込み元 |
|---|---|
| `plugins/` | プラグインローダー: `name.lua` または `name/init.lua` ファイル。[プラグイン](../extend/plugins.md) を参照。 |
| `skills/`、`prompts/` | コンテキスト: スキルとプロンプトテンプレート。 |
| `themes/` | テーマファイル。[外観](ui.md) を参照。 |
| `types/` | LuaLS の定義。エディター向けにミラーされます。 |

ルートの任意の `mare-pkg.toml` では、`requires = ">=0.4"` (より新しい mare を必要とするパッケージは読み込まれません)、`dependencies`、`name`、`description`、`version` を設定できます。自作のパッケージを公開するには、これらのディレクトリを持つリポジトリをプッシュし、`v1.0.0` のような semver タグでリリースにタグを付けます。レイアウトは [プラグインを書く](../extend/writing-a-plugin.md) に示されています。
