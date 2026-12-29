-- /fast [on|off] [--session]: implementation of the command registered by plugins/commands.lua;
-- loaded on first use. Switches the current model's `speed` parameter (llm/params_model) between
-- its option named "Fast" and `standard`; the choice is remembered per model in state.json
-- `model_params`, `--session` changes this session only.
return function(ctx, args)
	local llm = ctx:get("llm")
	if not llm then
		ui.notify("No model service", "warning")
		return false, "No model service"
	end
	local function refuse(err)
		ui.notify(err, "warning")
		return false, err
	end
	local want, save = nil, true
	for tok in string.gmatch(args or "", "%S+") do
		if tok == "--session" then
			save = false
		elseif want == nil and (tok == "on" or tok == "off") then
			want = tok
		else
			return refuse("usage: /fast [on|off] [--session]")
		end
	end
	local m = llm:current()
	if not m then
		return refuse("No model selected")
	end
	local fast, names = nil, {}
	for _, d in ipairs(llm:param_list(m)) do
		names[#names + 1] = d.id
		for _, o in ipairs(d.id == "speed" and d.options or {}) do
			if o.name == "Fast" then
				fast = o.value
			end
		end
	end
	if not fast then
		local others = #names > 0 and ("; its parameters: " .. table.concat(names, ", ")) or ""
		return refuse(("%s has no Fast speed%s"):format(m.ref, others))
	end
	if want == nil then
		want = llm:resolve_params(m, { only = { speed = true } }).params.speed == fast and "off" or "on"
	end
	local _, err = llm:set_param("speed", want == "on" and fast or "standard", { save = save })
	if err then
		return refuse(err)
	end
	local msg = ("Speed: %s · %s%s"):format(
		want == "on" and "Fast" or "Standard",
		m.name or m.id,
		save and "" or " (this session)"
	)
	ui.notify(msg)
	return msg
end
