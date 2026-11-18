-- The send path for spec-based model wires. Legacy stream functions are adapted in routes.lua
-- until their wires migrate. Retry and fallback between attempts remain in llm.stream.
return function(D)
	local ctx, llm, lib = D.ctx, D.llm, D.lib

	local function extracted(spec, payload)
		local api = spec.error and spec.error(payload)
		if type(api) ~= "table" then
			return nil
		end
		local out = {}
		for k, v in pairs(api) do
			out[k] = v
		end
		out.code = out.api_code or out.code
		out.type = out.api_type or out.type
		return out
	end

	return function(spec, endpoint, req, sink)
		if type(endpoint) == "function" then
			endpoint = endpoint(req)
		end
		-- Give the encoder a request-local view of configuration; it must not read changing
		-- process configuration while encoding a request.
		local view = {}
		for k, v in pairs(endpoint) do
			view[k] = v
		end
		view.provider_config = (mare.config.providers or {})[endpoint.provider]
		view.global_config = { cache_retention = mare.config.cache_retention }
		view.wire_config = spec.config
		endpoint = view
		local wire, state = spec.encode(req, endpoint)
		wire.method = wire.method or "POST"
		local method = wire.method
		wire.provider = endpoint.provider
		wire.model = wire.model or req.model.id
		wire.headers = wire.headers or {}
		local guard_tools = lib.guard_tool_declarations(wire.body)
		llm.apply_params(nil, nil, req, wire)

		-- Parameter mappings must not retain or replace credentials. Configured provider headers
		-- are merged afterward, as they were in the legacy providers.
		local headers = {}
		for name, value in pairs(wire.headers) do
			headers[name] = value
		end
		local auth = endpoint.auth or (type(spec.auth) == "table" and spec.auth[1])
		if endpoint.key ~= nil and auth then
			local auth_name = auth == "bearer" and "authorization" or auth
			for name in pairs(headers) do
				if type(name) == "string" and string.lower(name) == string.lower(auth_name) then
					headers[name] = nil
				end
			end
			headers[auth_name] = auth == "bearer" and ("Bearer " .. endpoint.key) or endpoint.key
		end
		for _, field in ipairs(endpoint.drop_fields or {}) do
			wire.body[field] = nil
		end
		for name, value in pairs(endpoint.headers or {}) do
			headers[name] = value
		end
		wire.headers = headers
		if spec.finalize then
			spec.finalize(req, endpoint, wire, state)
		end
		wire = ctx.bus:waterfall("provider/request", wire) or wire
		guard_tools(wire)

		local function dispatch()
			local custom = ctx.bus:bail("provider/transport", {
				provider = endpoint.provider,
				transport = endpoint.transport,
				request = wire,
				cancel = req.cancel,
				fresh = req.fresh_connection,
				session_id = req.session_id,
				credential_id = endpoint.credential_id,
				proxy = wire.proxy,
			})
			guard_tools(wire)
			if custom ~= nil then
				return custom
			end
			local ok, response = pcall(mare.http.request, {
				method = wire.method or method,
				url = wire.url,
				headers = wire.headers,
				json = wire.body,
				cancel = req.cancel,
				fresh = req.fresh_connection,
				proxy = wire.proxy,
				connect_timeout_ms = wire.connect_timeout_ms,
				idle_timeout_ms = req.idle_timeout_ms,
				header_timeout_ms = req.header_timeout_ms,
				sse_max_line_bytes = req.sse_max_line_bytes,
				sse_max_event_bytes = req.sse_max_event_bytes,
				redirect = "same-origin",
			})
			if not ok then
				error({ message = tostring(response) })
			end
			return response
		end

		-- S4 will own raw error classification. Until then, keep the existing mapping options
		-- and classify HTTP and stream errors at this shared boundary.
		local err_opts = {}
		for k, v in pairs(spec.legacy_error_options or {}) do
			err_opts[k] = v
		end
		if spec.error then
			err_opts.extract = function(payload)
				return extracted(spec, payload)
			end
		end
		local label = endpoint.label or endpoint.provider or "provider"
		local response = dispatch()
		if not response.ok then
			local err = llm.http_error(nil, nil, label, response, err_opts)
			if spec.retry and spec.retry(wire, err) then
				response = dispatch()
			else
				error(err, 0)
			end
		end
		if not response.ok then
			error(llm.http_error(nil, nil, label, response, err_opts), 0)
		end

		local result = table.pack(pcall(function()
			local decoder = spec.decoder(sink, { endpoint = endpoint, request = wire })
			local ctype = ""
			for name, value in pairs(response.headers or {}) do
				if type(name) == "string" and string.lower(name) == "content-type" then
					ctype = string.lower(tostring(value))
					break
				end
			end
			if ctype ~= "" and not ctype:find("text/event-stream", 1, true) then
				if not decoder.body then
					error({ message = label .. ": unexpected non-streaming response", kind = "malformed_response" }, 0)
				end
				decoder.body(response:text(), response.headers or {})
			else
				local bus, waterfall = ctx.bus, ctx.bus.waterfall
				while true do
					local ev = response:next_event()
					if not ev then
						break
					end
					ev = waterfall(bus, "provider/event", ev, { provider = endpoint.provider }) or ev
					if decoder.event(ev) then
						break
					end
				end
			end
			return decoder.finish()
		end))
		llm.close_response(nil, nil, response)
		if not result[1] then
			local err = result[2]
			if type(err) == "table" and err.source == "stream" and err.payload ~= nil then
				err = llm.stream_error(nil, nil, label, extracted(spec, err.payload) or err.payload, err_opts)
			end
			error(err, 0)
		end
		return table.unpack(result, 2, result.n)
	end
end
