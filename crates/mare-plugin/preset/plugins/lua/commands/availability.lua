-- commands.availability: command availability checks and result normalization;
-- part of the `commands` plugin (plugins/commands.lua).
local AVAILABILITY = { always = true, idle = true, session = true, main = true }

local M = { AVAILABILITY = AVAILABILITY }

--- true while the agent runs a turn (the agent service is looked up lazily: no load-order edge)
function M.busy(ctx)
	local ok, a = pcall(ctx.inject, ctx, "agent")
	if not ok or not a then
		return false
	end
	local okb, b = pcall(a.busy, a)
	return okb and b == true
end

--- nil when the session store can be used, else why not ("without a saved session …")
local function store_unavailable(ctx)
	local ok, s = pcall(ctx.inject, ctx, "session")
	if not ok or not s or not s.available then
		return "without a session store"
	end
	local oka, avail, why = pcall(s.available, s)
	if not oka then
		return "without a session store"
	end
	return (not avail) and (why or "without a session store") or nil
end

local function conditions(def)
	local a = def.availability
	if a == nil then
		return {}
	end
	return type(a) == "table" and a or { a }
end

--- nil when `def` may run now, else the reason (the notice and the completion use it)
--- `running`: the busy state when the caller already has it
function M.refusal(ctx, def, running)
	for _, c in ipairs(conditions(def)) do
		if c == "idle" then
			if running == nil then
				running = M.busy(ctx)
			end
			if running then
				return "while a turn is running (Esc stops it)", "idle"
			end
		elseif c == "main" and mare.mode == "child" then
			return "in a child agent", "main"
		elseif c == "session" then
			local why = store_unavailable(ctx)
			if why then
				return why, "session"
			end
		end
	end
	return nil
end

function M.refuse(ctx, name, def)
	local why = M.refusal(ctx, def)
	if why then
		local msg = ("/%s isn't available %s"):format(name, why)
		ui.notify(msg, "warning")
		return msg
	end
	return nil
end

local function has_extra_keys(t, skip)
	for k in pairs(t) do
		if not skip[k] then
			return true
		end
	end
	return false
end

function M.normalize_result(res, extra)
	if res == nil then
		return { ok = true }
	end
	if res == false then
		return { ok = false, message = extra ~= nil and tostring(extra) or nil }
	end
	if res == true then
		if extra == nil then
			return { ok = true }
		end
		if type(extra) == "string" then
			return { ok = true, message = extra }
		end
		return { ok = true, result = extra }
	end
	if type(res) == "table" then
		local ok_val
		if res.ok ~= nil then
			ok_val = res.ok == true
		elseif res.kind == "error" then
			ok_val = false
		else
			ok_val = true
		end
		local msg
		if res.message ~= nil then
			msg = tostring(res.message)
		elseif res.error ~= nil then
			msg = tostring(res.error)
		elseif res.text ~= nil then
			msg = tostring(res.text)
		end
		local out = { ok = ok_val, message = msg }
		if res.ok == nil and res.kind == nil then
			out.result = res
		elseif has_extra_keys(res, { ok = true, kind = true, message = true, error = true, text = true }) then
			out.result = res
		end
		return out
	end
	if type(res) == "string" then
		return { ok = true, message = res }
	end
	return { ok = true, result = res }
end

return M
