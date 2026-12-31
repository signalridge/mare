-- zh-CN: the text of the `environments` plugin. English source text = translation, one entry per line.
return {
	["Bound to {env}. Still local: web, MCP, hooks. @path and !cmd run on {env} (@ completion is off; /add-dir, local project instructions, and local skills are disabled). Remote write, edit, apply_patch, bash and !cmd run without a sandbox (bash: foreground only)."] = "已绑定到 {env}。仍在本机运行：web、MCP、hooks。@path 和 !cmd 在 {env} 上运行（已关闭 @ 补全；已禁用 /add-dir、本地项目指令和本地技能）。远程 write、edit、apply_patch、bash 和 !cmd 在无沙箱下运行（bash 仅前台）。",
	["No remote environments configured.\nLocal surfaces: web, MCP, hooks. When bound remote, @path and !cmd run on the target (@ completion is off; /add-dir, local project instructions, and local skills are disabled)."] = "未配置远程环境。\n仍在本机运行：web、MCP、hooks。绑定远程环境后，@path 和 !cmd 在目标上运行（关闭 @ 补全；禁用 /add-dir、本地项目指令和本地技能）。",
	["extra directories are local; not available on {env}"] = "额外目录属于本机；在 {env} 上不可用",
}
