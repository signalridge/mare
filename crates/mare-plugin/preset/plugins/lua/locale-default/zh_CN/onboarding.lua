-- zh-CN: the text of the `onboarding` plugin. English source text = translation, one entry per line.
return {
	['  • in init.lua: mare.provider("openai", { api_key = { cmd = { "pass", "show", "openai" } } })'] = '  • 在 init.lua 中：mare.provider("openai", { api_key = { cmd = { "pass", "show", "openai" } } })',
	["  • set the provider's variable (OPENAI_API_KEY, ANTHROPIC_API_KEY, …), or"] = "  • 设置提供方的环境变量（OPENAI_API_KEY、ANTHROPIC_API_KEY 等），或",
	["Default model"] = "默认模型",
	["Login failed: {err} — try /login later"] = "登录失败：{err} — 稍后可运行 /login 重试",
	["New plugins not loaded yet ({err}) — run /reload when ready"] = "新插件尚未加载（{err}）— 准备好后请运行 /reload",
	["Offer optional plugins on first open (TUI)."] = "首次打开时推荐可选插件 (TUI)。",
	["Offer the guided first-run login when no credentials exist."] = "没有凭据时提供首次运行登录引导。",
	["Plugins selection saved — new plugins not loaded yet; run /plugins sync or /reload later"] = "插件选择已保存 — 新插件尚未加载；稍后请运行 /plugins sync 或 /reload",
	["Provide a key without logging in:"] = "无需登录直接提供密钥：",
	["Ready: {ref} — /model and /login change it later"] = "已就绪：{ref} — 之后可通过 /model 和 /login 更改",
	["Then restart mare. Status per provider:"] = "然后重启 mare。各提供方状态：",
	["Use an environment variable or a command"] = "使用环境变量或命令",
	["Welcome to mare — pick a provider to log in"] = "欢迎使用 mare — 请选择要登录的提供方",
	["no login stored"] = "无需保存登录信息",
	["reload failed"] = "重载失败",
}
