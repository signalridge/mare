-- Anthropic Messages wire: encode requests and decode events. Sending and classification live
-- in llm.send; the temporary compatibility callbacks preserve existing wire behavior until S4.
return function(D)
	local cfg, M = D.cfg, D.M

	local function encode(req, endpoint)
		local cfg = endpoint.wire_config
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
		local prov_cfg = endpoint.provider_config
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
			lib.resolve_cache_retention(req, model, prov_cfg, plugin_cfg, route_cfg, endpoint.global_config)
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
		return {
			method = "POST",
			url = endpoint.url,
			headers = headers,
			body = body,
		}, { has_deferred = has_deferred, tools = tools }
	end

	local function finalize(req, endpoint, wire, state)
		local headers, body, model = wire.headers, wire.body, req.model
		local has_deferred, tools = state.has_deferred, state.tools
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
	end

	local function extract(payload)
		if type(payload) ~= "table" then
			return nil
		end
		local api = type(payload.error) == "table" and payload.error or payload
		return {
			api_code = api.code,
			api_type = api.type,
			message = api.message,
			status = api.status,
			request_id = api.request_id,
			trace_id = api.trace_id,
		}
	end

	local function retry(wire, err)
		if
			(err.status ~= 400 and err.status ~= 422)
			or type(wire.body.thinking) ~= "table"
			or wire.body.thinking.type ~= "disabled"
		then
			return false
		end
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
			wire.body.thinking = msg:find("between_tools", 1, true) and { type = "between_tools" } or nil
			return true
		end
		return false
	end

	return {
		name = "anthropic-messages",
		config = cfg,
		route = "anthropic",
		path = "/v1/messages",
		auth = { "x-api-key", "bearer" },
		encode = encode,
		finalize = finalize,
		error = extract,
		retry = retry,
		legacy_error_options = {
			overflow = M.OVERFLOW,
			image_limit = M.IMAGE_LIMIT,
			map = function(err, api)
				local kind = M.ERROR_KINDS[api.type]
				if kind and not (kind == "invalid" and err.kind) then
					err.kind = kind
				end
			end,
		},
		decoder = function(sink, context)
			local endpoint, wire = context.endpoint, context.request
			local parser = M.new_parser(sink, function(api)
				return { source = "stream", payload = api }
			end, {
				is_openrouter = require("mare_lib").is_openrouter(
					endpoint.provider or endpoint.name or endpoint.label,
					wire.url
				),
			})
			return { event = parser.feed, finish = parser.finish }
		end,
	}
end
