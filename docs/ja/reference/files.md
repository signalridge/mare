# ファイルとディレクトリ

mare が読み書きするすべてのファイルとディレクトリを示します。4 つのユーザーディレクトリとその中身、およびプロジェクトに置けるファイルです。パスではホームディレクトリを `~` で表します。Windows では `%USERPROFILE%` と読み替えてください。

> このリファレンスページは手動で保守されています（`scripts/gen_docs.py` による自動生成ではありません）。

## 場所

mare は、すべてのプラットフォームで XDG 形式のディレクトリを使います。macOS と Windows でも、`Library` や `AppData` の場所は使いません。

| ディレクトリ | 既定値 | 上書き |
|---|---|---|
| 設定 | `~/.config/mare` | `$XDG_CONFIG_HOME/mare` |
| 状態 | `~/.local/state/mare` | `$XDG_STATE_HOME/mare` |
| データ | `~/.local/share/mare` | `$XDG_DATA_HOME/mare` |
| キャッシュ | `~/.cache/mare` | `$XDG_CACHE_HOME/mare` |

`MARE_HOME` はこれらすべてに優先します。4 つのディレクトリは `$MARE_HOME/config`、`state`、`data`、`cache` になります。[環境変数](environment.md) を参照してください。Lua コードには、同じパスが `mare.paths.config`、`mare.paths.state`、`mare.paths.data`、`mare.paths.auth`、`mare.paths.sessions`、`mare.paths.packages` として渡されます。

`mare doctor` は、これらのディレクトリが存在して書き込み可能であること、Unix では `auth.json` がモード 0600 で、セッションと状態のディレクトリがモード 0700 であることを確認します。

## 設定ディレクトリ

あなたが書いて編集するファイルです。

| パス | 用途 |
|---|---|
| `init.lua` | あなたの設定。`mare init` が作成し、上書きすることはありません。[オプション](../configure/options.md) を参照。 |
| `.luarc.json` | mare の型ファイルを指す Lua 言語サーバーの設定。`mare init` が書き出し、mare が最後に書いた内容と一致している間だけ書き換えられます。 |
| `lua/` | `init.lua` から `require` する Lua モジュール。 |
| `plugins/` | ユーザープラグイン。[プラグイン](../extend/plugins.md) を参照。 |
| `skills/` | ユーザーのスキル。スキルごとに 1 つのディレクトリがあり、`SKILL.md` を含みます。 |
| `prompts/` | スラッシュコマンドになるプロンプトテンプレート。 |
| `themes/` | テーマ。 |
| `AGENTS.md` | あなた自身の指示。すべてのセッションに読み込まれます。ディレクトリごとに、存在するものの中で `AGENTS.override.md`、`AGENTS.md`、`CLAUDE.md` の最初のものが読み込まれます。 |
| `SYSTEM.md` | 既定のシステムプロンプトを置き換えます。 |
| `APPEND_SYSTEM.md` | システムプロンプトの末尾に追加されるテキスト。 |
| `COMPACT.md` | ローカルコンパクション要約の形式とマージ規則を置き換えます (ユーザー設定ディレクトリのみ。プロジェクトからは読み込みません)。 |
| `mcp.json` | MCP サーバー。[MCP](../use/mcp.md) を参照。 |
| `auth.json` | `mare login` が保存した認証情報。モード 0600。隣に、ログインや更新の実行中は `auth.json.lock`、修復後は `auth.json.bak` があります。 |
| `mare-lock.json` | パッケージのロックファイル。インストール済みのすべてのパッケージの正確なリビジョン。[パッケージ](../configure/packages.md) を参照。 |
| `plugins.json` | 有効にした、任意のパッケージのエクストラ。 |

## 状態ディレクトリ

mare が書き込む実行時状態です。再構築できるセッションインデックスは下の表で個別に示しています。未復旧の `quarantine/` レコードや、アクティブなセッションのロック・コミット・ロールバックファイルは削除しないでください (ストレージ層がセッションを再オープンする際に復旧レコードを読み込みます)。

| パス | 用途 |
|---|---|
| `state.json` | `/model` で選んだモデルなどの実行時の選択。次回の起動の既定値として使われます。`init.lua` に明示した値が優先されます。`state.json.lock` が書き込みを保護します。 |
| `trust.json` | プロジェクトの信頼の判断。`mare trust` と信頼の確認が書き込みます。 |
| `sessions/` | 保存されたセッション。後述。 |
| `log/mare.log` | ログ (最初のログ行出力時に遅延作成)。10 MiB でローテーションし、古いファイルを `mare.log.1` から `mare.log.5` まで 5 つ保持します。レベルは `MARE_LOG` で設定します。 |
| `log/bg-<pid>.out` | 一度も接続される前に終了した `mare --bg` セッションの画面出力 (上限 1 MiB、新しいものから最大 10 件保持、モード 0600)。 |
| `crashes/<timestamp>/report.txt` | 秘匿処理済みのクラッシュレポート。パニックで mare が終了したときに書かれます。 |
| `reports/<time>.md` | `/report` (直近 10 件のメッセージを含める場合は `/report session`) が書き出す秘匿処理済みのバグレポート。モード 0600、既存ファイルは上書きしません (同秒の衝突時は `-2`、`-3` … を付与)。 |
| `history.jsonl` | エディターのプロンプト履歴。`prompt_history = "memory"` のときと `--no-session` の実行では書き込まれません。 |
| `lua-history` | Lua コンソールの履歴。`--no-session` の実行では書き込まれません。`lua-console` の `history_max = 0` で無効にできます。 |
| `permissions.json` | 承認の確認から保存した権限ルール。`/permission rules` で取り消せます。`permissions.json.lock` が書き込みを保護します。 |
| `news.json` | パッケージのお知らせの状態。 |
| `models-cache/<provider>.json` | `mare model refresh` が取得したモデル一覧。 |
| `skills-cache/*.json` | スキル検出のキャッシュ。 |
| `domains/ns-*.json` | 名前付きドメインの状態ファイル。 |
| `snapshots/run-<pid>-<uuid>/` | セッションファイルなしで実行したときのスナップショット (セッションファイル `abc.jsonl` がある場合は隣りの `abc.jsonl.snapshots/` を使用)。 |
| `attachments/<session-id または unsaved>/` | セッションファイルがない場合のコンパクション退避画像のフォールバック先 (セッションファイル `abc.jsonl` がある場合は隣りの `abc.attachments/` を使用)。 |
| `spill/<prefix>-*.log` | 長時間のコマンドの完全な出力。接頭辞は書き込み元を表す：シェルコマンドは `bash-*.log`、フックコマンドは `hooks-*.log`。 |
| `spill-results/` | 復元可能なツール出力。所有するセッション専用です ([RPC](../integrate/rpc.md) の `spill.*` メソッドを参照)。 |
| `host/token`、`host/.token.lock` | ローカル HTTP/WS Web リスナー用の Bearer トークン (`mare --web`、`mare token rotate` でローテーション、モード 0600) とそのロックファイル。 |
| `web/<pid>-<id>.json` | 実行中のホスト Web リスナーのエンドポイント情報 (`host/` と同じく `fs_host_protect` で保護され、`mare web url` が参照。終了時に削除され、古いエントリは整理されます)。モード 0600。 |
| `attach/<pid>.sock` | `mare bg attach` が[デタッチ可能なセッション](../use/background.md)を表示するためのソケット (`host/` と同じく `fs_host_protect` で保護され、終了時に削除されます)。モード 0600。 |
| `agent/<pid>.sock` | モード `0700` のディレクトリ内にある、[デタッチ可能なセッション](../use/background.md)向けの安定した `SSH_AUTH_SOCK` シンボリックリンク。接続時に更新され、エージェントなしでの接続時や終了時に削除されます。 |
| `quarantine/` | 通常のセッション永続化に失敗したとき退避保存される未保存セッション JSONL レコード。 |
| `mcp.log` | MCP サーバーの出力。 |
| `mcp-approvals.json` | 保存済みのプロジェクトおよび `$MARE_MCP_CONFIG` の MCP サーバー承認 (サーバー名と設定ハッシュでキー付け)。 |
| `mcp-disabled.json` | プロジェクトごとに無効化した MCP サーバー。 |
| `mcp-tools/` | MCP サーバーのツールスキーマキャッシュ。 |
| `mcp-output/` | 切り詰められた MCP の結果とバイナリの MCP リソースの予備の保存先。`spill` プラグインが無効か保存に失敗したときだけ書き込まれます (通常はセッション所有の `spill-results/` に保存されます)。`spill` プラグインがその `cleanup_period_days` を過ぎたものを削除します。 |
| `mcp-oauth/<server>-<hash>.json` | MCP サーバーの OAuth トークン。 |
| `peers/<pid>.json`、`peers/<pid>.sock` | 実行中のセッションのセッションレジストリとピアソケット。終了時に削除され、古いエントリは整理されます。[RPC](../integrate/rpc.md) を参照。 |
| `pgroups/` | mare が起動したプロセスグループのレジストリ。クラッシュ後の後始末に使います。 |
| `kitty/` | クラッシュ後も、ターミナルのキーボードモードの状態を一貫させておくためのマーカー。Unix のみ。 |
| `key-conflicts` | 最後に表示したキー競合の警告。繰り返し表示しないために使います。 |
| `luarc.generated` | mare が最後に書いた `.luarc.json`。 |
| `terminal-hint-shown` | Windows のみ。一度きりのターミナルのヒントを表示した後に作成されます。 |

### セッション

セッションは `sessions/<project>/` の下にあります。`<project>` は、作業ディレクトリのうち Unicode の英数字と `.`、`_` を残し、それ以外を `-` に置き換えて `--` で囲んだものです。`/home/me/app` なら `--home-me-app--` になります。

| パス | 用途 |
|---|---|
| `<time>_<id8>.jsonl` | 1 つのセッション。エントリの追記専用のログで、これが唯一の情報源です。名前は、開始時刻 (`2026-11-14T09-30-00`) と ID の末尾 8 文字です。 |
| `<time>_<id8>.jsonl.gz` | しばらく使われていないセッションログを、データを失わずに圧縮したもの。mare はそのまま読み、セッションに再び書き込むときに `.jsonl` に戻します。`compress_cold_logs` で無効にできます ([オプション](../configure/options.md) を参照)。 |
| `<time>_<id8>.jsonl.lock` | 唯一のライターのロック。その隣の `.lock.commit` は、ログのうち確実にディスクに書かれた長さを記録し、フォークがロックを取らずにセッションを読めるようにします。なくなった場合は mare が作り直します。 |
| `<time>_<id8>.attachments/` | セッションとともに保存される画像。 |
| `<time>_<id8>.jsonl.snapshots/` | セッションのファイルスナップショットのジャーナル。 |
| `agents/<run>/<seq>-<label>.jsonl` | サブエージェントのセッション。親にリンクされています。同じく `.gz`、`.lock`、`.lock.commit` の関連ファイルを持ちます。 |
| `index.sqlite` (`sessions/` 内) | `/resume`、`-c`、ID 検索向けの再構築可能な SQLite インデックス。セッションのメタデータと 1 行のユーザー入力サマリー (最初の対象メッセージが `preview`、最新が `last_input`) を保存します。完全なメッセージは JSONL ファイルに保存されます。削除するとセッションファイルから再構築されます。 |
| `index.sqlite.lock`、`index.sqlite-wal`、`index.sqlite-shm`、`index.sqlite-journal` (`sessions/` 内) | インデックスのロックと SQLite の作業ファイル。`index.sqlite` と一緒に削除し、mare の実行中に単独で削除しないでください。 |
| `index.sqlite.bad-<time>` (`sessions/` 内) | 新しいインデックスを作る前に mare が退避した、読めないインデックス。削除してかまいません。 |
| `compression.lock` (`sessions/` 内) | 前回のバックグラウンド圧縮の実行を記録し、実行の間隔を空けます。削除してかまいません。 |

## データディレクトリ

mare が自分自身のためにインストールするファイルです。

| パス | 用途 |
|---|---|
| `runtime/` | 組み込みプラグインと Lua 型ファイルの、読み取り専用のコピー。`mare runtime` がパスを表示します。mare のバージョンが変わると書き換えられます。 |
| `packages/` | インストール済みのパッケージ。ソースごとに 1 つのディレクトリ。[パッケージ](../configure/packages.md) を参照。 |
| `package-types/` | 言語サーバー向けに、インストール済みパッケージからミラーされた型ファイル。 |

## キャッシュディレクトリ

| パス | 用途 |
|---|---|
| `luac/` | コンパイル済みの Lua バイトコード (ユーザーまたはサードパーティ製 Lua モジュールの読み込み時に遅延作成)。削除しても安全です。 |

## プロジェクトのファイル

これらは作業ディレクトリを基準として、プロジェクト内にあります。

| パス | 用途 |
|---|---|
| `.mare/init.lua` | プロジェクトの設定。あなたの `init.lua` の後に適用されます。 |
| `.mare/plugins/` | プロジェクトのプラグイン。 |
| `.mare/plugins.json`、`.mare/mare-lock.json` | プロジェクト単位の任意プラグイン選択とパッケージのロックファイル。 |
| `.mare/lua/` | プロジェクトの `init.lua` 用の Lua モジュール。 |
| `.mare/skills/`、`.agents/skills/` | プロジェクトのスキル。プロジェクトリソースルート (`mare.project.root`) 基準で 1 回解決されます (起動時の信頼検出では `.git` まで親ディレクトリも `.agents/skills` を走査します)。 |
| `.mare/prompts/` | プロジェクトのプロンプトテンプレート。 |
| `.mare/SYSTEM.md`、`.mare/APPEND_SYSTEM.md` | プロジェクトのシステムプロンプトファイル。設定ディレクトリにあるものより優先されます。 |
| `.mare/mcp.json`、`.mcp.json` | プロジェクトの MCP サーバー。 |
| `AGENTS.md` | プロジェクトの指示。作業ディレクトリから、`.git` を含むディレクトリまでの親ディレクトリにかけて読み込まれます。ディレクトリごとに `AGENTS.override.md`、`AGENTS.md`、`CLAUDE.md` の最初のものが使われます。 |

コードの実行やプロンプトの変更ができる `.mare/` 配下のすべて (`init.lua`、`plugins`、`plugins.json`、`skills`、`prompts`、`SYSTEM.md`、`APPEND_SYSTEM.md`) と `.agents/skills` は、信頼済みのプロジェクトでのみ読み込まれます。`.mare/` ディレクトリだけがある場合は、判断は必要ありません。[権限](../use/permissions.md) を参照してください。

## プラットフォームごとの補足

| プラットフォーム | 違い |
|---|---|
| Linux、macOS | ピアソケットは `<state>/peers/<pid>.sock` の Unix ソケットで、モード 0700 のディレクトリ内のモード 0600 のファイルです。非公開ファイルはモード 0600 になります。 |
| Windows | `%USERPROFILE%` の下に同じディレクトリ構成。ピアソケットはランダムな名前の名前付きパイプで、そのパスにはパイプ名を示すエンドポイントファイルがあります。非公開ファイルには、モードビットの代わりに制限付きの ACL が設定されます。拡張サンドボックスは、セットアップ内容を `%ProgramData%\mare\sandbox` (または `MARE_SANDBOX_DIR`) に保持します。 |
