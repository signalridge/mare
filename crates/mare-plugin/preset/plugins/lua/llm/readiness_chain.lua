-- llm.readiness_chain: the ordered request-readiness steps (SPEC §3.6 part six; handoff
-- cke-interface.md "Ordered chains"). `llm` owns the list because agent, mcp and context can all
-- reach it; order is a property of the list, not of plugin start order or event priorities.
--   register(caller, name, { order, prepare?, ready?, timeout_ms? }) -> dispose
--     a step is an effect of the caller's fiber; ascending `order`, equal orders in registration order
--   prepare(args): every step's `prepare(args)` in order, each awaited (with its timeout); the
--     first error stops the request
--   ready(args) -> vote | nil: every step's `ready(args)` in order; the first decision other than
--     "allow" is the result
local M = {}

function M.new()
	local steps, seq = {}, 0

	local function sorted()
		local out = {}
		for _, s in ipairs(steps) do
			out[#out + 1] = s
		end
		table.sort(out, function(a, b)
			if a.order ~= b.order then
				return a.order < b.order
			end
			return a.seq < b.seq
		end)
		return out
	end

	local chain = {}

	function chain.register(caller, name, def)
		assert(type(name) == "string" and name ~= "", "readiness step needs a name")
		assert(type(def) == "table" and type(def.order) == "number", "readiness step needs a numeric order")
		local callable = require("mare_lib").callable
		assert(def.prepare == nil or callable(def.prepare), "readiness prepare must be a function")
		assert(def.ready == nil or callable(def.ready), "readiness ready must be a function")
		seq = seq + 1
		local step = {
			name = name,
			order = def.order,
			seq = seq,
			prepare = def.prepare,
			ready = def.ready,
			timeout_ms = def.timeout_ms,
		}
		return caller:effect(function()
			steps[#steps + 1] = step
			return function()
				for i, s in ipairs(steps) do
					if s == step then
						table.remove(steps, i)
						return
					end
				end
			end
		end, "llm readiness " .. name)
	end

	function chain.prepare(args)
		for _, s in ipairs(sorted()) do
			if s.prepare then
				local limit = s.timeout_ms
				if type(limit) == "number" and limit > 0 then
					local finished = mare.task.timeout(limit, function()
						s.prepare(args)
					end)
					if not finished then
						error(("request preparation timed out: %s"):format(s.name), 0)
					end
				else
					s.prepare(args)
				end
			end
		end
	end

	function chain.ready(args)
		for _, s in ipairs(sorted()) do
			if s.ready then
				local vote = s.ready(args)
				if type(vote) == "table" and vote.decision ~= nil and vote.decision ~= "allow" then
					return vote
				end
			end
		end
		return nil
	end

	return chain
end

return M
