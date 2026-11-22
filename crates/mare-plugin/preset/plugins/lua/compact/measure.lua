-- compact.measure: token estimation, overhead, budgets and threshold calculation;
-- part of the `compact` plugin (plugins/compact.lua).
local M = {}

local function tokens(s)
	return mare.text.tokens(s)
end

local mare_lib = require("mare_lib")
local msg_tokens, estimate = mare_lib.message_tokens, mare_lib.estimate_messages

function M.create(ctx, cfg, S)
	local m = {
		tokens = tokens,
		msg_tokens = msg_tokens,
		estimate = estimate,
	}

	--- what every request carries besides the messages: the system prompt and the tool
	--- declarations (Codex history.rs estimate_token_count adds the base instructions). Tool
	--- declarations can change in place, so count the actual definitions on every measurement.
	function m.overhead(model)
		if S.prepared and (not model or model.ref == S.prepared.model.ref) then
			return S.prepared.overhead, S.prepared.breakdown
		end
		if not model then
			model = ctx.llm:current()
		end
		model = S.target_model or model
		local system, defs = "", {}
		if S.svc.context then
			local sp, err = S.svc.context:system_prompt(model)
			if sp == nil and err ~= nil then
				error(err)
			end
			if type(sp) ~= "string" then
				error("context:system_prompt did not return a string")
			end
			system = sp
		end
		if S.svc.tools then
			local d, err = S.svc.tools:definitions(model)
			if d == nil and err ~= nil then
				error(err)
			end
			if type(d) ~= "table" then
				error("tools:definitions did not return a table")
			end
			defs = d
		end
		local breakdown = { system = tokens(system), tools = #defs > 0 and tokens(defs) or 0 }
		return breakdown.system + breakdown.tools, breakdown
	end

	--- usage = the larger of the provider-reported usage (only while it belongs to the current
	--- context version) and the local estimate (oh-my-pi): messages plus system prompt and
	--- tool declarations — after a compaction the provider's number is void, and the estimate
	--- alone must not leave those out
	function m.measure(msgs)
		local ag = ctx.agent --[[@as mare.AgentSpi]]
		local used = estimate(msgs or (S.transaction and S.transaction.messages) or ag:messages()) + m.overhead()
		if
			not S.transaction
			and S.svc.usage
			and S.usage_version == S.version
			and (not S.prepared or S.usage_model == S.prepared.model.ref)
		then
			used = math.max(used, S.svc.usage:context_tokens() or 0)
		end
		return used
	end

	--- The exact request-side cost outside the persisted history, including hook additions.
	function m.request_tokens(req)
		assert(type(req.system or "") == "string", "compaction: request system must be text")
		assert(type(req.messages) == "table", "compaction: request messages must be an array")
		local msg_count = #req.messages
		for k in pairs(req.messages) do
			if math.type(k) ~= "integer" or k < 1 or k > msg_count then
				error("compaction: request messages must be an array", 0)
			end
		end
		mare.json.encode_strict(req.tools or {})
		if req.output_schema ~= nil then
			mare.json.encode_strict(req.output_schema)
		end
		local breakdown =
			{ system = tokens(req.system or ""), tools = #(req.tools or {}) > 0 and tokens(req.tools) or 0 }
		local total = breakdown.system + breakdown.tools
		if req.output_schema ~= nil then
			total = total + tokens(req.output_schema)
		end
		for _, message in ipairs(req.messages) do
			mare.json.encode_strict(message)
			total = total + msg_tokens(message)
		end
		return total, breakdown
	end

	function m.changed(new, prepared_overhead, notify)
		S.version = S.version + 1 -- older usage is void until a request reports on this context
		if S.prepared then
			S.prepared.history = mare_lib.copy_deep(new)
		end
		if S.svc.usage then
			S.svc.usage:set_context(estimate(new) + (prepared_overhead or m.overhead()), { notify = notify ~= false })
		end
	end

	-- Observers run after the durable context/model publication, never inside the guard.
	-- Their failure cannot turn an already committed context into a discarded result.
	function m.notify(new)
		local ok, err = pcall(function()
			ctx.bus:emit("agent/messages-replaced", { messages = new })
			if S.svc.usage then
				ctx.bus:emit("usage/changed", S.svc.usage:totals())
			end
		end)
		if not ok then
			pcall(mare.log, "warn", "context committed; observer failed: " .. tostring(err))
		end
	end

	--- budgets(model) -> {limit, window, reserved, message, pressure} | nil, configuration error
	--- (dsh compaction-basic config.ts:172-190)
	local function number(value, label, minimum, maximum, integer)
		if
			type(value) ~= "number"
			or value ~= value
			or value == math.huge
			or value == -math.huge
			or value < minimum
			or (maximum and value > maximum)
			or (integer and value % 1 ~= 0)
		then
			return nil, "compaction: invalid " .. label
		end
		return value
	end

	local function thresholds(values, label)
		for _, spec in ipairs({
			{ "ratio", 0, 1, false },
			{ "percent", 0, 100, false },
			{ "tokens", 1, nil, true },
			{ "headroom_tokens", 0, nil, true },
		}) do
			local key = spec[1]
			local value = values[key]
			if value ~= nil then
				local valid, err = number(value, label .. key, spec[2], spec[3], spec[4])
				if not valid or ((key == "ratio" or key == "percent") and value == 0) then
					return nil, err or ("compaction: invalid " .. label .. key)
				end
			end
		end
		return true
	end

	function m.validate_config()
		if cfg.summary_max_tokens ~= nil then
			local _, err = number(cfg.summary_max_tokens, "compact.summary_max_tokens", 1, nil, true)
			if err then
				return nil, err
			end
		end
		local ok, err = thresholds({
			ratio = cfg.threshold_ratio,
			percent = cfg.threshold_percent,
			tokens = cfg.threshold_tokens,
			headroom_tokens = cfg.headroom_tokens,
		}, "compact.")
		if not ok then
			return nil, err
		end
		for ref, per in pairs(cfg.model_thresholds or {}) do
			if type(per) ~= "table" then
				return nil, "compaction: invalid model threshold for " .. tostring(ref)
			end
			ok, err = thresholds(per, "compact.model_thresholds." .. tostring(ref) .. ".")
			if not ok then
				return nil, err
			end
		end
		return true
	end

	function m.budgets(model, request_max_tokens)
		if not model and S.prepared and request_max_tokens == nil then
			return S.prepared.budget
		end
		local valid, config_error = m.validate_config()
		if not valid then
			return nil, config_error
		end
		model = model or S.target_model or ctx.llm:current()
		local window = model and model.context_window
		if window == nil then
			window = 128000
		end
		local name = model and (model.ref or model.id) or "the model"
		local per = model and cfg.model_thresholds and cfg.model_thresholds[model.ref or ""] or {}
		local headroom = per.headroom_tokens or cfg.headroom_tokens
		local reserved = mare_lib.output_limit(request_max_tokens, model and model.max_output)
		local _, window_error = number(window, tostring(name) .. " context_window", 1, nil, true)
		local reserved_error = not reserved and ("compaction: invalid " .. tostring(name) .. " max_output/max_tokens")
		if window_error or reserved_error then
			return nil, window_error or reserved_error
		end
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
			limit = math.min(limit, pressure),
			window = window,
			reserved = reserved,
			message = message,
			pressure = pressure,
			headroom = headroom,
		}
	end

	function m.threshold(model)
		if S.prepared and (not model or model.ref == S.prepared.model.ref) then
			return S.prepared.budget.limit
		end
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
			ctx.bus:emit("notice", { level = "error", text = err })
			if mare.ui.connected() then
				ui.notify(err, "error")
			end
		end
		return err
	end

	return m
end

return M
