# インストール

mare は GitHub のリリースアーカイブからインストールするか、ソースからビルドします。その後 `mare init` と `mare doctor` を実行してセットアップを確認します。

## 対応プラットフォーム

リリースアーカイブは 6 つのターゲット向けにビルドされます (`.github/workflows/release.yml`)。

| プラットフォーム | ターゲット | アーカイブ |
| --- | --- | --- |
| macOS、Apple シリコン | `aarch64-apple-darwin` | `.tar.gz` |
| macOS、Intel | `x86_64-apple-darwin` | `.tar.gz` |
| Linux、x86-64 (glibc) | `x86_64-unknown-linux-gnu` | `.tar.gz` |
| Linux、ARM64 (glibc) | `aarch64-unknown-linux-gnu` | `.tar.gz` |
| Windows、x86-64 | `x86_64-pc-windows-msvc` | `.zip` |
| Windows、ARM64 | `aarch64-pc-windows-msvc` | `.zip` |

mare は Windows を含むすべてのプラットフォームで、XDG 形式のディレクトリにファイルを置きます ([mare が使うファイル](#mare-が使うファイル) を参照)。

## リリースアーカイブからインストールする

リリースは GitHub の `signalridge/mare` リポジトリで公開されます。各タグ `vX.Y.Z` には、ターゲットごとのアーカイブとチェックサムファイルが 1 つずつあります。

```
mare-vX.Y.Z-<target>.tar.gz
mare-vX.Y.Z-<target>.tar.gz.sha256
```

Windows のアーカイブは `mare-vX.Y.Z-<target>.zip` と `mare-vX.Y.Z-<target>.zip.sha256` です。

各アーカイブには、アーカイブと同じ名前 (拡張子なし) のディレクトリが 1 つ入っています。その中に `mare` バイナリ (Windows では `mare.exe`) と、Lua 型定義の `types/` ディレクトリがあります。

### Linux と macOS

リリースページから、使うターゲットのアーカイブと `.sha256` ファイルをダウンロードし、検証して展開します。

```sh
VERSION=vX.Y.Z
TARGET=x86_64-unknown-linux-gnu   # or aarch64-apple-darwin, ...
shasum -a 256 -c "mare-$VERSION-$TARGET.tar.gz.sha256"
tar xzf "mare-$VERSION-$TARGET.tar.gz"
install -m 755 "mare-$VERSION-$TARGET/mare" ~/.local/bin/mare
mare --version
```

チェックサムファイルは `shasum -a 256` で書き出されており、`<hash>  <file name>` の形式です。そのため、検証はアーカイブがあるディレクトリで実行してください。Linux では `sha256sum -c` も同じファイルを受け付けます。`~/.local/bin` (または選んだディレクトリ) が `PATH` に入っていることを確認してください。

### Windows

PowerShell で、ハッシュを `.sha256` ファイルの内容と比較してから展開します。

```powershell
$v = "vX.Y.Z"; $t = "x86_64-pc-windows-msvc"
$archive = "mare-$v-$t.zip"
(Get-FileHash $archive -Algorithm SHA256).Hash.ToLower()
Get-Content "$archive.sha256"
Expand-Archive $archive -DestinationPath .
```

2 つのハッシュは一致している必要があります。`mare-$v-$t\mare.exe` を `PATH` の通ったディレクトリにコピーしてください。

Windows には、オプションの拡張サンドボックス層もあります。`mare sandbox status` でインストール済みかどうかを確認してセルフテストを実行でき、`mare sandbox setup` でインストールします。昇格は 1 回だけ求められます。

## ソースからビルドする

Rust ツールチェーンのバージョン 1.99.0 以上 (`Cargo.toml` の `rust-version`。プロジェクトは edition 2024 を使用) と C コンパイラーが必要です。Lua 5.5 ランタイムは同梱のソースからコンパイルされるためです。`rust-toolchain` ファイルはないので、rustup は既定のツールチェーンを使います。

```sh
git clone https://github.com/signalridge/mare
cd mare
cargo build --release --locked -p mare-cli
./target/release/mare --version
```

リリースワークフローもまったく同じ方法でビルドしており、`--locked` により依存関係のバージョンは `Cargo.lock` で決まります。`target/release/mare` を `PATH` の通った場所にコピーしてください。リリースプロファイルでは LTO が有効なので、リリースビルドはデバッグビルドよりかなり時間がかかります。

リポジトリには `justfile` もあります。

| コマンド | 内容 |
| --- | --- |
| `just run <args>` | `cargo run -- <args>`。デバッグビルドは組み込みプラグインを `crates/mare-plugin/preset` からディスク上で読み込み、`/reload` で編集内容が反映されます |
| `just release` | `cargo build --release` |
| `just test` | ワークスペースのテストと doctest を実行します (cargo-nextest 0.9.138 以降が必要) |
| `just check` | リントとテスト |

`mare --version` は、バージョン、コミット、ビルド日、ターゲットを表示します。

## 初期セットアップ

既定の設定を作成します。

```sh
mare init
```

`mare init` は `~/.config/mare/init.lua` (既存のファイルは上書きせず保持されます) と `~/.config/mare/.luarc.json` を書き出します。後者は LuaLS を `~/.local/share/mare/runtime/types` の型定義に向けるものです。出力の各行は、ファイルが `created`、`wrote`、`kept` のどれになったかを示します。`.luarc.json` を自分で編集した場合、mare はそのファイルに触れません。

続けて、インストールを確認します。

```sh
mare doctor
```

`mare doctor` はチェックごとに 1 行を、チェックマーク、警告マーク、バツ印のいずれかとともに表示し、失敗したチェックが 1 つでもあれば終了コード `1` で終わります。まっさらなマシンでは、ディレクトリがない (mare は初回使用時に作成します) ことと、認証情報がないことの 2 つの失敗が想定されます。ディレクトリを作成してファイルの権限を絞るには、次を実行します。

```sh
mare doctor --fix
```

`--fix` が行うのは、足りないディレクトリの作成と、モードの設定 (ディレクトリは `0700`、`auth.json` とセッションディレクトリ直下の `.jsonl` ファイルは `0600`) だけです。修復はこれだけですが、doctor の実行自体は通常の起動時の処理 (セッションインデックスやランタイムファイルの準備など) を行います。`--json` を付けると、チェック結果を 1 つの JSON ドキュメントとして取得できます。各チェックの対象は [トラブルシューティング](troubleshooting.md) にまとめています。

次は、[クイックスタート](quickstart.md) に従ってプロバイダーにログインします。

## シェル補完

`mare completion <shell>` は、`bash`、`zsh`、`fish`、`elvish`、`powershell` の補完スクリプトを出力します。

```sh
mare completion zsh > ~/.zfunc/_mare          # zsh: ~/.zfunc must be in fpath
mare completion bash > ~/.local/share/bash-completion/completions/mare
mare completion fish > ~/.config/fish/completions/mare.fish
```

反映するには、シェルを再起動するか、補完システムを再読み込みしてください。

## アップデート

mare は自分自身のバイナリを置き換えません。アップデートするには、新しいアーカイブをダウンロードして検証し、上記のとおり古い `mare` を上書きします。

対話型セッションは、GitHub のリリースに新しいバージョンがないか 1 日に 1 回まで確認し、あれば 1 行表示します。リクエストには `mare/<version>` 以外の識別情報は含まれません。確認を止めるには `init.lua` に次を書きます。

```lua
mare.setup { update_check = false }
```

バージョンが変わると、mare は次の起動時に組み込みプラグインと型定義を `~/.local/share/mare/runtime` へ展開し直します。`init.lua` で宣言したパッケージは、`mare pkg upgrade` で別に更新します。

## mare が使うファイル

| ディレクトリ | 既定値 | 内容 |
| --- | --- | --- |
| 設定 | `~/.config/mare` | `init.lua`、`.luarc.json`、`auth.json` (認証情報)、`mare-lock.json` (パッケージのロック)、`plugins/` (あなたのプラグイン) |
| 状態 | `~/.local/state/mare` | `state.json` (実行時の選択)、`trust.json`、`sessions/`、`log/`、`crashes/` |
| データ | `~/.local/share/mare` | `runtime/` (組み込みプラグインと型定義)、`packages/` |
| キャッシュ | `~/.cache/mare` | `luac/` (コンパイル済み Lua バイトコードのキャッシュ) |

`XDG_CONFIG_HOME`、`XDG_STATE_HOME`、`XDG_DATA_HOME`、`XDG_CACHE_HOME` で、対応するディレクトリを移動できます (mare が末尾に `mare` を付けます)。`MARE_HOME` を設定すると、`config`、`state`、`data`、`cache` を 1 つのディレクトリの下にまとめます。普段の環境に触れずにまっさらな状態を試すのに便利です。`mare runtime` はランタイムディレクトリを表示します。

プロジェクトには、独自の `init.lua`、プラグイン、スキル、プロンプトを置く `.mare/` ディレクトリも持てます。これらはプロジェクトを信頼した後にだけ読み込まれます。[クイックスタート](quickstart.md#プロジェクトを信頼する) を参照してください。

## アンインストール

1. 任意: `mare logout` で保存済みの認証情報を削除します。プロバイダーが対応していればトークンも失効させます。プロバイダー名を省略した場合、ログイン中のプロバイダーがちょうど 1 つのときだけ動作します。それ以外は `mare logout openai` のように名前を指定してください。
2. `mare` バイナリを削除します。
3. 痕跡を残したくなければ、上記のディレクトリを削除します。状態ディレクトリを削除すると、保存済みのセッションはすべて消えます。

```sh
rm -rf ~/.config/mare ~/.local/state/mare ~/.local/share/mare ~/.cache/mare
```

`init.lua` に書いた環境変数やキーは `mare logout` では削除されません。自分で削除してください。
