-- ja: the `environments` plugin. English source text = translation, one entry per line.
return {
	["Bound to {env}. Still local: web, MCP, hooks. @path and !cmd run on {env} (@ completion is off; /add-dir, local project instructions, and local skills are disabled). Remote bash and !cmd run without a sandbox (foreground only)."] = "{env} にバインド中。ローカルのまま：web、MCP、hooks。@path と !cmd は {env} で実行されます（@ 補完はオフ。/add-dir、ローカルのプロジェクト指示、ローカルのスキルは無効）。リモートの bash と !cmd はサンドボックスなしで実行されます（フォアグラウンドのみ）。",
	["Could not reach {id}: {detail}. The command did not run."] = "{id} に接続できませんでした: {detail}。コマンドは実行されませんでした。",
	["Declared remote environments by id (ssh, docker or command)."] = "ID ごとに宣言されたリモート環境（ssh、docker、または command）。",
	["Environment id used for new TUI and headless sessions without --env."] = "--env を指定しない新規 TUI およびヘッドレスセッションで使用される環境 ID。",
	["Environment {id} is no longer configured. Restore it in your config or start a new session."] = "環境 {id} は設定から削除されています。設定を復元するか新しいセッションを開始してください。",
	["Handshake deadline in milliseconds for opening remote environments."] = "リモート環境を開く際のハンドシェイク期限（ミリ秒）。",
	["Internal: binding inherited by a subagent from its parent session."] = "内部用: サブエージェントが親セッションから継承するバインディング。",
	["No remote environments configured.\nLocal surfaces: web, MCP, hooks. When bound remote, @path and !cmd run on the target (@ completion is off; /add-dir, local project instructions, and local skills are disabled)."] = "リモート環境が設定されていません。\nローカルのまま：web、MCP、hooks。リモートにバインドすると、@path と !cmd はターゲット上で実行されます（@ 補完はオフ。/add-dir、ローカルのプロジェクト指示、ローカルのスキルは無効）。",
	["Not supported on {id}"] = "{id} ではサポートされていません",
	["Show or switch the remote execution environment"] = "リモート実行環境を表示または切り替え",
	["The connection to {id} dropped while this command was running, so it may or may not have taken effect. Check its result on {id} before running it again."] = "このコマンドの実行中に {id} への接続が切断されたため、処理が反映されたかどうか不明です。再実行する前に {id} 上で結果を確認してください。",
	["connection failed"] = "接続に失敗しました",
	["extra directories are local; not available on {env}"] = "追加ディレクトリはローカル専用です。{env} では利用できません",
	["mare could not be started on {id} ({detail}). Check the environment's command declaration."] = "{id} 上で mare を起動できませんでした ({detail})。環境のコマンド宣言を確認してください。",
	["mare could not be started on {id} at {bin} ({detail}). Install mare on {id} or set `bin` in its declaration."] = "{id} の {bin} で mare を起動できませんでした ({detail})。{id} に mare をインストールするか、宣言で `bin` を設定してください。",
	["{id}'s configuration changed. Run the command again."] = "{id} の設定が変更されました。コマンドを再実行してください。",
}
