-- mare_lib.internal.provider: internal part of mare_lib, not public API; require("mare_lib") instead.
-- Provider wire helpers: auth resolution, compaction summary messages, call ids, stream records,
-- event decoding, frozen tool declarations, retry/reply parsing, model listings, reasoning
-- placeholders and request body limits. Called once per mare_lib load with its table `M`; installs
-- these fields there.
return function(M)
	function M.provider_auth(llm, name, entry)
		local envs = (type(entry.api_key_env) == "string" and entry.api_key_env ~= "") and { entry.api_key_env } or {}
		local cfg_has_key = type(((mare.config.providers or {})[name] or {}).api_key) ~= "nil"
		local raw_key = not cfg_has_key and type(entry.api_key) == "string" and entry.api_key ~= "" and entry.api_key
			or nil

		local function live_entry()
			local eff = llm:provider_config(name)
			if type(eff) == "table" and next(eff) ~= nil then
				return eff
			end
			return entry
		end

		local function api_key(eff, respect_no_key)
			if respect_no_key and eff and eff.no_key then
				return nil
			end
			return raw_key or llm:api_key(name, envs)
		end

		local function missing_key_error(eff)
			return {
				message = ("%s is not configured: run /login %s or set %s"):format(
					name,
					name,
					eff.api_key_env or "an API key"
				),
				retryable = false,
			}
		end

		local function is_configured()
			return entry.no_key or raw_key ~= nil or llm:has_api_key(name, envs)
		end

		local function catalog_scope()
			if live_entry().no_key then
				return "no_key"
			end
			return raw_key ~= nil and ("api_key:" .. mare.crypto.sha256(raw_key)) or nil
		end

		local login = not entry.no_key
				and {
					methods = { "api_key" },
					run = function(lio)
						llm:login_api_key(name, nil, lio)
					end,
				}
			or nil

		local auth = {
			envs = envs,
			raw_key = raw_key,
			live_entry = live_entry,
			api_key = api_key,
			missing_key_error = missing_key_error,
			login = login,
			login_label = "API key",
			is_configured = is_configured,
			catalog_scope = catalog_scope,
		}

		if type(entry.oauth) == "table" then
			require("mare_lib.internal.provider_oauth")(auth, llm, name, entry)
		end

		--- Completes the provider table `p` a wire's factory builds: fills in the fields auth owns
		--- where `p` leaves them unset, and wraps `p.stream` to mark subscription responses when
		--- `entry.plan` is true or the active credential is OAuth. Returns `p`.
		function auth.provider(p)
			for _, field in ipairs({
				"oauth_key",
				"oauth_label",
				"auth_keys",
				"auth_mode",
				"login",
				"login_label",
				"prepare",
				"on_unauthorized",
				"revoke",
			}) do
				if p[field] == nil and auth[field] ~= nil then
					p[field] = auth[field]
				end
			end
			if (entry.plan == true or type(entry.oauth) == "table") and type(p.stream) == "function" then
				local base_stream = p.stream
				p.stream = function(req, sink)
					local is_sub = entry.plan == true or (auth.use_oauth and auth.use_oauth())
					local msg = base_stream(req, sink)
					if is_sub and type(msg) == "table" then
						msg.subscription = true
					end
					return msg
				end
			end
			return p
		end

		return auth
	end

	local COMPACTION_SUMMARY_PREFIX =
		"The conversation history before this point was compacted into the following summary:\n\n<summary>\n"
	local COMPACTION_SUMMARY_SUFFIX = "\n</summary>"

	function M.compaction_summary_wrap(text)
		return COMPACTION_SUMMARY_PREFIX .. text .. COMPACTION_SUMMARY_SUFFIX
	end

	function M.compaction_summary_messages(preserved, summary, details, method, remote)
		local out = {}
		for _, message in ipairs(preserved or {}) do
			local copy = table.copy(message)
			copy.preserved = true
			out[#out + 1] = copy
		end
		out[#out + 1] = {
			role = "user",
			compaction = true,
			summary = summary,
			details = details,
			method = method,
			remote = remote,
			content = { { type = "text", text = M.compaction_summary_wrap(summary) } },
		}
		return out
	end

	--- Generate a deterministic tool-call ID, advancing the sequence past collisions.
	function M.next_hashed_call_id(seen, seed, hex_len, seq)
		while true do
			local id = "call_" .. mare.crypto.sha256(("%s:%d"):format(seed, seq)):sub(1, hex_len)
			if not seen[id] then
				return id, seq
			end
			seq = seq + 1
		end
	end

	-- Internal parser state: selected fields are lazy byte buffers. Parser state is opaque;
	-- final provider messages must be materialized before returning them to callers.
	local stream_fields = setmetatable({}, { __mode = "k" })
	local stream_extras = setmetatable({}, { __mode = "k" })

	function M.stream_record(record, keys)
		local fields = {}
		for _, key in ipairs(keys) do
			fields[key] = { value = record[key] }
			record[key] = nil
		end
		stream_fields[record] = fields
		local extra = {}
		stream_extras[record] = extra
		return setmetatable(record, {
			__index = function(_, key)
				local field = fields[key]
				if field then
					if field.buffer and field.value == nil then
						field.value = field.buffer:snapshot()
					end
					return field.value
				end
				return extra[key]
			end,
			__newindex = function(_, key, value)
				local field = fields[key]
				if field then
					field.value, field.buffer = value, nil
				else
					extra[key] = value
				end
			end,
		})
	end

	function M.stream_append(record, key, delta, empty_if_nil)
		local field = stream_fields[record][key]
		local value = field.value
		if field.buffer then
			if type(delta) == "string" then
				field.buffer:append(delta)
				field.value = nil
				return
			end
			value = value or field.buffer:snapshot()
		end
		if empty_if_nil then
			value = value or ""
		end
		if type(value) == "string" and type(delta) == "string" then
			local buffer = mare.stream.buffer()
			buffer:append(value)
			buffer:append(delta)
			field.buffer, field.value = buffer, nil
		else
			-- Preserve Lua concatenation errors and numeric coercion on malformed input.
			field.value, field.buffer = value .. delta, nil
		end
	end

	function M.stream_materialize(record)
		local fields = stream_fields[record]
		if not fields then
			return record
		end
		local out = table.copy(record)
		local extra = stream_extras[record]
		if extra then
			for key, value in pairs(extra) do
				out[key] = value
			end
		end
		for key in pairs(fields) do
			out[key] = record[key]
		end
		return out
	end

	-- Weak-keyed cache of decoded JSON tables per raw stream event table, invalidated if `ev.data` changes.
	local event_decode_cache = setmetatable({}, { __mode = "k" })

	function M.cache_event_decoded(ev, data, decoded)
		if type(ev) == "table" and type(data) == "string" and type(decoded) == "table" then
			event_decode_cache[ev] = { data = data, decoded = decoded }
		end
	end

	function M.decode_event_data(ev, data)
		if type(ev) == "table" and type(data) == "string" then
			local cached = event_decode_cache[ev]
			if cached and cached.data == data then
				return cached.decoded
			end
			local decoded = mare.json.decode(data)
			if type(decoded) == "table" then
				event_decode_cache[ev] = { data = data, decoded = decoded }
			end
			return decoded
		end
		return mare.json.decode(data)
	end

	-- Final-stage consumer helper: pops any producer-cached decode without allocating a cache entry
	-- on single-decode HTTP SSE frames where no downstream reader will inspect `ev` again.
	function M.consume_event_data(ev, data)
		if type(ev) == "table" and type(data) == "string" then
			local cached = event_decode_cache[ev]
			if cached then
				event_decode_cache[ev] = nil
				if cached.data == data then
					return cached.decoded
				end
			end
		end
		return mare.json.decode(data)
	end

	--- Tool-call arguments as a table. A parse failure is never silently `{}`: the
	--- call keeps `parse_error` + `raw_arguments` and the agent returns the error to the model.
	function M.parse_args(raw)
		if type(raw) ~= "string" or raw == "" then
			return nil, "arguments are missing or empty JSON"
		end
		local v, err = mare.json.decode_lossless(raw)
		if type(v) == "table" then
			return v
		end
		return nil, err and tostring(err) or "arguments are not a JSON object"
	end

	--- Freeze the provider-specific tool declarations before parameter/request hooks. A transport
	--- plugin is trusted to send the supplied request; it must not replace its declarations.
	function M.guard_tool_declarations(body)
		local tools, functions = body.tools, body.functions
		local function encode(value)
			return value == nil and "<absent>" or mare.json.encode_strict(value)
		end
		local snapshot, legacy_snapshot = encode(tools), encode(functions)
		return function(wire)
			if
				type(wire) ~= "table"
				or type(wire.body) ~= "table"
				or encode(wire.body.tools) ~= snapshot
				or encode(tools) ~= snapshot
				or encode(wire.body.functions) ~= legacy_snapshot
				or encode(functions) ~= legacy_snapshot
			then
				error("provider request changed frozen tool declarations", 0)
			end
			-- Keep the original schema markers, including their property ordering metadata.
			wire.body.tools, wire.body.functions = tools, functions
		end
	end

	--- `try again in 1.5s` / `in 20ms` / `in 2 seconds` in a rate-limit message → ms, or nil
	--- . The patterns are tried in order; the first
	--- one giving a number wins.
	local RETRY_PATTERNS = {
		"try again in%s*([%d%.]+)%s*(m?s)",
		"try again in%s*(%d+%.?%d*)%s*(m?s)",
		"try again in%s*(%d+%.?%d*)%s*(seconds?)",
	}
	--- A coded error value for a service contract: `code` is a core code or one the
	--- service declares (`<service>.<name>`); it prints as `code: message`, also when the provider
	--- calls its own method directly.
	--- with_response(llm, resp, fn) -> fn(resp)'s results; the response is closed on every exit
	--- (normal end, error, cancel) and errors are re-raised unchanged (drops the stream on each exit
	--- path).
	function M.with_response(llm, resp, fn)
		local _close <close> = M.guard(function()
			pcall(llm.close_response, llm, resp)
		end)
		return fn(resp)
	end

	function M.retry_after_from_text(message)
		local m = string.lower(tostring(message or ""))
		for _, pat in ipairs(RETRY_PATTERNS) do
			local v, unit = m:match(pat)
			v = tonumber(v)
			if v then
				return unit == "ms" and math.floor(v) or math.floor(v * 1000)
			end
		end
		return nil
	end

	-- When the prompt fits in the context window and only prompt + max_tokens exceeds it, return
	-- the remaining tokens available for the reply.
	function M.parse_reply_left(msg)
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

	--- Shared default `model_defaults` for OpenAI-compatible/gateway providers that route GPT and
	--- Codex models through `apply_patch` and `gpt_rules`.
	M.APPLY_PATCH_MODEL_DEFAULTS = {
		["*gpt*"] = { edit_tool = "apply_patch", gpt_rules = true },
		["*codex*"] = { edit_tool = "apply_patch", gpt_rules = true },
	}

	local function is_json_array(t)
		if type(t) ~= "table" then
			return false
		end
		if mare.json and type(mare.json.is_array) == "function" then
			return mare.json.is_array(t)
		end
		local n = #t
		local count = 0
		for k in pairs(t) do
			if type(k) ~= "number" or k < 1 or k > n or k % 1 ~= 0 then
				return false
			end
			count = count + 1
		end
		return count == n
	end

	local function has_error_field(t)
		local err = type(t) == "table" and t.error or nil
		local json_null = mare and mare.json and mare.json.null
		return err ~= nil and err ~= json_null and err ~= false
	end

	M.is_json_array = is_json_array
	M.has_error_field = has_error_field

	--- True (plus element count) when `value` is a table whose keys are dense integers `1..n` (`0..n`).
	function M.is_dense_list(value)
		if type(value) ~= "table" then
			return false, 0
		end
		local count, max = 0, 0
		for k in pairs(value) do
			if type(k) ~= "number" or k < 1 or k >= math.huge or k % 1 ~= 0 then
				return false, 0
			end
			count, max = count + 1, math.max(max, k)
		end
		if count ~= max then
			return false, 0
		end
		return true, count
	end

	--- Decode and validate a provider model-listing JSON envelope (`{ [field] = [ { [id_field] = "..." }, ... ] }`).
	--- Throws on malformed JSON, error payloads, non-array lists, or invalid items so callers keep the cache.
	function M.decode_models_envelope(raw, field, id_field, label)
		local ok, lossless = pcall(mare.json.decode_lossless, raw)
		if
			not ok
			or type(lossless) ~= "table"
			or is_json_array(lossless)
			or has_error_field(lossless)
			or not is_json_array(lossless[field])
		then
			error(("%s: invalid response"):format(label), 0)
		end
		for _, m in ipairs(lossless[field]) do
			if
				type(m) ~= "table"
				or is_json_array(m)
				or has_error_field(m)
				or type(m[id_field]) ~= "string"
				or m[id_field] == ""
			then
				error(("%s: invalid response"):format(label), 0)
			end
		end
		local j = mare.json.decode(raw)
		if type(j) ~= "table" or type(j[field]) ~= "table" then
			error(("%s: invalid response"):format(label), 0)
		end
		return j[field], lossless[field], j
	end

	--- Resolve whether a chat/responses wire should inject placeholder reasoning on assistant
	--- tool-call turns. Precedence:
	---   1. user/explicit model `needs_reasoning_placeholder`
	---   2. user provider override (`mare.config.providers[p].needs_reasoning_placeholder`)
	---   3. models.dev `interleaved` enrichment (`sources.needs_reasoning_placeholder == "models_dev"`)
	---   4. preset declaration (`needs_reasoning_placeholder`)
	---   5. dialect/host substring fallback
	function M.needs_reasoning_placeholder(model, ep, fallback, sources)
		local m_val, m_src
		if type(model) == "table" then
			m_val = model.needs_reasoning_placeholder
			m_src = (type(sources) == "table" and sources.needs_reasoning_placeholder) or nil
		end
		if m_val ~= nil and m_src ~= "models_dev" then
			return m_val == true
		end
		local user_cfg = type(ep) == "table" and ep.user_provider_config or nil
		if type(user_cfg) == "table" and user_cfg.needs_reasoning_placeholder ~= nil then
			return user_cfg.needs_reasoning_placeholder == true
		end
		if m_val ~= nil then
			return m_val == true
		end
		local preset_cfg = type(ep) == "table" and ep.preset_config or nil
		if type(preset_cfg) == "table" and preset_cfg.needs_reasoning_placeholder ~= nil then
			return preset_cfg.needs_reasoning_placeholder == true
		end
		if user_cfg == nil and preset_cfg == nil then
			local prov_cfg = type(ep) == "table" and ep.provider_config or nil
			if type(prov_cfg) == "table" and prov_cfg.needs_reasoning_placeholder ~= nil then
				return prov_cfg.needs_reasoning_placeholder == true
			end
		end
		return fallback == true
	end

	--- Shared unique tool-call ID allocator used by history normalization and wire adapters.
	--- Pre-registers all wire-level call identities present in `messages` (block `id`/`call_id`,
	--- `tool_call_id`, `remote.items`, and native wire `item`/`output_item` records) so synthetic
	--- calls never collide with retained or hosted wire items.
	function M.new_call_id_allocator(messages, opts)
		opts = opts or {}
		local used = {}
		local sanitize = opts.sanitize
		local max = opts.max
		local sanitize_raw = opts.sanitize_raw == true
		local function norm(id)
			if sanitize then
				return sanitize(id)
			end
			local s = tostring(id or "")
			if sanitize_raw then
				s = string.gsub(s, "[^%w_%-]", "_")
			end
			if max and #s > max then
				s = s:sub(1, max)
			end
			return s
		end
		local function reserve(id)
			if type(id) == "string" and id ~= "" then
				used[id] = true
				local n = norm(id)
				if n ~= "" then
					used[n] = true
				end
			end
		end
		local function reserve_item(item)
			if type(item) ~= "table" then
				return
			end
			reserve(item.id)
			reserve(item.call_id)
			reserve(item.tool_use_id)
		end
		if type(messages) == "table" then
			for _, m in ipairs(messages) do
				if type(m) == "table" then
					reserve(m.tool_call_id)
					if type(m.content) == "table" then
						for _, b in ipairs(m.content) do
							if type(b) == "table" then
								if b.type == "tool_call" then
									reserve(b.id)
									reserve(b.call_id)
								end
								if type(b.native) == "table" then
									for _, nv in pairs(b.native) do
										if type(nv) == "table" then
											reserve_item(nv)
											reserve_item(nv.item)
											reserve_item(nv.output_item)
										end
									end
								end
							end
						end
					end
					if type(m.remote) == "table" and type(m.remote.items) == "table" then
						for _, item in ipairs(m.remote.items) do
							reserve_item(item)
						end
					end
				end
			end
		end
		local function alloc(id, fallback)
			local n = norm(id)
			if n ~= "" and not used[n] then
				used[n] = true
				return n
			end
			local base = n ~= "" and n or (fallback or "tool_call")
			local cand, i = base, 1
			while used[cand] do
				i = i + 1
				local suffix = "_" .. i
				cand = (max and base:sub(1, max - #suffix) or base) .. suffix
			end
			used[cand] = true
			return cand
		end
		return { alloc = alloc, reserve = reserve }
	end

	--- Validate an encoded JSON request body against a declared `max_request_body_bytes` endpoint or
	--- model ceiling. Returns a preflight `payload_too_large` error descriptor if exceeded, else `nil`.
	function M.check_request_body_limit(req, endpoint, wire, fallback_cfg)
		if type(wire) ~= "table" or wire.body == nil then
			return nil
		end
		local model = type(req) == "table" and type(req.model) == "table" and req.model or nil
		local ep = type(endpoint) == "table" and endpoint or nil
		local raw_limit = (type(req) == "table" and req.max_request_body_bytes)
			or (model and model.max_request_body_bytes)
			or (ep and ep.max_request_body_bytes)
			or (ep and type(ep.endpoint_config) == "table" and ep.endpoint_config.max_request_body_bytes)
			or (ep and type(ep.provider_config) == "table" and ep.provider_config.max_request_body_bytes)
			or (ep and type(ep.user_provider_config) == "table" and ep.user_provider_config.max_request_body_bytes)
			or (ep and type(ep.preset_config) == "table" and ep.preset_config.max_request_body_bytes)
			or (type(fallback_cfg) == "table" and fallback_cfg.max_request_body_bytes)
		local body_limit = tonumber(raw_limit)
		if not body_limit or body_limit <= 0 or body_limit == math.huge then
			return nil
		end
		body_limit = math.floor(body_limit)
		local encoded = type(wire.body) == "string" and wire.body or mare.json.encode(wire.body)
		local body_bytes = #encoded
		if body_bytes <= body_limit then
			return nil
		end
		local label = (ep and (ep.label or ep.provider)) or "provider"
		return {
			kind = "payload_too_large",
			code = "payload_too_large",
			retryable = false,
			source = "preflight",
			message = ("%s: encoded request body is %d bytes, exceeding the %d-byte endpoint limit"):format(
				label,
				body_bytes,
				body_limit
			),
		}
	end
end
