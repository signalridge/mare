-- The send path for spec-based model wires. Retry and fallback between attempts remain in llm.stream.
return function(D)
	local ctx, llm, lib = D.ctx, D.llm, D.lib

	---@param req mare.LlmRequest
	return function(spec, endpoint_arg, req, sink)
		local endpoint, wire, state, method, guard_tools, err_opts, label, last_selected_names
		local function encode_and_prepare()
			last_selected_names = nil
			local resolved = type(endpoint_arg) == "function" and endpoint_arg(req) or endpoint_arg
			-- Give the encoder a request-local view of configuration; it must not read changing
			-- process configuration while encoding a request.
			local view = {}
			for k, v in pairs(resolved) do
				view[k] = v
			end
			view.provider_config = D.api_keys.provider_cfg(resolved.provider)
			view.user_provider_config = D.directory.user_provider_config(resolved.provider)
			view.preset_config = D.directory.preset_config(resolved.provider)
			view.global_config = { cache_retention = mare.config.cache_retention }
			view.wire_config = spec.config
			endpoint = view

			-- Single wire-level tool filter site: screen tools once before encoding, narrow the
			-- caller's local dispatch bindings to the exact same kept set, and degrade any
			-- historical calls/results for omitted tools.
			local encode_req = req
			if type(spec.filter_tools) == "function" and type(req.tools) == "table" and #req.tools > 0 then
				local meta = {
					provider = endpoint.provider or (req.model and req.model.provider) or nil,
					model = req.model,
					dialect = endpoint.dialect,
					base_url = endpoint.base_url,
				}
				local filtered = spec.filter_tools(req.tools, req, meta)
				if type(filtered) == "table" then
					local kept_names = {}
					for _, tool in ipairs(filtered) do
						if type(tool) == "table" and type(tool.name) == "string" then
							kept_names[#kept_names + 1] = tool.name
						end
					end
					if type(sink) == "function" then
						sink({ type = "tools_selected", names = kept_names })
					end
					last_selected_names = kept_names
					local copy = {}
					for k, v in pairs(req) do
						copy[k] = v
					end
					copy.tools = filtered
					if #filtered < #req.tools and type(req.messages) == "table" then
						local p = D.providers and req.model and D.providers[req.model.provider] or nil
						local route = (p and p.routes and req.routes and req.routes.gateway) or nil
						local wire_name = (req.routes and req.routes.wire) or spec.name
						local wire_media = (D.routes and D.routes.wire_media_of and D.routes.wire_media_of(req.model))
							or (req.routes and req.routes.describe and req.routes.describe.media)
							or spec.media
						copy.messages = D.history.transform_messages(
							req.messages,
							req.model,
							filtered,
							p and p.tool_id_policy or nil,
							route,
							p and p.route or nil,
							wire_name,
							req.no_images == true,
							{
								wire_media = wire_media,
								purpose = req.purpose or "other",
								media_omit = req.media_omit,
								session_id = req.session_id,
								spill = D.follow and D.follow.spill and D.follow.spill() or nil,
							}
						)
					end
					encode_req = copy
				end
			end

			wire, state = spec.encode(encode_req, endpoint)
			wire.method = wire.method or "POST"
			method = wire.method
			wire.provider = endpoint.provider
			wire.model = wire.model or req.model.id
			wire.headers = wire.headers or {}
			guard_tools = lib.guard_tool_declarations(wire.body)
			if req.params_overlay then
				D.params.merge_overlay(wire, req.params_overlay)
			else
				llm.apply_params(nil, nil, req, wire)
			end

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
			headers = D.api_keys.apply_config_headers(headers, endpoint.provider)
			wire.headers = headers
			wire._config_headers_applied = true
			if spec.finalize then
				spec.finalize(req, endpoint, wire, state)
			end
			local active_meta = D._send_meta and (D._send_meta[req] or D._send_meta[sink]) or nil
			-- A reply-room retry reuses the overlay, but must honor the server's lower cap.
			if active_meta and active_meta.reply_cap then
				D.params.cap_output(wire.body, active_meta.reply_cap)
			end
			wire = ctx.bus:waterfall("provider/request", wire) or wire
			wire._config_headers_applied = nil
			guard_tools(wire)

			err_opts = {
				provider = endpoint.provider,
				wire_errors = spec.errors,
				no_reply_left = type(state) == "table" and state.no_reply_left == true or nil,
			}
			if spec.error then
				err_opts.extract = spec.error
			end
			label = endpoint.label or endpoint.provider or "provider"

			local limit_err = require("mare_lib").check_request_body_limit(req, endpoint, wire)
			if limit_err then
				error(limit_err, 0)
			end
		end

		encode_and_prepare()

		local function dispatch()
			local custom = ctx.bus:bail("provider/transport", {
				provider = endpoint.provider,
				label = label,
				transport = endpoint.transport,
				endpoint = endpoint,
				request = wire,
				cancel = req.cancel,
				fresh = req.fresh_connection,
				session_id = req.session_id,
				credential_id = endpoint.credential_id,
				proxy = wire.proxy,
				idle_timeout_ms = req.idle_timeout_ms or endpoint.idle_timeout_ms,
				connect_timeout_ms = wire.connect_timeout_ms or endpoint.connect_timeout_ms,
				no_reply_left = err_opts.no_reply_left,
			})
			guard_tools(wire)
			if type(custom) == "table" and custom.aborted then
				error({ message = custom.message or "request aborted", kind = "aborted", aborted = true }, 0)
			end
			if custom ~= nil then
				return custom
			end
			-- Request signing (SigV4, HMAC gateways) covers exactly what is sent: it runs on every
			-- dispatch (retries and 401 re-sends included), after the body and headers are final.
			-- An error fails the send; nothing goes out unsigned.
			if type(endpoint.sign) == "function" then
				endpoint.sign(wire)
			end
			local idle_ms = req.idle_timeout_ms or endpoint.idle_timeout_ms
			local has_progress = type(spec.is_progress) == "function"
			local active_meta = D._send_meta and (D._send_meta[req] or D._send_meta[sink]) or nil
			local ok, response = pcall(mare.http.request, {
				method = wire.method or method,
				url = wire.url,
				headers = wire.headers,
				json = wire.body,
				cancel = req.cancel,
				fresh = req.fresh_connection,
				proxy = wire.proxy,
				connect_timeout_ms = wire.connect_timeout_ms,
				idle_timeout_ms = idle_ms,
				header_timeout_ms = req.header_timeout_ms,
				first_event_timeout_ms = req.first_event_timeout_ms
					or endpoint.first_event_timeout_ms
					or (active_meta and active_meta.default_first_event_timeout_ms)
					or idle_ms,
				manual_progress = has_progress or nil,
				progress_idle_cap_ms = (has_progress and idle_ms and idle_ms > 0) and (idle_ms * 3) or nil,
				sse_max_line_bytes = req.sse_max_line_bytes,
				sse_max_event_bytes = req.sse_max_event_bytes,
				redirect = "same-origin",
			})
			if not ok then
				error({ message = tostring(response) })
			end
			return response
		end

		local function append_login_hint(msg, provider_name)
			if not (D.how_to_login and provider_name) then
				return msg
			end
			local text = tostring(msg or "")
			if text:find("/login ", 1, true) or text:find("mare login ", 1, true) then
				return text
			end
			return text .. " — " .. D.how_to_login(provider_name)
		end

		local response = dispatch()
		local retried_auth = false
		local on_unauth = endpoint.on_unauthorized
		if type(on_unauth) ~= "function" and D.providers and endpoint.provider then
			local p = D.providers[endpoint.provider]
			on_unauth = p and p.on_unauthorized
		end
		if not response.ok and response.status == 401 and type(on_unauth) == "function" then
			local ok_u, should_retry = pcall(on_unauth, {
				status = response.status,
				headers = response.headers,
				endpoint = endpoint,
				wire = wire,
			})
			if not ok_u then
				pcall(D.with_response, response, function() end)
				if type(should_retry) == "table" and should_retry.kind == "auth" then
					should_retry.message = append_login_hint(should_retry.message, endpoint.provider)
				end
				error(should_retry, 0)
			end
			if should_retry then
				local active_meta = D._send_meta and (D._send_meta[req] or D._send_meta[sink]) or nil
				if
					active_meta
					and active_meta.before_resend
					and not active_meta.before_resend(
						"auth",
						{ status = response.status, message = "unauthorized" },
						true
					)
				then
					pcall(D.with_response, response, function() end)
					error({ message = "session write failed before a retry", kind = "persist", _classified = true }, 0)
				end
				pcall(D.with_response, response, function() end)
				encode_and_prepare()
				retried_auth = true
				response = dispatch()
			end
		end
		if not response.ok then
			local err = llm.http_error(nil, nil, label, response, err_opts)
			if retried_auth and response.status == 401 then
				err.message = append_login_hint(err.message, endpoint.provider)
			end
			if spec.retry and spec.retry(wire, err) then
				local active_meta = D._send_meta and (D._send_meta[req] or D._send_meta[sink]) or nil
				if
					active_meta
					and active_meta.before_resend
					and not active_meta.before_resend(err.kind or "retry", err, false, last_selected_names)
				then
					pcall(D.with_response, response, function() end)
					error({ message = "session write failed before a retry", kind = "persist", _classified = true }, 0)
				end
				pcall(D.with_response, response, function() end)
				response = dispatch()
			else
				error(err, 0)
			end
		end
		if not response.ok then
			error(llm.http_error(nil, nil, label, response, err_opts), 0)
		end

		local ok, msg = pcall(D.with_response, response, function(resp)
			local decoder = spec.decoder(sink, {
				endpoint = endpoint,
				request = wire,
				response = resp,
				state = state,
			})
			local ctype = ""
			for name, value in pairs(resp.headers or {}) do
				if type(name) == "string" and string.lower(name) == "content-type" then
					ctype = string.lower(tostring(value))
					break
				end
			end
			if ctype ~= "" and not ctype:find("text/event-stream", 1, true) then
				if not decoder.body then
					error({ message = label .. ": unexpected non-streaming response", kind = "malformed_response" }, 0)
				end
				local MAX_NON_STREAM_BODY_BYTES = 64 * 1024 * 1024
				local body, truncated = resp:text({ max_bytes = MAX_NON_STREAM_BODY_BYTES })
				if truncated then
					error({
						message = label .. ": non-streaming response exceeded 64 MiB limit",
						kind = "malformed_response",
					}, 0)
				end
				decoder.body(body, resp.headers or {})
			else
				local bus, waterfall = ctx.bus, ctx.bus.waterfall
				local is_progress = type(spec.is_progress) == "function" and spec.is_progress or nil
				while true do
					local ev = resp:next_event()
					if not ev then
						break
					end
					local wf = waterfall(bus, "provider/event", { event = ev, provider = endpoint.provider })
					ev = (type(wf) == "table" and wf.event ~= nil and wf.event) or ev
					if is_progress and resp.mark_progress and is_progress(ev) then
						resp:mark_progress()
					end
					if decoder.event(ev) then
						break
					end
				end
			end
			return decoder.finish()
		end)
		if not ok then
			if type(msg) == "table" and msg.source == "stream" and msg.payload ~= nil then
				local payload = (spec.error and spec.error(msg.payload)) or msg.payload
				msg = llm.stream_error(nil, nil, label, payload, err_opts)
			end
			error(msg, 0)
		end
		return msg
	end
end
