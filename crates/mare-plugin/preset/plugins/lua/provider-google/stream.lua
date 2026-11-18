-- Google Generative Language wire: encode requests (generating the model URL) and decode SSE
-- and plain-JSON responses. Sending and error classification live in llm.send.
return function(D)
	local M = D.M

	local function build_url(base, model_id, non_streaming)
		local raw = tostring(base or ""):gsub("/+$", "")
		if raw:find(":streamGenerateContent", 1, true) or raw:find(":generateContent", 1, true) then
			return raw
		end
		local action = non_streaming and "generateContent" or "streamGenerateContent?alt=sse"
		return ("%s/models/%s:%s"):format(raw, tostring(model_id or ""), action)
	end

	local function encode(req, endpoint)
		local model = req.model
		local base = endpoint.url or endpoint.base_url or ""
		local ep_name = endpoint.name or endpoint.id or endpoint.provider or "google"
		local schema_sanitize = require("mare_lib.schema_sanitize")
		local dialect = schema_sanitize.detect_dialect(ep_name, endpoint.base_url or base, model.id)
		local body = {
			contents = M.convert_messages(req.messages, model.id, endpoint.provider),
			generationConfig = { maxOutputTokens = req.max_tokens or model.max_output },
		}
		if req.output_schema ~= nil then
			local out_dialect =
				schema_sanitize.detect_dialect(ep_name, endpoint.base_url or base, model.id, { output_schema = true })
			body.generationConfig.responseMimeType = "application/json"
			body.generationConfig.responseJsonSchema = schema_sanitize.sanitize(req.output_schema, out_dialect)
		end
		if req.system and req.system ~= "" then
			body.systemInstruction = { parts = { { text = req.system } } }
		end
		body.tools = M.convert_tools(req.tools, dialect)
		return {
			method = "POST",
			url = build_url(base, model.id, endpoint.non_streaming == true),
			headers = { accept = "text/event-stream" },
			body = body,
		}
	end

	local function decoder(sink, _context)
		local P = M.new_parser(sink, function(e)
			return { source = "stream", payload = e }
		end)
		return {
			event = function(ev)
				P.feed(ev)
			end,
			body = function(text, _headers)
				-- a 200 with a plain JSON body (alt=sse ignored, e.g. by a proxy or :generateContent):
				-- the chunks as one array, a single response, or an error object
				local ok, j = pcall(mare.json.decode_lossless, text)
				if not ok or type(j) ~= "table" then
					error({ message = "Google: response is neither SSE nor JSON", kind = "malformed_response" }, 0)
				end
				for _, chunk in ipairs(j[1] ~= nil and j or { j }) do
					P.feed({ event = "message", data = mare.json.encode_strict(chunk) })
				end
			end,
			finish = function()
				return P.finish_message()
			end,
		}
	end

	return {
		name = "google-generate",
		route = "google",
		path = "",
		auth = { "x-goog-api-key", "bearer" },
		errors = M.ERRORS,
		encode = encode,
		decoder = decoder,
	}
end
