-- context: the system prompt's readiness before a prompt's first request (SPEC §3.6 part six).
-- Loaded on the first prompt (SPEC §3.2.1: entry layer + lua/). Runs in the context plugin's env.
--
-- request/prepare (after the llm and MCP bands: the tool section lists what required MCP servers
-- registered) re-stats every instruction file and SKILL.md and drops the cached prompt when one
-- changed (the provider's prompt cache is invalidated once, recorded in /profile), then builds the
-- prompt for the selected model. A file or skill that can't be read is skipped with a notice (the
-- table in SPEC §3.6 part six); a prompt that can't be built at all — a section or a
-- `context/system` listener raising — refuses the prompt in request/ready ("not sent: system
-- prompt could not be built: …") instead of failing after the prompt was taken.
-- Only the active `context` service judges: a replacement builds its own prompt.
local M = {}

--- M.new(env) -> {prepare = fn(event), ready = fn() -> vote | nil}
--- env: {active = fn() -> bool, stamp = fn() -> string, invalidate = fn(),
---       build = fn(model) (the system prompt for model, cached), mark = fn(text)}
function M.new(env)
	local stamp = nil
	local failed = nil -- why the prompt couldn't be built, for this prompt
	local R = {}

	function R.prepare(event)
		local now = env.stamp()
		if stamp and now ~= stamp then
			env.invalidate()
			env.mark("prompt cache invalidated: instruction files or skills changed")
		end
		stamp = now
		failed = nil
		if not env.active() then
			return
		end
		local model = type(event) == "table" and event.model or nil
		if not model then
			return -- no model: the llm band refuses the prompt already
		end
		local ok, err = pcall(env.build, model)
		if not ok then
			failed = tostring(type(err) == "table" and (err.message or err) or err)
		end
	end

	function R.ready()
		if failed and env.active() then
			return { decision = "deny", reason = "system prompt could not be built: " .. failed }
		end
		return nil
	end

	return R
end

return M
