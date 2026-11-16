-- provider-openai.websocket: Responses over a reused WebSocket and the HTTP fallback state;
-- part of the `provider-openai` plugin (plugins/provider-openai.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local cfg, M = D.cfg, D.M
	local llm = D.auth.llm

	-- Responses over WebSocket (SPEC §4; Codex codex-api/src/endpoint/responses_websocket.rs,
	-- core/src/client.rs): `response.create` frames, the same JSON events as SSE, one
	-- connection per endpoint + session reused across turns.
	local WS_BETA = "responses_websockets=2026-02-06"
	local ws_conns = {} -- key → connection
	local ws_off = {} -- provider name → reason (fell back to HTTP for this session)
	local ws_failures = {} -- provider name → consecutive mid-stream failures
	local TERMINAL = { ["response.completed"] = true, ["response.incomplete"] = true, ["response.failed"] = true }
	local function ws_wanted(prov, url)
		local t = cfg.transport or "auto"
		if t == "http" or ws_off[prov.name] then
			return false
		end
		if t == "websocket" then
			return true
		end
		if t ~= "auto" or not prov.websocket then
			return false
		end
		-- the WebSocket client doesn't go through HTTP proxies: keep HTTP when one is set
		if (llm:provider_config(prov.name).proxy or "") ~= "" then
			return false
		end
		for _, k in ipairs({ "HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy" }) do
			if (mare.env(k) or "") ~= "" then
				return false
			end
		end
		local host = url:match("^https?://([^/:]+)")
		return host == "api.openai.com" or host == "chatgpt.com"
	end
	local function ws_url(url)
		return (url:gsub("^https://", "wss://"):gsub("^http://", "ws://"))
	end
	--- a response-like object over a (reused) WebSocket, or nil + reason to fall back to HTTP
	local function ws_response(prov, wire, req, can_cap_reply)
		-- repeated mid-stream failures: give up on WebSocket for this session (Codex falls back
		-- to HTTPS once its WebSocket retries are used up)
		if (ws_failures[prov.name] or 0) >= 2 then
			return nil, "the WebSocket failed twice in a row"
		end
		local key = wire.url .. "\0" .. tostring(req.session_id) .. "\0" .. tostring(wire.headers["authorization"])
		local headers = {}
		for k, v in pairs(wire.headers) do
			if k ~= "accept" and k ~= "content-type" then
				headers[k] = v
			end
		end
		headers["openai-beta"] = WS_BETA
		local frame = { type = "response.create" }
		for k, v in pairs(wire.body) do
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
				{ idle_ms = req.idle_timeout_ms or cfg.stream_idle_timeout_ms, cancel = req.cancel }
			)
			if not rok then
				ws_conns[key] = nil
				if not tostring(msg):find("aborted", 1, true) then
					ws_failures[prov.name] = (ws_failures[prov.name] or 0) + 1
				end
				error(msg, 0)
			end
			if not msg then
				ws_failures[prov.name] = (ws_failures[prov.name] or 0) + 1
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
						local err = j.error or {}
						local code = err.code
						local st = j.status or j.status_code
						local e = M.classify(("%s %d: %s"):format(prov.label, st, err.message or msg), code, st, err)
						if can_cap_reply ~= false and (st == 400 or st == 422 or st == nil) and e.reply_left == nil then
							e.reply_left = require("mare_lib").parse_reply_left(err.message or msg)
						end
						if code == "websocket_connection_limit_reached" or code == "previous_response_not_found" then
							e.retryable, e.kind = true, "transport"
						end
						error(e)
					end
				end
				if TERMINAL[j.type] then
					done = true
					ws_failures[prov.name] = 0
				end
			end
			return { event = "message", data = msg }
		end
		return resp
	end

	return { ws_off = ws_off, ws_wanted = ws_wanted, ws_response = ws_response }
end
