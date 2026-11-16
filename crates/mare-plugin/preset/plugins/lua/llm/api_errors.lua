-- llm.api_errors: classify / transform / retry-after methods, response closing, http_error and
-- stream_error; part of the `llm` plugin (plugins/llm.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local lib, llm = D.lib, D.llm
	local classify, status_kind, is_overflow = D.errors.classify, D.errors.status_kind, D.errors.is_overflow
	local transform_messages = D.history.transform_messages

	llm.classify = function(_, _, err, cancelled)
		return classify(err, cancelled)
	end
	llm.transform_messages = function(_, _, messages, model, tools, policy)
		return transform_messages(messages, model, tools, policy)
	end

	--- close_response(resp): release a provider response's connection now instead of at GC. A
	--- response without `close` (a transport plugin's, a reused WebSocket) is left alone.
	function llm.close_response(_, _, resp)
		if resp == nil then
			return
		end
		local okc, close = pcall(function()
			return resp.close
		end)
		if okc and type(close) == "function" then
			pcall(close, resp)
		end
	end
	-- the response is closed on every exit and errors re-raised unchanged (mare_lib.with_response
	-- is the same for providers)
	local function with_response(resp, fn)
		local r = table.pack(pcall(fn, resp))
		llm.close_response(nil, nil, resp)
		if not r[1] then
			error(r[2], 0)
		end
		return table.unpack(r, 2, r.n)
	end

	local REQUEST_ID_HEADERS = {
		"x-request-id",
		"request-id",
		"x-trace-id",
		"cf-ray",
		"x-amzn-requestid",
		"apim-request-id",
		"x-ms-request-id",
		"anthropic-request-id",
		"x-correlation-id",
	}

	local function extract_request_id(headers, j, api)
		if type(headers) == "table" then
			for _, h in ipairs(REQUEST_ID_HEADERS) do
				local v = headers[h]
				if type(v) == "string" and v ~= "" then
					return v
				end
			end
			for k, v in pairs(headers) do
				local lk = string.lower(tostring(k))
				for _, h in ipairs(REQUEST_ID_HEADERS) do
					if lk == h and type(v) == "string" and v ~= "" then
						return v
					end
				end
			end
		end
		if type(api) == "table" then
			local v = api.request_id or api.trace_id
			if type(v) == "string" and v ~= "" then
				return v
			end
		end
		if type(j) == "table" then
			local v = j.request_id or j.trace_id
			if type(v) == "string" and v ~= "" then
				return v
			end
		end
		return nil
	end

	-- magpie maxoutput.go:131-172: when the prompt fits in the context window and only
	-- prompt + max_tokens exceeds it, return the remaining tokens available for the reply.
	local function parse_reply_left(msg)
		local m = string.lower(tostring(msg or ""))
		local window, prompt
		local w1, p1 =
			m:match("maximum context length is (%d+) tokens.-%((%d+) in the messages, %d+ in the completion%)")
		if w1 and p1 then
			window, prompt = tonumber(w1), tonumber(p1)
		else
			local w2, p2 =
				m:match("maximum context length is (%d+) tokens.-your prompt contains at least (%d+) input tokens")
			if w2 and p2 then
				window, prompt = tonumber(w2), tonumber(p2)
			else
				local p3, w3 =
					m:match("input length and .?max_tokens.? exceed context limit:%s*(%d+)%s*%+%s*%d+%s*>%s*(%d+)")
				if p3 and w3 then
					prompt, window = tonumber(p3), tonumber(w3)
				else
					local w4, inner = m:match(
						"maximum context length is (%d+) tokens%.%s*however,? you requested about %d+ tokens %(([^%)]-%d+ in the output)%)"
					)
					if w4 and inner then
						window = tonumber(w4)
						local sum = 0
						for n in inner:gmatch("(%d+) of [a-z ]+ input") do
							sum = sum + tonumber(n)
						end
						if sum > 0 then
							prompt = sum
						end
					end
				end
			end
		end
		if window and prompt and window > 0 and prompt > 0 and prompt < window then
			return window - prompt
		end
		return nil
	end

	--- parse_reply_left(msg) -> remaining output tokens available in the context window when
	--- only prompt + max_tokens exceeded it, or nil.
	function llm.parse_reply_left(_, _, msg)
		return parse_reply_left(msg)
	end

	-- the provider-independent part of an API error's kind: too many / too large images,
	-- context overflow, 413, auth, the provider's own codes (`opts.map`), other 4xx → invalid
	local function api_kind(err, msg, code, status, api, j, opts, label)
		-- the provider's image wording (`opts.image_limit`) is checked first: "too many images"
		-- is neither a context overflow nor a rate limit ("too many")
		if opts.image_limit and opts.image_limit(msg, code) then
			err.kind = "image_limit"
			return
		end
		if status == 400 or status == 422 or status == nil then
			local left = parse_reply_left(msg)
			if left then
				err.reply_left = left
			end
		end
		local overflow = is_overflow(msg, {
			code = code,
			type = err.type,
			status = status,
			provider = opts.provider or label,
			extra = opts.overflow,
		})
		if overflow then
			err.kind = "context_overflow"
		elseif status == 413 then
			-- a body that is too large (images, attachments) is not a context overflow:
			-- compaction wouldn't help, dropping the attachments would
			err.kind = "payload_too_large"
			err.message = err.message
				.. " (the request body is too large — remove large images or attachments and retry)"
		elseif status == 401 or status == 403 then
			err.kind = "auth"
		end
		if opts.map then
			opts.map(err, api, j)
		end
		if not err.kind and status and status >= 400 and status < 500 and not status_kind(status) then
			err.kind = "invalid"
		end
	end

	--- http_error(label, resp, opts?) -> error table for a non-2xx provider response (SPEC §8.1
	--- part one): the API's message / code / type, `Retry-After` (seconds, HTTP date,
	--- retry-after-ms — parsed by mare.http), `x-should-retry`, context overflow, 413 (token
	--- overflow vs request body too large, Kimi errors.ts:488-498), 401/403 → auth, other 4xx →
	--- invalid. `opts.overflow(msg, code)` adds provider wording; `opts.map(err, api_err)` lets
	--- the provider set `kind` from its own codes.
	function llm.http_error(_, _, label, resp, opts)
		opts = opts or {}
		-- a failed body read (reset, idle) raises a retryable `transport:` error
		local text = with_response(resp, function()
			return resp:text()
		end)
		local j = mare.json.decode(text)
		local api = {}
		if type(j) == "table" then
			if type(j.error) == "table" then
				api = j.error
			elseif type(j[1]) == "table" and type(j[1].error) == "table" then
				api = j[1].error -- Google returns an array
			end
		end
		local msg = api.message
			or (type(j) == "table" and type(j.error) == "string" and j.error)
			or (type(j) == "table" and j.detail and tostring(j.detail))
			or text
		local code = api.code ~= nil and tostring(api.code) or nil
		local status = resp.status
		local rid = extract_request_id(resp.headers, j, api)
		local err = {
			message = ("%s %d: %s"):format(label, status, tostring(msg)),
			status = status,
			code = code,
			type = api.type or api.status,
			request_id = rid,
			retry_after_ms = mare.http.retry_after(resp.headers or {}),
		}
		local xs = resp.headers and resp.headers["x-should-retry"]
		if xs == "true" then
			err.should_retry = true
		elseif xs == "false" then
			err.should_retry = false
		end
		api_kind(err, msg, code, status, api, j, opts, label)
		if rid and not tostring(err.message):find(rid, 1, true) then
			err.message = ("%s [request-id: %s]"):format(err.message, rid)
		end
		return err
	end

	--- stream_error(label, e, opts?) -> error table for an error event inside a 200 stream
	--- (Anthropic `error`, Google / Chat Completions `{"error": …}`): its code / type / status
	--- go through the same mapping as http_error (Codex codex-api/src/sse/responses.rs:388-417
	--- classifies response.failed by code), so e.g. a mid-stream 429 stays a rate limit.
	function llm.stream_error(_, _, label, e, opts)
		opts = opts or {}
		e = type(e) == "table" and e or { message = tostring(e) }
		local msg = e.message or mare.json.encode(e)
		local code = e.code ~= nil and tostring(e.code) or nil
		-- an HTTP status, given as `status` or as a numeric `code` (Google: code 429)
		local sn = tonumber(e.status) or tonumber(e.code)
		local status = sn and math.tointeger(sn) or nil
		if status and (status < 100 or status > 599) then
			status = nil
		end
		local etype = e.type
		if etype == nil and type(e.status) == "string" and not tonumber(e.status) then
			etype = e.status -- Google: "RESOURCE_EXHAUSTED"
		end
		local rid = extract_request_id(nil, e, e)
		local err = {
			message = status and ("%s %d: %s"):format(label, status, tostring(msg))
				or ("%s: %s"):format(label, tostring(msg)),
			status = status,
			code = code,
			type = etype,
			request_id = rid,
			retry_after_ms = lib.retry_after_from_text(msg),
		}
		api_kind(err, msg, code, status, e, nil, opts, label)
		if rid and not tostring(err.message):find(rid, 1, true) then
			err.message = ("%s [request-id: %s]"):format(err.message, rid)
		end
		return err
	end
end
