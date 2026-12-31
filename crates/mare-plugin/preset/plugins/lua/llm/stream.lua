-- llm.stream: streaming with retries, model fallback, remote compaction;
-- part of the `llm` plugin (plugins/llm.lua), loaded at the start of its apply.
-- This file keeps the side-request tracking, one model's request preparation and the public
-- entries; the attempt loop (llm/stream_attempt), the result messages (llm/stream_result) and
-- `fallback_models` (llm/stream_fallback) get the per-call state as an explicit table.
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local providers, lib, llm = D.providers, D.lib, D.llm
	local IDLE_MULT = D.IDLE_MULT
	local params = D.params
	local transform_messages = D.history.transform_messages
	local side_calls = D.side_calls or {}
	local send_meta = D._send_meta or setmetatable({}, { __mode = "k" })
	D._send_meta = send_meta
	local projection = require("llm.projection")

	local function tool_names(tools)
		local names = {}
		if type(tools) == "table" then
			for _, tool in ipairs(tools) do
				if type(tool) == "table" and type(tool.name) == "string" then
					names[#names + 1] = tool.name
				end
			end
		end
		return names
	end

	--- Track auxiliary work until its result and usage event have both been handled.
	--- The token is a child of the caller's token, so either owner can cancel it.
	local function with_side_request(req, run)
		local failure = mare.task.session_error()
		if failure then
			error(failure, 0)
		end
		if (req.purpose or "other") == "agent" then
			return run(req, nil)
		end
		local copy = {}
		for k, v in pairs(req) do
			copy[k] = v
		end
		if D.is_tools_constrained(req) and D.constrained_requests then
			D.constrained_requests[copy] = true
		end
		local session = D.follow.session()
		local info = session and session.info and session:info() or nil
		local usage_owner = info and info.session_id or nil
		local usage_at = info and info.leaf_entry_id or nil
		local usage_meta = { owner = usage_owner, at = usage_at }
		copy.cancel = req.cancel and req.cancel:child() or mare.task.token()
		local entry = { owner = usage_owner, token = copy.cancel }
		side_calls[entry] = true
		local side_guard <close> = lib.guard(function()
			side_calls[entry] = nil
		end)
		local result = table.pack(pcall(run, copy, usage_meta, entry))
		if not result[1] then
			error(result[2], 0)
		end
		return table.unpack(result, 2, result.n)
	end

	local function cancel_entry(entry)
		entry.token:cancel()
		if entry.extra_tokens then
			for _, tok in ipairs(entry.extra_tokens) do
				tok:cancel()
			end
		end
	end

	function llm.cancel_side_requests(_, _, owner)
		for entry in pairs(side_calls) do
			if entry.owner == owner then
				cancel_entry(entry)
			end
		end
	end

	function llm.side_requests_pending(_, _, owner)
		for entry in pairs(side_calls) do
			if entry.owner == owner then
				return true
			end
		end
		return false
	end

	ctx:effect(function()
		return function()
			for entry in pairs(side_calls) do
				cancel_entry(entry)
			end
		end
	end, "llm side calls")

	local R = require("llm.stream_result")(D)
	local err_text = R.err_text
	local attempts = require("llm.stream_attempt")(D, R, tool_names, send_meta)

	--- Stream a completion with retries (only before any content arrived).
	---@param req mare.LlmRequest
	function llm.stream(self, caller, req, sink, control, explicit_usage_meta, tools_tracker)
		local req_cancel = req.cancel
		local tools_constrained = D.is_tools_constrained(req)
		local mare_code = D.errors.mare_code
		local model = req.model or self:current(caller)
		local readiness = require("llm.readiness")
		if not model then
			lib.fail("llm.no_model", readiness.no_model())
		end
		if model.provider then
			if D.catalog.ensure_loaded(model.provider) then
				local hydrated = model.ref and self:resolve(caller, model.ref) or nil
				if hydrated then
					model = hydrated
				end
			end
		end
		local p = providers[model.provider]
		if not p then
			error("provider not available: " .. tostring(model.provider))
		end
		-- per-provider retries and timeouts (mare.provider{ retries, stream_idle_timeout_ms })
		local pcfg = D.api_keys.provider_cfg(model.provider)
		local retries = tonumber(pcfg.retries) or cfg.retries
		-- missing credentials: say how to provide them for this frontend (headless: `mare login`
		-- or the variable, not /login) or the provider's `login_hint`; a key
		-- command is always tried. The agent's prompts are refused earlier, by request/ready.
		local missing = readiness.missing_credentials(p, pcfg, function(name)
			return D.how_to_login(name)
		end)
		if missing then
			return {
				role = "assistant",
				content = mare.json.array(),
				stop_reason = "error",
				error = missing,
				error_kind = "auth",
				error_code = mare_code("auth"),
				error_data = { kind = "auth", error_code = mare_code("auth"), provider = model.provider },
				model_id = model.id,
				provider_id = model.provider,
			}
		end
		local gateway, source, wire_route, route_error, auth, resolved = D.routes.route_of(model)
		if route_error then
			return {
				role = "assistant",
				content = mare.json.array(),
				stop_reason = "error",
				error = route_error,
				error_kind = "invalid",
				error_code = mare_code("invalid"),
				error_data = { kind = "invalid", error_code = mare_code("invalid"), provider = model.provider },
				model_id = model.id,
				provider_id = model.provider,
			}
		end
		-- the provider sees a converted copy; the caller's (session's) history is untouched
		do
			local copy = {}
			for k, v in pairs(req) do
				copy[k] = v
			end
			-- a provider with several routes: thinking from another route of the same model is not
			-- replayed (a message without one went over the provider's default route)
			local route = p.routes and gateway or nil
			copy.routes = {
				gateway = gateway,
				source = source,
				wire = wire_route,
				auth = auth,
				config = resolved and resolved.config,
				describe = resolved and resolved.describe,
				stream = resolved and resolved.stream,
			}
			-- every request of a session carries its id, auxiliary ones (summaries, titles)
			-- included: providers key per-session headers on it (e.g. `x-opencode-session`)
			if copy.session_id == nil then
				local S = D.follow.session()
				local info = S and S.info and S:info()
				copy.session_id = info and info.session_id or nil
			end
			local wire_name = (resolved and resolved.config and resolved.config.wire) or p.wire or wire_route
			local wire_media = (resolved and resolved.describe and resolved.describe.media)
				or D.routes.wire_media_of(model)
			copy.messages = transform_messages(
				req.messages or {},
				model,
				req.tools,
				p.tool_id_policy,
				route,
				p.route,
				wire_name,
				req.no_images == true,
				{
					wire_media = wire_media,
					purpose = req.purpose or "other",
					media_omit = req.media_omit,
					session_id = copy.session_id,
					spill = D.follow.spill and D.follow.spill() or nil,
				}
			)
			req = copy
		end
		if req.output_schema ~= nil then
			local ok_schema, compiled = pcall(mare.schema.compile_output, req.output_schema)
			if not ok_schema then
				return {
					role = "assistant",
					content = mare.json.array(),
					stop_reason = "error",
					error = "invalid output_schema: " .. tostring(compiled),
					error_kind = "invalid",
					error_code = mare_code("invalid"),
					error_data = { kind = "invalid", error_code = mare_code("invalid"), provider = model.provider },
					model_id = model.id,
					provider_id = model.provider,
				}
			end
			req.output_schema = compiled:value()
		end
		req.model = model
		-- the model's parameters by layer (llm/params): the effort the session / config / model
		-- default asks for, adjusted to what the model offers (never silently: llm/params-adjusted
		-- and /profile); an explicit req.effort is sent as it is
		local overlay = req.params_overlay
		if overlay and overlay.route ~= wire_route then
			return {
				role = "assistant",
				content = mare.json.array(),
				stop_reason = "error",
				error = "the provider route changed after request parameters were prepared",
				error_kind = "invalid",
				error_code = mare_code("invalid"),
				error_data = { kind = "invalid", error_code = mare_code("invalid"), provider = model.provider },
				model_id = model.id,
				provider_id = model.provider,
			}
		end
		local selected, selection_error = params.resolve_request(req, wire_route, overlay)
		if not selected then
			return {
				role = "assistant",
				content = mare.json.array(),
				stop_reason = "error",
				error = selection_error,
				error_kind = "invalid",
				error_code = mare_code("invalid"),
				error_data = { kind = "invalid", error_code = mare_code("invalid"), provider = model.provider },
				model_id = model.id,
				provider_id = model.provider,
			}
		end
		-- idle watchdog, header timeout, and default first-event deadline for every provider
		-- (keep explicit req.first_event_timeout_ms untouched so send.lua resolves
		-- request -> endpoint -> computed default in one place)
		local idle = (tonumber(pcfg.stream_idle_timeout_ms) or cfg.stream_idle_timeout_ms or 300000)
			* (IDLE_MULT[req.effort or ""] or 1)
		req.idle_timeout_ms = req.idle_timeout_ms or idle
		req.header_timeout_ms = req.header_timeout_ms or idle
		local default_first_event_timeout_ms = idle
		req.sse_max_line_bytes = req.sse_max_line_bytes or cfg.sse_max_line_bytes
		req.sse_max_event_bytes = req.sse_max_event_bytes or cfg.sse_max_event_bytes
		-- this call's state for llm/stream_attempt and llm/stream_result: `usage_meta` and
		-- `partial` change while the attempts run, everything else is fixed for the call
		local st = {
			req = req,
			sink = sink,
			control = control,
			model = model,
			p = p,
			retries = retries,
			mare_code = mare_code,
			tools_constrained = tools_constrained,
			tools_tracker = tools_tracker,
			default_first_event_timeout_ms = default_first_event_timeout_ms,
			usage_meta = explicit_usage_meta,
			-- text streamed so far in the current attempt: an aborted / failed response keeps it,
			-- marked interrupted. Thinking and partial tool calls are not
			-- kept (unsigned thinking / cut-off arguments can't be replayed).
			partial = {},
		}
		local ok, res = pcall(attempts, st, req_cancel)
		if not ok then
			error(res, 0)
		end
		-- per-request token usage for usage / statusline plugins (each fallback attempt
		-- reports its own); the conversation's requests carry purpose "agent". A failure with
		-- nothing in it never becomes an assistant message (or is replaced by a fallback's).
		if (req.purpose or "other") == "agent" then
			R.emit_usage(st, res, res.stop_reason == "error" and #(res.content or {}) == 0)
		end
		return res
	end

	local stream_one = llm.stream
	local stream_with_fallback = require("llm.stream_fallback")(D, stream_one, tool_names)

	function llm.stream(self, caller, req, sink, control)
		return projection.call(with_side_request, req, function(owned, explicit_usage_meta, side_entry)
			return stream_with_fallback(self, caller, owned, sink, control, explicit_usage_meta, side_entry)
		end)
	end

	--- supports_remote_compact(model?) → whether compact_remote can work for the model: its
	--- provider has a compaction endpoint and the model doesn't opt out (remote_compact = false).
	--- The compact plugin checks this before preparing a remote request (offloading images).
	function llm.supports_remote_compact(self, caller, model)
		model = model or self:current(caller)
		local p = model and providers[model.provider]
		return (p and p.compact and model.remote_compact ~= false) and true or false
	end

	--- Provider-side compaction. Returns
	--- {items, model, provider} | nil, err ("unsupported" when the provider has none).
	local function compact_remote(self, caller, req, explicit_usage_meta)
		local model = req.model or self:current(caller)
		if not self:supports_remote_compact(caller, model) then
			return nil, "unsupported", "unsupported"
		end
		local p = providers[model.provider]
		req.model = model
		if req.effort == nil then
			req.effort = self:clamp_effort(caller, model)
		end
		local request_params = {}
		for k, v in pairs(req.params or {}) do
			request_params[k] = v
		end
		request_params.effort = request_params.effort or req.effort
		req.params = request_params
		local ok, res, err, kind, failed_usage, failed_subscription = pcall(p.compact, projection.request(req))
		res, err = projection.message(res), projection.message(err)
		local compact_usage_meta = explicit_usage_meta
		local function emit_compact_usage(usage, subscription)
			if type(usage) == "table" then
				ctx.bus:emit("llm/usage", {
					usage = usage,
					model_ref = model.ref,
					provider_id = model.provider,
					subscription = subscription,
					purpose = req.purpose or "compact",
					session_id = compact_usage_meta and compact_usage_meta.owner or nil,
					leaf_entry_id = compact_usage_meta and compact_usage_meta.at or nil,
				})
			end
		end
		if not ok then
			if type(res) == "table" then
				emit_compact_usage(res.usage, res.subscription)
			end
			return nil, err_text(res), "server"
		end
		if not res then
			emit_compact_usage(failed_usage, failed_subscription)
			-- kind: "cancelled" / "policy" stop compaction; anything else falls back to local
			return nil, err or "remote compaction failed", kind or "server"
		end
		res.provider_id = model.provider
		res.model_id = res.model_id or res.model or model.id
		res.provider, res.model = nil, nil
		emit_compact_usage(res.usage, res.subscription)
		return res
	end

	function llm.compact_remote(self, caller, req)
		return projection.call(with_side_request, req, function(owned, explicit_usage_meta)
			return compact_remote(self, caller, owned, explicit_usage_meta)
		end)
	end

	--- Non-streaming convenience: returns assistant message.
	function llm.complete(self, caller, req)
		return self:stream(caller, req, nil)
	end

	--- Plain text of an assistant message (including fallback text on dotted extension blocks).
	function llm.text_of(_, _, msg)
		local out = {}
		for _, b in ipairs(msg and msg.content or {}) do
			if type(b) == "table" and type(b.text) == "string" then
				if b.type == "text" or (type(b.type) == "string" and b.type:find(".", 1, true) ~= nil) then
					out[#out + 1] = b.text
				end
			end
		end
		return table.concat(out)
	end
end
