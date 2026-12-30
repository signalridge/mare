-- /export: implementation of the command registered by plugins/commands.lua (the entry
-- layer); loaded on the first /export. Runs in the commands plugin's env.
local T = mare.i18n.bind("commands")
return function(ctx, args)
	local agent = ctx:get("agent")
	if not agent then
		return
	end
	ctx:spawn(function()
		local body = require("commands.transcript_md").render(agent:list_messages().data)
		local text = body == "" and "# mare session\n" or ("# mare session\n\n" .. body)
		local path = args ~= "" and args or ("mare-session-" .. mare.date("%Y%m%d-%H%M%S") .. ".md")
		local content = mare.text.redact(text)
		local ok, err = mare.fs.write(path, content, { mode = 384 })
		if ok then
			ui.notify(T("Exported to {path}", { path = path }), "success")
		else
			local msg = require("mare_lib").clean_error(err):gsub("%s*%(os error %d+%)", "")
			ui.notify(T("Export failed: {err}", { err = msg }), "error")
		end
	end)
end
