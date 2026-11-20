-- provider-openai.websocket: Responses over a reused WebSocket and the HTTP fallback state;
-- part of the `provider-openai` plugin (plugins/provider-openai.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg, M = D.ctx, D.cfg, D.M
	local llm = D.auth.llm

	-- Responses over WebSocket (SPEC §4; Codex codex-api/src/endpoint/responses_websocket.rs,
	-- core/src/client.rs): `response.create` frames, the same JSON events as SSE, one
	-- connection per (session, provider, credential, proxy, endpoint) reused across turns.
	local WS_BETA = "responses_websockets=2026-02-06"
	local ws_conns = {} -- key → connection
	local ws_off = {} -- provider name → reason (fell back to HTTP for this session)
	local ws_failures = {} -- provider name → consecutive mid-stream failures
	local TERMINAL = { ["response.completed"] = true, ["response.incomplete"] = true, ["response.failed"] = true }
	local function effective_proxy(prov_name, ev_proxy, wire)
		local p = ev_proxy
			or (type(wire) == "table" and wire.proxy)
			or (prov_name and llm:provider_config(prov_name).proxy)
		return type(p) == "string" and p or ""
	end
	local function is_ws_target(ev)
		local ep = type(ev.endpoint) == "table" and ev.endpoint or nil
		local url = type(ev.request) == "table" and ev.request.url or nil
		if type(url) ~= "string" or not url:match("^https?://") then
			return false
		end
		return ev.provider == "openai" or (ep ~= nil and ep.websocket == true)
	end
	local function ws_wanted(ev_or_prov, url)
		local ev = (type(ev_or_prov) == "table" and ev_or_prov.request ~= nil) and ev_or_prov
			or {
				provider = type(ev_or_prov) == "table" and ev_or_prov.name or ev_or_prov,
				endpoint = type(ev_or_prov) == "table" and ev_or_prov or nil,
				transport = cfg.transport,
				request = { url = url },
			}
		local prov_name = ev.provider
		local target_url = type(ev.request) == "table" and ev.request.url or url
		if not is_ws_target(ev) then
			return false
		end
		local t = (ev.transport ~= nil and ev.transport) or cfg.transport or "auto"
		if t == "http" or ws_off[prov_name] then
			return false
		end
		if t == "websocket" then
			return true
		end
		local websocket_ok = (ev.endpoint and ev.endpoint.websocket) or prov_name == "openai"
		if t ~= "auto" or not websocket_ok then
			return false
		end
		-- the WebSocket client doesn't go through HTTP proxies: keep HTTP when one is set
		if effective_proxy(prov_name, ev.proxy, ev.request) ~= "" then
			return false
		end
		for _, k in ipairs({ "HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy" }) do
			if (mare.env(k) or "") ~= "" then
				return false
			end
		end
		local host = type(target_url) == "string" and target_url:match("^https?://([^/:]+)") or nil
		return host == "api.openai.com" or host == "chatgpt.com"
	end
	local function ws_url(url)
		return (url:gsub("^https://", "wss://"):gsub("^http://", "ws://"))
	end
	local function ws_pool_key(ev, wire)
		local prov_name = tostring(ev.provider or "")
		local proxy_part = effective_proxy(ev.provider, ev.proxy, wire)
		local cred_part = (type(ev.credential_id) == "string" and ev.credential_id ~= "") and ev.credential_id or ""
		local auth_part = "auth:" .. mare.crypto.sha256(tostring(wire.headers and wire.headers["authorization"] or ""))
		return mare.json.encode_strict({
			tostring(ev.session_id or ""),
			prov_name,
			cred_part,
			auth_part,
			proxy_part,
			tostring(wire.url or ""),
		})
	end
	--- a response-like object over a (reused) WebSocket, or nil + reason to fall back to HTTP
	local function ws_response(ev_or_prov, opt_wire, opt_req, opt_can_cap_reply)
		local ev = (type(ev_or_prov) == "table" and ev_or_prov.request ~= nil) and ev_or_prov
			or {
				provider = type(ev_or_prov) == "table" and ev_or_prov.name or ev_or_prov,
				label = type(ev_or_prov) == "table" and ev_or_prov.label or nil,
				request = opt_wire,
				session_id = opt_req and opt_req.session_id or nil,
				cancel = opt_req and opt_req.cancel or nil,
				idle_timeout_ms = opt_req and opt_req.idle_timeout_ms or nil,
				no_reply_left = opt_can_cap_reply == false,
			}
		local prov_name = ev.provider or "openai"
		local prov_label = ev.label or prov_name
		local wire = ev.request
		-- repeated mid-stream failures: give up on WebSocket for this session (Codex falls back
		-- to HTTPS once its WebSocket retries are used up)
		if (ws_failures[prov_name] or 0) >= 2 then
			return nil, "the WebSocket failed twice in a row"
		end
		local key = ws_pool_key(ev, wire)
		local headers = {}
		for k, v in pairs(wire.headers or {}) do
			if k ~= "accept" and k ~= "content-type" then
				headers[k] = v
			end
		end
		headers["openai-beta"] = WS_BETA
		local frame = { type = "response.create" }
		for k, v in pairs(wire.body or {}) do
			frame[k] = v
		end
		local text = mare.json.encode(frame)
		local conn = ws_conns[key]
		local reused = conn ~= nil and not conn:is_closed()
		if reused then
			-- a connection the server dropped between turns: reconnect once
			if not pcall(conn.send, conn, text) then
				reused, conn = false, nil
			end
		end
		if not reused then
			local ok, c = pcall(mare.http.websocket, {
				url = ws_url(wire.url),
				headers = headers,
				timeout_ms = cfg.websocket_connect_timeout_ms,
			})
			if not ok then
				return nil, tostring(c)
			end
			conn = c
			ws_conns[key] = conn
			local sok, serr = pcall(conn.send, conn, text)
			if not sok then
				ws_conns[key] = nil
				return nil, tostring(serr)
			end
		end
		local done = false
		local resp = { ok = true, status = 200, headers = {}, transport = "websocket" }
		function resp:close()
			if not done then
				ws_conns[key] = nil
				pcall(conn.close, conn)
				done = true
			end
		end
		function resp:next_event()
			if done then
				return nil
			end
			local rok, msg, why = pcall(
				conn.recv,
				conn,
				{ idle_ms = ev.idle_timeout_ms or cfg.stream_idle_timeout_ms, cancel = ev.cancel }
			)
			if not rok then
				ws_conns[key] = nil
				if not tostring(msg):find("aborted", 1, true) then
					ws_failures[prov_name] = (ws_failures[prov_name] or 0) + 1
				end
				error(msg, 0)
			end
			if not msg then
				ws_failures[prov_name] = (ws_failures[prov_name] or 0) + 1
				-- closed before a terminal event: the parser reports a retryable stream_closed
				ws_conns[key] = nil
				done = true
				mare.log("debug", "openai websocket closed: " .. tostring(why))
				return nil
			end
			local j = mare.json.decode(msg)
			if type(j) == "table" then
				-- Codex: an error event ends the stream; invalidate and close the cached connection
				-- even when there is no status/status_code so trailing frames are never reused.
				if j.type == "error" then
					ws_conns[key] = nil
					pcall(conn.close, conn)
					done = true
					if j.status or j.status_code then
						local err = type(j.error) == "table" and j.error or {}
						local st = j.status or j.status_code
						error(llm:stream_error(prov_label, {
							message = err.message or msg,
							code = err.code,
							type = err.type,
							status = st,
							headers = err.headers,
							plan_type = err.plan_type,
							resets_at = err.resets_at,
						}, {
							source = "transport",
							provider = prov_name,
							wire_errors = M.ERRORS,
							no_reply_left = ev.no_reply_left == true,
						}))
					end
				end
				if TERMINAL[j.type] then
					done = true
					ws_failures[prov_name] = 0
				end
			end
			return { event = "message", data = msg }
		end
		return resp
	end

	ctx:on("provider/transport", function(ev)
		if type(ev) ~= "table" or not ws_wanted(ev) then
			return nil
		end
		local r, why = ws_response(ev)
		if r then
			return r
		end
		if type(why) == "string" and why:match("HTTP 401") then
			return {
				ok = false,
				status = 401,
				headers = {},
				transport = "websocket",
				text = function()
					return why
				end,
				close = function() end,
			}
		end
		-- can't connect / not supported: HTTP streaming for the rest of the session
		-- (Codex responses_retry.rs falls back to HTTPS the same way)
		ws_off[ev.provider] = why
		mare.log("info", ("openai: WebSocket unavailable (%s), using HTTP"):format(why))
		return nil
	end)

	return { ws_off = ws_off, ws_wanted = ws_wanted, ws_response = ws_response }
end
