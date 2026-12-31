-- Reasoning effort, the command side (/effort, /model Tab, Alt+, / Alt+.): the
-- shortcut for the model's `effort` parameter (llm/params). Only the levels the model offers are
-- listed, an unsupported request says what it was adjusted to (never a silent clamp), and the
-- choice is remembered per model in state.json `model_params[ref].effort`; `session = true`
-- changes this session only.
local T = mare.i18n.bind("commands")
local M = {}

--- the levels `model` offers, in its order; nil when it has no effort parameter. With `llm`
--- (the service) they come from the parameter definitions, else from the model's metadata.
function M.levels(model, llm)
	if not model then
		return nil
	end
	if llm and llm.param_list then
		for _, d in ipairs(llm:param_list(model)) do
			if d.id == "effort" then
				return d.list
			end
		end
		return nil
	end
	if not model.reasoning then
		return nil
	end
	return model.efforts or { "low", "medium", "high" }
end

--- remembered effort per model ref (state.json `model_params`), {} when none / unreadable
function M.remembered()
	local ok, st = pcall(mare.state.read)
	local out = {}
	if ok and type(st) == "table" then
		for ref, t in pairs(type(st.model_params) == "table" and st.model_params or {}) do
			if type(t) == "table" and t.effort ~= nil then
				out[ref] = t.effort
			end
		end
	end
	return out
end

--- the names of `model`'s parameters, for "it has no effort parameter" notes
---@param m mare.Model
local function param_names(ctx, m)
	local out = {}
	for _, d in ipairs(ctx:get("llm").param_list and ctx:get("llm"):param_list(m) or {}) do
		out[#out + 1] = d.id
	end
	return out
end

--- set(ctx, level, opts) -> the level in effect | nil, err. Trims and validates `level`, adjusts
--- it to the current model's nearest supported level with a notice, remembers it for the model
--- unless `opts.session`. opts: {session, quiet}
function M.set(ctx, level, opts)
	opts = opts or {}
	local T = require("commands.fmt").translator(ui.connected and ui.connected())
	level = string.lower(string.match(tostring(level or ""), "^%s*(.-)%s*$"))
	local m = ctx:get("llm"):current()
	local levels = M.levels(m, ctx:get("llm"))
	local all = {}
	for _, v in ipairs(ctx:get("llm"):efforts() or {}) do
		all[#all + 1] = v
	end
	for _, v in ipairs(levels or {}) do
		if not table.find(all, v) then
			all[#all + 1] = v
		end
	end
	if not table.find(all, level) then
		return nil,
			T("unknown effort {level} — one of {levels}", {
				level = ("%q"):format(level),
				levels = table.concat(all, ", "),
			})
	end
	if m and not levels then
		---@cast m mare.Model
		local others = param_names(ctx, m)
		if #others > 0 then
			return nil,
				T("{model} has no effort parameter; its parameters: {params}", {
					model = m.ref,
					params = table.concat(others, ", "),
				})
		end
		return nil, T("{model} has no reasoning effort to set", { model = m.ref })
	end
	local used = level
	if m and levels and not table.find(levels, level) then
		---@cast m mare.Model
		used = ctx:get("llm"):clamp_effort(m, level) or level
	end
	ctx:get("llm"):set_effort(used, { save = not opts.session })
	local where = m and (" · " .. (m.name or m.id)) or ""
	local scope = opts.session and T(" (this session)") or ""
	local msg
	if used ~= level then
		msg = T("{model} doesn't support effort {level} — using {used} (supported: {supported})", {
			model = m.ref,
			level = level,
			used = used,
			supported = table.concat(levels or {}, ", "),
		})
		if not opts.quiet then
			ui.notify(msg, "warning")
		end
	else
		msg = T("Effort: {effort}{where}{scope}", { effort = used, where = where, scope = scope })
		if not opts.quiet then
			ui.notify(msg)
		end
	end
	return used, nil, msg
end

--- step(ctx, dir): one supported level down (-1) or up (+1)
function M.step(ctx, dir)
	local m = ctx:get("llm"):current()
	local levels = M.levels(m, ctx:get("llm"))
	if not levels then
		ui.notify(T("{model} has no reasoning effort to adjust", { model = m and m.ref or T("This model") }), "info")
		return
	end
	local cur = ctx:get("llm"):effort()
	local at = table.find(levels, cur) or 1
	local nxt = levels[math.max(1, math.min(#levels, at + dir))]
	if nxt == cur then
		ui.notify(
			T("Effort is already at its {bound}: {effort}", {
				bound = dir < 0 and T("lowest") or T("highest"),
				effort = cur,
			}),
			"info"
		)
		return
	end
	M.set(ctx, nxt)
end

--- after a model switch: restore the effort remembered for it, else say when the current
--- effort is adjusted to what the model supports (llm clamps per request)
---@param m mare.Model
function M.on_model_changed(ctx, m)
	local T = require("commands.fmt").translator(ui.connected and ui.connected())
	local llm = ctx:get("llm")
	local levels = M.levels(m, llm)
	if not levels then
		local sources = mare.config_sources and mare.config_sources() or {}
		local source = sources.effort and sources.effort.layer
		if (source == "cli" or (type(source) == "string" and source:find("^env "))) and mare.config.effort ~= nil then
			local raw = mare.config.effort
			if llm.note_param then
				llm:note_param(m, { param = "effort", from = raw, to = nil, kind = "unsupported" })
			elseif ui.connected() then
				ui.notify(
					T("{model} doesn't support effort {level} — ignoring effort", {
						model = m.ref,
						level = tostring(raw),
					}),
					"warning"
				)
			end
		end
		return
	end
	local raw = llm:raw_effort()
	local eff = llm:effort()
	if raw and eff and raw ~= eff then
		-- recorded for /profile (llm.params_log) whether or not a UI is connected
		if llm.note_param then
			llm:note_param(m, { param = "effort", from = raw, to = eff, kind = "clamp" })
		elseif ui.connected() then
			ui.notify(
				T("{model} doesn't support effort {level} — using {used}", { model = m.ref, level = raw, used = eff }),
				"warning"
			)
		end
	end
end

return M
