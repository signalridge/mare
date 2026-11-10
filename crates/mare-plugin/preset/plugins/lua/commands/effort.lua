-- Reasoning effort, the command side (/thinking, /effort, /model Tab, Alt+, / Alt+.): only the
-- levels the model supports are offered, an unsupported request says what it was adjusted to
-- (never a silent clamp), and the choice is remembered per model (state.json `model_efforts`,
-- Codex keeps one per model too); `session = true` changes this session only.
local M = {}

local STATE_KEY = "model_efforts"

--- the levels `model` accepts, lowest first; nil when it has no reasoning effort
function M.levels(model)
	if not model or not model.reasoning then
		return nil
	end
	return model.efforts or { "low", "medium", "high" }
end

--- remembered effort per model ref (state.json), {} when none / unreadable
function M.remembered()
	local ok, st = pcall(mare.state.read)
	local t = ok and type(st) == "table" and st[STATE_KEY]
	return type(t) == "table" and t or {}
end

local function remember(ref, level)
	if mare.mode == "child" then
		return
	end
	pcall(mare.state.update, function(st)
		st[STATE_KEY] = type(st[STATE_KEY]) == "table" and st[STATE_KEY] or {}
		st[STATE_KEY][ref] = level
		return st
	end)
end

--- set(ctx, level, opts) -> the level in effect | nil, err. Trims and validates `level`, adjusts
--- it to the current model's nearest supported level with a notice, remembers it for the model
--- unless `opts.session`. opts: {session, quiet}
function M.set(ctx, level, opts)
	opts = opts or {}
	level = string.lower(string.match(tostring(level or ""), "^%s*(.-)%s*$"))
	local all = ctx.llm.EFFORTS
	if not table.find(all, level) then
		return nil, ("unknown effort %q — one of %s"):format(level, table.concat(all, ", "))
	end
	local m = ctx.llm:current()
	local levels = M.levels(m)
	if m and not levels then
		return nil, ("%s has no reasoning effort to set"):format(m.ref)
	end
	local used = level
	if m and not table.find(levels, level) then
		used = ctx.llm:clamp_effort(m, level) or level
	end
	ctx.llm:set_effort(used, { save = not opts.session })
	if m and not opts.session then
		remember(m.ref, used)
	end
	if not opts.quiet then
		local where = m and (" · " .. (m.name or m.id)) or ""
		local scope = opts.session and " (this session)" or ""
		if used ~= level then
			ui.notify(
				("%s doesn't support effort %s — using %s (supported: %s)"):format(
					m.ref,
					level,
					used,
					table.concat(levels, ", ")
				),
				"warning"
			)
		else
			ui.notify(("Effort: %s%s%s"):format(used, where, scope))
		end
	end
	return used
end

--- step(ctx, dir): one supported level down (-1) or up (+1) (Codex Alt+, / Alt+.)
function M.step(ctx, dir)
	local m = ctx.llm:current()
	local levels = M.levels(m)
	if not levels then
		ui.notify((m and m.ref or "This model") .. " has no reasoning effort to adjust", "info")
		return
	end
	local cur = ctx.llm:effort()
	local at = table.find(levels, cur) or 1
	local nxt = levels[math.max(1, math.min(#levels, at + dir))]
	if nxt == cur then
		ui.notify(("Effort is already at its %s: %s"):format(dir < 0 and "lowest" or "highest", cur), "info")
		return
	end
	M.set(ctx, nxt)
end

--- after a model switch: restore the effort remembered for it, else say when the current
--- effort is adjusted to what the model supports (llm clamps per request)
function M.on_model_changed(ctx, m)
	local levels = M.levels(m)
	if not levels then
		return
	end
	local want = M.remembered()[m.ref]
	if want and table.find(levels, want) and want ~= ctx.llm:raw_effort() then
		ctx.llm:set_effort(want, { save = false })
		return
	end
	local raw = ctx.llm:raw_effort()
	local eff = ctx.llm:effort()
	if raw and eff and raw ~= eff and ui.connected() then
		ui.notify(("%s doesn't support effort %s — using %s"):format(m.ref, raw, eff), "info")
	end
end

return M
