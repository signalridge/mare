# スキルとプロンプトテンプレート

スキルは `SKILL.md` 形式で手順をまとめ、必要なときだけ読み込みます。プロンプトテンプレートは Markdown ファイルを引数展開付きの `/command` に変換します。

## スキル

スキルは、YAML フロントマターと Markdown の手順を書いた `SKILL.md` を含むディレクトリです。

```text
~/.config/mare/skills/release-notes/SKILL.md
```

```markdown
---
name: release-notes
description: Draft release notes from commits since the last tag. Use when asked to prepare a release.
argument-hint: "[tag]"
---

1. Run `git describe --tags --abbrev=0` to find the previous tag.
2. Group commits since that tag by area.
3. Write the draft in `RELEASE_NOTES.md`.
```

システムプロンプトに入るのは、各スキルの `name`、`description`、ファイルパスだけです。タスクが `description` に一致すると、モデルは `read` ツールで `SKILL.md` 本文を読み込みます。各 `description` はプロンプトに入るときに 1024 文字までに切り詰められ、一覧全体はモデルのコンテキストウィンドウのごく一部（ウィンドウが不明なときは約 8000 文字）に収められます。一覧がこの予算を超えると、長い `description` から順に省かれます。各スキルの名前と場所は常に残り、省いた数は `/skills` と `mare doctor` に表示されます。

### 探索順とプロジェクトの信頼

`context` プラグインは次のディレクトリを上から順にスキャンします。同じ `name` を持つスキルが複数ある場合は、最初に見つかったものが使われます。

| 順序 | ディレクトリ | スコープ | プロジェクト信頼 |
|---|---|---|---|
| 1 | `~/.config/mare/skills/` | ユーザー | 不要 |
| 2 | `~/.agents/skills/` | ユーザー (エージェント間で共有) | 不要 |
| 3 | `.mare/skills/` | プロジェクトリソースルート (`.git` までの直近の `.mare/` または `.mcp.json`) | 必要 |
| 4 | `.agents/skills/` | `mare.project.root` がある場合はそのルートに対して解決。ない場合は作業ディレクトリから `.git` 境界まで遡って最寄りを探索（リポジトリ外では作業ディレクトリのみ） | 必要 |
| 5 | `<package>/skills/` | インストール済み[パッケージ](../configure/packages.md) | 不要 |
| 6 | `~/.local/share/mare/runtime/skills/` | mare に同梱されたスキル（例: `plugin-authoring`） | 不要 |

検索パスは `init.lua` の `skill_dirs` で変更します。Mare リソースルートがある場合、相対パスは `mare.project.root` から解決されます。ない場合、`.mare` 以外の相対パスは作業ディレクトリから `.git` 境界まで遡って探します（リポジトリ外では作業ディレクトリのみ）。すべての相対プロジェクトディレクトリには[プロジェクトの信頼](permissions.md#プロジェクトの信頼) が必要です。同名の場合、ユーザー、プロジェクト、パッケージのスキルが同梱スキルより優先されます。

```lua
mare.plugin("context", {
  skill_dirs = { "~/.config/mare/skills", "~/.agents/skills", ".mare/skills", ".agents/skills" },
})
```

ディレクトリを消さずに特定のスキルだけを隠すには、その `name` を `disabled_skills` に書きます。同梱スキル、パッケージのスキル、共有の `~/.agents/skills` のスキルにも使えます。無効にしたスキルはシステムプロンプトから外れ、`/skill:<name>` コマンドもなくなります。そのスキルが隠していた同名スキルも表示されません。

```lua
mare.plugin("context", { disabled_skills = { "plugin-authoring" } })
```

> Mare リソースルート（`.mare/` または `.mcp.json`）がある場合も、起動時の信頼プローブは `.git` 境界まで親ディレクトリを確認します。そのため祖先の `.agents/skills/` で信頼確認が表示されることがありますが、スキルローダーは `mare.project.root` で解決したプロジェクトディレクトリだけをスキャンします。

### フロントマターのフィールドと検証

| フィールド | 必須 | 動作 |
|---|---|---|
| `name` | 任意 | 省略時はディレクトリ名になります。小文字 `a-z`、`0-9`、ハイフン (`-`) で 64 文字までです。 |
| `description` | 必須 | モデルと `/skills` に表示されます。`description` がないスキルは読み込まれません。最大 1024 文字です。超えると警告が出て、プロンプトでは切り詰められます。 |
| `argument-hint` | 任意 | `/` 補完メニューで `/skill:<name>` の横に表示されます。 |
| `disable-model-invocation` | 任意 | `true` にするとシステムプロンプトから除外され、ユーザーが `/skill:<name>` を実行するか `$<name>` で指定したときだけ動きます。 |
| `compatibility` | 任意 | 500 文字まで検証され、超過すると警告が出ます。 |
| `allowed-tools` | 任意 | パースされますが、mare 側でのツール制限としては強制されません。 |

名前や文字数の問題は警告として記録され、起動は止まりません。スキップされたスキルや警告は `/skills` や `mare doctor` で確認できます。

### スキルを手動で実行する

読み込まれたスキルはスラッシュコマンドとして呼び出せます。引数を渡すと指示文の末尾に追記されます。

```text
/skill:release-notes v0.2.0
```

引数なしで `/skills` を実行すると、検索可能なスキル一覧が開き、スキャン時の警告も表示されます。mare は各プロンプトの送信前に `SKILL.md` の更新時刻とファイルサイズを確認し、変更があればキャッシュされたシステムプロンプトを作り直します。`/skill:` とプロンプトテンプレートのコマンドも同じ変更に追従します。ディスク上で追加・削除されたスキルやテンプレートは、現在のターンの終了後 (または `/skills` を開いたとき) に現れたり消えたりし、コマンドは実行のたびにファイルを読み直します。

### メッセージのどこでもスキルを指定する

メッセージのどこかに `$<name>` と書くと、そのスキルの指示がメッセージと一緒に送られます。

```text
check $release-notes before tagging, then follow $changelog
```

指定 (メンション) は、メッセージの先頭または空白の直後にある `$` と、それに続く英字・数字・`_`・`-` の並びです。名前はそれ以外の最初の文字で終わるため、`$release-notes.` も `$release-notes,` も `release-notes` を指し、`$release-notes-v2` は別の名前になります。有効なスキルの名前と完全に一致するものだけが対象で、`$HOME`、`$5`、`a$release-notes`、どのスキルにも一致しない名前は書いたまま残ります。あなたの文章はそのまま送られ、指定された各スキルの指示が最初に出てきた順に 1 回ずつその後に続きます。スキル自身の指示の中にある指定は展開されません。

`/skill:<name>` の後ろのテキストや、プラグインで予約したプロンプトでも指定が使えます。peer や信頼されていない送信元からのメッセージでは、この方法でスキルが読み込まれることはありません。

名前に英字・数字・`_`・`-` 以外の文字 (ドット、空白、コロンなど) を含むスキルは指定できません。`/skill:<name>` で読み込んでください。

TUI では、シェルモード以外で単語の先頭に `$` を入力すると、指定できるスキルのあいまい補完が開きます。`Tab` または `Enter` で挿入し、`Esc` で閉じます。

## プロンプトテンプレート

`~/.config/mare/prompts/` または `.mare/prompts/` に Markdown ファイルを置くと、ファイル名 (`.md` なし) をコマンド名とするスラッシュコマンドが登録されます。インストール済みパッケージの `prompts/` にあるテンプレートも読み込まれます。

コマンド名が重複した場合、プロジェクトのテンプレートがユーザー設定を上書きし、ユーザー設定がパッケージを上書きします。組み込みコマンドや `/review` などのプラグインコマンドは上書きできません。

```markdown
---
description: Review staged changes before committing
argument-hint: "[focus]"
---
Inspect the output of `git diff --staged`.
Focus on: ${@:-correctness, edge cases, and tests}.
```

これを `~/.config/mare/prompts/review-staged.md` に保存すると、次のように使えます。

```text
/review-staged concurrency and error paths
```

### 引数の展開

テンプレートはシェル風のクォート (たとえば `"error paths"`) と次のプレースホルダーに対応しています。

| プレースホルダー | 展開結果 |
|---|---|
| `$1`–`$9` | 1 桁の位置引数 (未指定時は空文字。裸の `$10` は `$1` とリテラル `0` に展開されます) |
| `$@`, `$ARGUMENTS` | 全引数をスペース区切りで連結した文字列 |
| `${N:-default}` | `N` 番目の位置引数 (`${10:-fallback}` のような複数桁に対応)、空または省略時は `default` |
| `${@:-default}` | 全引数、引数がない場合は `default` |
| `${@:N}` | `N` 番目以降のすべての引数 (複数桁に対応) |
| `${@:N:L}` | `N` 番目から最大 `L` 個の引数 (複数桁に対応) |

テンプレートディレクトリを変更するには `init.lua` で `prompt_dirs` を指定します。

```lua
mare.plugin("context", {
  prompt_dirs = { "~/.config/mare/prompts", ".mare/prompts" },
})
```

`prompt_dirs` の相対パスは、プロジェクトが `mare trust` で信頼された後にのみ読み込まれます。

## 関連項目

- [コンテキストと指示ファイル](context.md): `AGENTS.md`、`SYSTEM.md`、`APPEND_SYSTEM.md` の読み込み順
- [パッケージ](../configure/packages.md): git パッケージ経由でのスキルやテンプレートの配布
- [権限とサンドボックス](permissions.md#プロジェクトの信頼): プロジェクト信頼の保存方法と検証
