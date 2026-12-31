-- /fast [on|off] [--session]: implementation of the command registered by plugins/commands.lua;
-- loaded on first use. Switches the current model's `speed` parameter (llm/params_model) between
-- its option named "Fast" and `standard`; the choice is remembered per model in state.json
-- `model_params`, `--session` changes this session only.
local T = mare.i18n.bind("commands")
return function(ctx, args)
	local connected = ui.connected and ui.connected()
	local T = require("commands.fmt").translator(connected)
	local llm = ctx:get("llm")
	if not llm then
		local msg = T("No model service")
		ui.notify(msg, "warning")
		return false, msg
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
			return refuse(T("usage: /fast [on|off] [--session]"))
		end
	end
	local m = llm:current()
	if not m then
		return refuse(T("No model selected"))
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
		local others = #names > 0 and T("; its parameters: {params}", { params = table.concat(names, ", ") }) or ""
		return refuse(T("{model} has no Fast speed{others}", { model = m.ref, others = others }))
	end
	if want == nil then
		want = llm:resolve_params(m, { only = { speed = true } }).params.speed == fast and "off" or "on"
	end
	local _, err = llm:set_param("speed", want == "on" and fast or "standard", { save = save })
	if err then
		return refuse(err)
	end
	local msg = T("Speed: {speed} · {model}{scope}", {
		speed = want == "on" and T("Fast") or T("Standard"),
		model = m.name or m.id,
		scope = save and "" or T(" (this session)"),
	})
	ui.notify(msg)
	return msg
end
