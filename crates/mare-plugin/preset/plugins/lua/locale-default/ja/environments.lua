-- ja: the text of the `environments` plugin. English source text = translation, one entry per line.
return {
	["Bound to {env}. Still local: web, MCP, hooks. @path and !cmd run on {env} (@ completion is off; /add-dir, local project instructions, and local skills are disabled). Remote write, edit, apply_patch, bash and !cmd run without a sandbox (bash: foreground only)."] = "{env} にバインド中。ローカルのまま：web、MCP、hooks。@path と !cmd は {env} で実行されます（@ 補完はオフ。/add-dir、ローカルのプロジェクト指示、ローカルのスキルは無効）。リモートの write、edit、apply_patch、bash、!cmd はサンドボックスなしで実行されます（bash はフォアグラウンドのみ）。",
	["No remote environments configured.\nLocal surfaces: web, MCP, hooks. When bound remote, @path and !cmd run on the target (@ completion is off; /add-dir, local project instructions, and local skills are disabled)."] = "リモート環境が設定されていません。\nローカルのまま：web、MCP、hooks。リモートにバインドすると、@path と !cmd はターゲット上で実行されます（@ 補完はオフ。/add-dir、ローカルのプロジェクト指示、ローカルのスキルは無効）。",
	["extra directories are local; not available on {env}"] = "追加ディレクトリはローカル専用です。{env} では利用できません",
}
