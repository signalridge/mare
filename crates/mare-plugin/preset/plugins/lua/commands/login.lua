-- /login: implementation of the command registered by plugins/commands.lua (the entry
-- layer); loaded on the first /login (SPEC §3.2.1). Runs in the commands plugin's env.
return function(ctx, args)
	local list = {}
	for _, p in ipairs(ctx:get("llm"):providers()) do
		if p.login then
			list[#list + 1] = p
		end
	end
	local p
	if args ~= "" then
		for _, x in ipairs(list) do
			if x.name == args then
				p = x
			end
		end
	else
		local items = {}
		for i, x in ipairs(list) do
			items[i] = { label = x.name, detail = x.login_label }
		end
		local i = ui.select({ title = "Log in to", items = items })
		p = i and list[i]
	end
	if not p then
		if args ~= "" then
			ui.notify("No login for " .. args, "error")
		end
		return
	end
	ctx:spawn(function()
		-- llm.login: the provider's flow, then a catalogue refresh (SPEC §3.3.2)
		local ok, err = pcall(ctx:get("llm").login, ctx:get("llm"), p.name)
		if ok then
			ui.notify("Logged in to " .. p.name, "success")
		else
			ui.notify(
				"Login failed: " .. tostring(type(err) == "table" and (err.message or mare.json.encode(err)) or err),
				"error"
			)
		end
	end)
end
