-- compact.measure: token estimation, overhead, budgets and threshold calculation;
-- part of the `compact` plugin (plugins/compact.lua).
local M = {}

local function tokens(s)
	return mare.text.tokens(s)
end

local function msg_tokens(m)
	if m.remote and m.remote.items then
		return tokens(m.remote.items)
	end
	return tokens(m.content or {})
end

local function estimate(msgs)
	local n = 0
	for _, m in ipairs(msgs) do
		n = n + msg_tokens(m)
	end
	return n
end

function M.create(ctx, cfg, S)
	local m = {
		tokens = tokens,
		msg_tokens = msg_tokens,
		estimate = estimate,
	}

	--- what every request carries besides the messages: the system prompt and the tool
	--- declarations (Codex history.rs estimate_token_count adds the base instructions). Tool
	--- declarations can change in place, so count the actual definitions on every measurement.
	function m.overhead(model, strict)
		if not model then
			local okm, cur = pcall(ctx.llm.current, ctx.llm)
			model = okm and cur or nil
		end
		model = S.target_model or model
		local system, defs = "", {}
		if ctx.context then
			local ok, sp = pcall(ctx.context.system_prompt, ctx.context, model)
			if not ok and (strict or S.target_model) then
				error(sp)
			end
			system = ok and type(sp) == "string" and sp or ""
		end
		if ctx.tools then
			local ok, d = pcall(ctx.tools.definitions, ctx.tools, model)
			if not ok and (strict or S.target_model) then
				error(d)
			end
			defs = ok and type(d) == "table" and d or {}
		end
		local breakdown = { system = tokens(system), tools = #defs > 0 and tokens(defs) or 0 }
		return breakdown.system + breakdown.tools, breakdown
	end

	--- usage = the larger of the provider-reported usage (only while it belongs to the current
	--- context version) and the local estimate (oh-my-pi): messages plus system prompt and
	--- tool declarations — after a compaction the provider's number is void, and the estimate
	--- alone must not leave those out
	function m.measure(msgs)
		local used = estimate(msgs or (S.transaction and S.transaction.messages) or ctx.agent:messages()) + m.overhead()
		if not S.transaction and ctx.usage and S.usage_version == S.version then
			used = math.max(used, ctx.usage:context_tokens() or 0)
		end
		return used
	end

	function m.changed(new, prepared_overhead, notify)
		S.version = S.version + 1 -- older usage is void until a request reports on this context
		if ctx.usage then
			ctx.usage:set_context(estimate(new) + (prepared_overhead or m.overhead()), { notify = notify ~= false })
		end
	end

	-- Observers run after the durable context/model publication, never inside the guard.
	-- Their failure cannot turn an already committed context into a discarded result.
	function m.notify(new)
		local ok, err = pcall(function()
			ctx:emit("agent/messages-replaced", { messages = new })
			if ctx.usage then
				ctx:emit("usage/changed", ctx.usage:totals())
			end
		end)
		if not ok then
			pcall(ctx.log, ctx, "warn", "context committed; observer failed: " .. tostring(err))
		end
	end

	--- budgets(model) -> {limit, window, reserved, message, pressure} | nil, configuration error
	--- (dsh compaction-basic config.ts:172-190)
	function m.budgets(model)
		model = model or S.target_model or ctx.llm:current()
		local window = model and model.context_window or 128000
		local name = model and (model.ref or model.id) or "the model"
		local per = model and cfg.model_thresholds and cfg.model_thresholds[model.ref or ""] or {}
		local headroom = per.headroom_tokens or cfg.headroom_tokens
		local reserved = model and model.max_output and math.min(model.max_output, 32000) or 0
		local message = window - reserved
		if message <= 0 then
			return nil,
				("compaction: %s reserves %d output tokens of its %d-token window, leaving no message budget; "):format(
					name,
					reserved,
					window
				) .. "configure a larger context_window or a smaller max_output for it"
		end
		local pressure = message - headroom
		if pressure <= 0 then
			return nil,
				("compaction: %s reserves %d output tokens and %d headroom tokens of its %d-token window, "):format(
					name,
					reserved,
					headroom,
					window
				) .. "leaving no pressure budget; lower compact.headroom_tokens (or the model's), or its max_output"
		end
		local limit
		if per.tokens or cfg.threshold_tokens then
			limit = per.tokens or cfg.threshold_tokens
		elseif per.percent or cfg.threshold_percent then
			limit = math.floor(window * (per.percent or cfg.threshold_percent) / 100)
		else
			limit = math.floor(math.min(window * (per.ratio or cfg.threshold_ratio), pressure))
		end
		return {
			limit = limit,
			window = window,
			reserved = reserved,
			message = message,
			pressure = pressure,
			headroom = headroom,
		}
	end

	function m.threshold(model)
		if S.target_model and (not model or model.ref == S.target_model.ref) then
			return S.target_limit
		end
		local b, err = m.budgets(model)
		return b and b.limit or nil, err
	end

	-- a model whose budgets don't work is a configuration error the moment it is selected
	function m.check_model(model)
		local _, err = m.budgets(model)
		if err then
			ctx:emit("agent/notice", { level = "error", text = err })
			if mare.ui.connected() then
				ui.notify(err, "error")
			end
		end
		return err
	end

	return m
end

return M
