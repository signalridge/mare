-- provider-anthropic.stream: one Messages API request on an endpoint — build the body, apply the
-- model's parameters, send it (provider/request, provider/transport, HTTP SSE), map the errors and
-- parse the stream. Shared by the `anthropic` provider and any provider that routes a model over
-- the Anthropic wire (llm wire "anthropic-messages"; provider-opencode-go). Part of the
-- `provider-anthropic` plugin (plugins/provider-anthropic.lua), loaded in its apply.
--
-- endpoint = { provider, label, url, key, auth = "x-api-key" (default) | "bearer",
--   headers = { extra request headers, merged last }, transport, drop_fields = { body fields the
--   endpoint rejects },
--   replay_unsigned_thinking = replay unsigned thinking within the current tool loop }
return function(D)
	local ctx, cfg, llm, M = D.ctx, D.cfg, D.llm, D.M
	ctx:declare_local("provider/request")
	ctx:declare_local("provider/event")
	ctx:declare_local("provider/transport")

	local function stream(endpoint, req, sink)
		local model = req.model
		local max_tokens = req.max_tokens or model.max_output or cfg.default_max_output
		local schema_sanitize = require("mare_lib.schema_sanitize")
		local ep_name = endpoint.name or endpoint.id or "anthropic"
		local dialect = schema_sanitize.detect_dialect(ep_name, endpoint.base_url, model.id, { route = "anthropic" })
		local tools = M.convert_tools(req.tools, dialect)
		local deferred_tools = {}
		local has_deferred = false
		for _, t in ipairs(tools) do
			if t.defer_loading then
				deferred_tools[t.name] = true
				has_deferred = true
			end
		end
		local lib = require("mare_lib")
		local prov_cfg = endpoint.provider and (mare.config.providers or {})[endpoint.provider] or nil
		local route_cfg = (endpoint.route_cache_retention ~= nil or endpoint.route_supports_long_cache_retention ~= nil)
				and {
					cache_retention = endpoint.route_cache_retention,
					supports_long_cache_retention = endpoint.route_supports_long_cache_retention,
				}
			or nil
		local plugin_cfg = endpoint.provider == "anthropic" and cfg
			or (
				(endpoint.plugin_cache_retention ~= nil or endpoint.plugin_supports_long_cache_retention ~= nil)
					and {
						cache_retention = endpoint.plugin_cache_retention,
						supports_long_cache_retention = endpoint.plugin_supports_long_cache_retention,
					}
				or nil
			)
		local retention, read_only, supports_long =
			lib.resolve_cache_retention(req, model, prov_cfg, plugin_cfg, route_cfg)
		local cache_control = lib.anthropic_cache_control(retention, supports_long, read_only)
		local body = {
			model = model.id,
			max_tokens = max_tokens,
			stream = true,
			messages = M.convert_messages(req.messages, cache_control == nil, {
				provider = endpoint.provider,
				replay_unsigned = endpoint.replay_unsigned_thinking,
				deferred_tools = has_deferred and deferred_tools or nil,
				cache_control = cache_control,
			}),
		}
		if req.system and req.system ~= "" then
			-- req.cache == false / "read" or cache_retention == "none": don't write the prompt cache
			body.system = {
				{
					type = "text",
					text = req.system,
					cache_control = cache_control and { type = cache_control.type, ttl = cache_control.ttl } or nil,
				},
			}
		end
		if #tools > 0 then
			body.tools = tools
			if req.tool_choice == "none" then
				body.tool_choice = { type = "none" } -- summary requests (SPEC §5.5.1)
			end
		end
		local guard_tools = require("mare_lib").guard_tool_declarations(body)
		if req.output_schema ~= nil then
			local out_dialect = schema_sanitize.detect_dialect(
				ep_name,
				endpoint.base_url,
				model.id,
				{ route = "anthropic", output_schema = true }
			)
			body.output_config = body.output_config or {}
			body.output_config.format = {
				type = "json_schema",
				schema = schema_sanitize.sanitize(req.output_schema, out_dialect),
			}
		end
		local headers = {
			["anthropic-version"] = M.VERSION,
			["accept"] = "text/event-stream",
		}
		-- the model's parameters (effort → adaptive thinking or a thinking budget; the
		-- mappings are registered by the plugins that own the route)
		llm:apply_params(req, { body = body, headers = headers })
		local mapped_headers = headers
		headers = {}
		for name, value in next, mapped_headers do
			headers[name] = value
		end
		local auth_name = endpoint.auth == "bearer" and "authorization" or "x-api-key"
		for name in pairs(headers) do
			if type(name) == "string" and string.lower(name) == auth_name then
				headers[name] = nil
			end
		end
		headers[auth_name] = endpoint.auth == "bearer" and ("Bearer " .. endpoint.key) or endpoint.key
		for _, f in ipairs(endpoint.drop_fields or {}) do
			body[f] = nil
		end
		-- extension points (SPEC §4 "能接入", like provider-openai): rewrite the wire request,
		-- let a transport plugin take it (bail → a response with :next_event()), else HTTP SSE
		for k, v in pairs(endpoint.headers or {}) do
			headers[k] = v
		end
		local function add_beta(tag)
			local beta_key
			for k in pairs(headers) do
				if type(k) == "string" and string.lower(k) == "anthropic-beta" then
					beta_key = k
					break
				end
			end
			beta_key = beta_key or "anthropic-beta"
			local cur = headers[beta_key]
			if type(cur) == "string" and cur ~= "" then
				if not cur:find(tag, 1, true) then
					headers[beta_key] = cur .. "," .. tag
				end
			else
				headers[beta_key] = tag
			end
		end
		if has_deferred then
			add_beta("advanced-tool-use-2025-11-20")
		end
		if #tools > 0 and endpoint.fine_grained_tool_streaming ~= false then
			add_beta("fine-grained-tool-streaming-2025-05-14")
		end
		if not model.adaptive and type(body.thinking) == "table" and body.thinking.type == "enabled" then
			add_beta("interleaved-thinking-2025-05-14")
		end
		local wire = {
			provider = endpoint.provider,
			url = endpoint.url,
			headers = headers,
			body = body,
			model = model.id,
		}
		wire = ctx:waterfall_local("provider/request", wire) or wire
		guard_tools(wire)
		local function dispatch(w)
			local custom = ctx:bail_local(
				"provider/transport",
				{ provider = endpoint.provider, transport = endpoint.transport, request = w, cancel = req.cancel }
			)
			guard_tools(w)
			if custom ~= nil then
				return custom
			end
			local ok, r = pcall(mare.http.request, {
				method = "POST",
				url = w.url,
				headers = w.headers,
				json = w.body,
				cancel = req.cancel,
				fresh = req.fresh_connection,
				-- mare.provider{ proxy, connect_timeout_ms } (set by llm on provider/request)
				proxy = w.proxy,
				connect_timeout_ms = w.connect_timeout_ms,
				idle_timeout_ms = req.idle_timeout_ms,
				header_timeout_ms = req.header_timeout_ms,
				sse_max_line_bytes = req.sse_max_line_bytes,
				sse_max_event_bytes = req.sse_max_event_bytes,
				redirect = "same-origin",
			})
			if not ok then
				error({ message = tostring(r) })
			end
			return r
		end
		local err_opts = {
			overflow = M.OVERFLOW,
			image_limit = M.IMAGE_LIMIT,
			map = function(err, api)
				-- the API's error type wins, except over a context overflow already detected
				local kind = M.ERROR_KINDS[api.type]
				if kind and not (kind == "invalid" and err.kind) then
					err.kind = kind
				end
			end,
		}
		local resp = dispatch(wire)
		-- Compatible Messages endpoints (e.g. DeepSeek/GLM/MiniMax or Sonnet 5.5) can reject
		-- `thinking: { type = "disabled" }` with 400/422; strip `thinking` (or switch to
		-- `between_tools` when explicitly requested) and retry once.
		if not resp.ok then
			local err = llm:http_error(endpoint.label, resp, err_opts)
			if
				(resp.status == 400 or resp.status == 422)
				and type(wire.body.thinking) == "table"
				and wire.body.thinking.type == "disabled"
			then
				local msg = type(err.message) == "string" and err.message:lower() or ""
				if
					msg:find("thinking", 1, true)
					and (
						msg:find("disabled", 1, true)
						or msg:find("not supported", 1, true)
						or msg:find("enabled", 1, true)
						or msg:find("between_tools", 1, true)
					)
				then
					if msg:find("between_tools", 1, true) then
						wire.body.thinking = { type = "between_tools" }
					else
						wire.body.thinking = nil
					end
					resp = dispatch(wire)
				else
					error(err)
				end
			else
				error(err)
			end
		end
		if not resp.ok then
			error(llm:http_error(endpoint.label, resp, err_opts))
		end
		local P = M.new_parser(sink, function(e)
			return llm:stream_error(endpoint.label, e, err_opts)
		end, {
			is_openrouter = require("mare_lib").is_openrouter(
				endpoint.provider or endpoint.name or endpoint.label,
				wire.url
			),
		})
		-- raw stream events for observers, only dispatched when someone listens (per chunk)
		local hook_events = ctx:has_local_listeners("provider/event")
		-- closed on every exit (end, error, cancel): the connection is released now, not at GC
		return require("mare_lib").with_response(llm, resp, function()
			while true do
				local ev = resp:next_event()
				if not ev then
					break
				end
				if hook_events then
					ev = ctx:waterfall_local("provider/event", ev, { provider = endpoint.provider }) or ev
				end
				if P.feed(ev) then
					break
				end
			end
			return P.finish()
		end)
	end

	return stream
end
