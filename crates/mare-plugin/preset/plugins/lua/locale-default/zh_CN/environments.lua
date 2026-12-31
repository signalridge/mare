-- zh-CN: the `environments` plugin. English source text = translation, one entry per line.
return {
	["Bound to {env}. Still local: web, MCP, hooks. @path and !cmd run on {env} (@ completion is off; /add-dir, local project instructions, and local skills are disabled). Remote bash and !cmd run without a sandbox (foreground only)."] = "已绑定到 {env}。仍在本机运行：web、MCP、hooks。@path 和 !cmd 在 {env} 上运行（已关闭 @ 补全；已禁用 /add-dir、本地项目指令和本地技能）。远程 bash 和 !cmd 在无沙箱下运行（仅前台）。",
	["Could not reach {id}: {detail}. The command did not run."] = "无法连接到 {id}：{detail}。命令未执行。",
	["Declared remote environments by id (ssh, docker or command)."] = "按 id 声明的远程环境（ssh、docker 或 command）。",
	["Environment id used for new TUI and headless sessions without --env."] = "未指定 --env 时，新 TUI 和无头会话使用的环境 id。",
	["Environment {id} is no longer configured. Restore it in your config or start a new session."] = "环境 {id} 已不再配置。请在配置中恢复它或启动新会话。",
	["Handshake deadline in milliseconds for opening remote environments."] = "打开远程环境的握手期限（毫秒）。",
	["Internal: binding inherited by a subagent from its parent session."] = "内部选项：子代理从其父会话继承的绑定。",
	["No remote environments configured.\nLocal surfaces: web, MCP, hooks. When bound remote, @path and !cmd run on the target (@ completion is off; /add-dir, local project instructions, and local skills are disabled)."] = "未配置远程环境。\n仍在本机运行：web、MCP、hooks。绑定远程环境后，@path 和 !cmd 在目标上运行（关闭 @ 补全；禁用 /add-dir、本地项目指令和本地技能）。",
	["Not supported on {id}"] = "在 {id} 上不受支持",
	["Show or switch the remote execution environment"] = "显示或切换远程执行环境",
	["The connection to {id} dropped while this command was running, so it may or may not have taken effect. Check its result on {id} before running it again."] = "在运行此命令期间到 {id} 的连接中断，因此命令可能已生效也可能未生效。请在重新运行前先在 {id} 上检查结果。",
	["connection failed"] = "连接失败",
	["extra directories are local; not available on {env}"] = "额外目录属于本机；在 {env} 上不可用",
	["mare could not be started on {id} ({detail}). Check the environment's command declaration."] = "无法在 {id} 上启动 mare ({detail})。请检查该环境的命令声明。",
	["mare could not be started on {id} at {bin} ({detail}). Install mare on {id} or set `bin` in its declaration."] = "无法在 {id} 的 {bin} 处启动 mare ({detail})。请在 {id} 上安装 mare 或在其声明中设置 `bin`。",
	["{id}'s configuration changed. Run the command again."] = "{id} 的配置已更改。请重新运行该命令。",
}
