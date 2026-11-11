-- provider-openai: Responses API. Two auth modes sharing one request format:
--   * ChatGPT subscription (Codex OAuth)  → https://chatgpt.com/backend-api/codex/responses
--   * API key (OPENAI_API_KEY or /login)  → https://api.openai.com/v1/responses
-- Refs: pi-ai openai-responses.ts / openai-codex-responses.ts, auth/oauth/openai-codex.ts

local CLIENT_ID = "app_EMoamEEZ73f0CkXaXp7hrann"
local AUTH_BASE = "https://auth.openai.com"
local REDIRECT_URI = "http://localhost:1455/auth/callback"
local JWT_CLAIM = "https://api.openai.com/auth"

local EFFORT_MAP =
	{ off = "none", minimal = "minimal", low = "low", medium = "medium", high = "high", xhigh = "xhigh", max = "max" }

local M = {}

--- Codex compact_remote.rs `trim_function_call_history_to_fit_context_window` (Apache-2.0):
--- before /responses/compact, rewrite the newest tool outputs to a fixed note while the estimate
--- (instructions + items) exceeds the window; stops at the first item that isn't a tool output.
local TRUNCATED_OUTPUT = "Output exceeded the available model context and was truncated"
function M.trim_outputs_to_window(input, instructions, model)
	local window = model and model.context_window
	if not window then
		return input
	end
	-- the shared estimate: an inline image is a constant, not its base64 (SPEC §5.5.1)
	local function est(x)
		return mare.text.tokens(x)
	end
	local sizes, total = {}, est(instructions or "")
	for i, item in ipairs(input) do
		sizes[i] = est(item)
		total = total + sizes[i]
	end
	for i = #input, 1, -1 do
		if total <= window then
			break
		end
		local item = input[i]
		if item.type ~= "function_call_output" and item.type ~= "custom_tool_call_output" then
			break
		end
		local repl = table.copy(item)
		repl.output = TRUNCATED_OUTPUT
		total = total - sizes[i] + est(repl)
		input[i] = repl
	end
	return input
end

--- Codex compact_remote.rs `should_keep_compacted_history_item`: of the server's compacted
--- history keep user / assistant messages and compaction items; drop developer messages (stale
--- instructions), reasoning, tool calls / outputs and anything unknown.
function M.keep_compacted_items(items)
	local out = {}
	for _, item in ipairs(items) do
		local t = item.type
		local keep
		if t == "message" or (t == nil and item.role) then
			keep = item.role == "user" or item.role == "assistant"
		else
			keep = t == "compaction" or t == "compaction_summary" or t == "context_compaction"
		end
		if keep then
			out[#out + 1] = item
		end
	end
	return out
end

--- Convert mare messages to Responses `input` items.
--- model_id: the request model. Encrypted reasoning is only replayed to the model that produced
--- it (pi transform-messages: reasoning is dropped when the model changes).
--- provider: the request provider ("openai" when omitted). A reasoning item is replayed to the
--- provider that produced it: opencode Go's items carry no encrypted_content, only the summary,
--- which the gateway turns back into DeepSeek's `reasoning_content` (interleaved thinking: an
--- assistant turn with tool calls must carry its reasoning in the next request).
function M.convert_messages(messages, model_id, provider)
	local input = {}
	for _, m in ipairs(messages) do
		if m.compaction and type(m.remote) == "table" and m.remote.provider == "openai" and m.remote.items then
			-- remote compaction (Codex compact_remote.rs): the server's compacted history replaces
			-- the readable placeholder; developer items are dropped (stale instructions, Codex
			-- should_keep_compacted_history_item)
			for _, item in ipairs(m.remote.items) do
				if not (item.type == "message" and item.role == "developer") then
					input[#input + 1] = item
				end
			end
		elseif m.role == "user" then
			local content = {}
			for _, b in ipairs(m.content) do
				if b.type == "text" then
					content[#content + 1] = { type = "input_text", text = b.text }
				elseif b.type == "image" then
					content[#content + 1] = {
						type = "input_image",
						image_url = ("data:%s;base64,%s"):format(b.mime or "image/png", b.data),
						detail = b.detail or "auto",
					}
				end
			end
			input[#input + 1] = { role = "user", content = content }
		elseif m.role == "assistant" then
			local same_provider = (m.provider == nil or m.provider == (provider or "openai"))
				and (model_id == nil or m.model == nil or m.model == model_id)
			for _, b in ipairs(m.content) do
				if b.type == "thinking" then
					if same_provider and b.signature then
						local item = mare.json.decode(b.signature)
						if item then
							input[#input + 1] = item
						end
					end
				elseif b.type == "text" then
					input[#input + 1] = {
						type = "message",
						role = "assistant",
						content = { { type = "output_text", text = b.text, annotations = mare.json.array() } },
					}
				elseif b.type == "tool_call" and b.custom then
					-- freeform (custom) tool call: raw input, no JSON (Codex custom_tool_call)
					input[#input + 1] = {
						type = "custom_tool_call",
						call_id = b.id,
						name = b.name,
						input = (b.arguments or {}).input or "",
					}
				elseif b.type == "tool_call" then
					input[#input + 1] = {
						type = "function_call",
						call_id = b.id,
						name = b.name,
						arguments = b.raw_arguments or mare.json.encode(b.arguments or {}),
					}
				end
			end
		elseif m.role == "tool_result" then
			local parts, items, has_image = {}, {}, false
			for _, b in ipairs(m.content) do
				if b.type == "text" then
					parts[#parts + 1] = b.text
					items[#items + 1] = { type = "input_text", text = b.text }
				elseif b.type == "image" then
					has_image = true
					items[#items + 1] = {
						type = "input_image",
						image_url = ("data:%s;base64,%s"):format(b.mime or "image/png", b.data),
						detail = b.detail or "auto",
					}
				end
			end
			input[#input + 1] = {
				type = "function_call_output", -- retyped below for custom calls
				call_id = m.tool_call_id,
				-- images go back as content items (Codex FunctionCallOutputPayload, pi
				-- openai-responses-shared); text-only outputs stay a plain string
				output = has_image and items or table.concat(parts, "\n"),
				text_output = table.concat(parts, "\n"),
			}
		end
	end
	return M.normalize(input)
end

local CALL_TYPES = { function_call = "function_call_output", custom_tool_call = "custom_tool_call_output" }
local OUTPUT_TYPES = { function_call_output = true, custom_tool_call_output = true }
-- server-issued item id prefixes that may be sent back (Codex prepare_response_items_for_request
-- drops ids that aren't server-prefixed)
local SERVER_ID_PREFIXES = { "rs_", "msg_", "fc_", "ctc_" }

--- Codex context_manager/normalize.rs: every call gets an output (missing → "aborted"),
--- outputs without a matching call are dropped, outputs take the call's kind, and non-server
--- item ids are stripped.
function M.normalize(items)
	local calls, outputs = {}, {}
	for _, it in ipairs(items) do
		if CALL_TYPES[it.type] then
			calls[it.call_id] = it.type
		elseif OUTPUT_TYPES[it.type] then
			outputs[it.call_id] = true
		end
	end
	local out = {}
	for _, it in ipairs(items) do
		if it.id then
			local keep = false
			for _, pre in ipairs(SERVER_ID_PREFIXES) do
				if string.sub(it.id, 1, #pre) == pre then
					keep = true
				end
			end
			if not keep then
				it.id = nil
			end
		end
		if OUTPUT_TYPES[it.type] then
			local kind = calls[it.call_id]
			if kind then
				it.type = CALL_TYPES[kind]
				-- custom (freeform) tool outputs are plain text
				if it.type == "custom_tool_call_output" and type(it.output) == "table" then
					it.output = it.text_output or ""
				end
				it.text_output = nil
				out[#out + 1] = it
			end -- orphan output: dropped
		else
			out[#out + 1] = it
			if CALL_TYPES[it.type] and not outputs[it.call_id] then
				out[#out + 1] = { type = CALL_TYPES[it.type], call_id = it.call_id, output = "aborted" }
			end
		end
	end
	return out
end

--- lookup(name) -> tool definition (for its `freeform` grammar, if any). Responses supports
--- custom tools, so grammar tools are declared as `type = "custom"` (Codex apply_patch_spec.rs).
--- opts.custom = false: the endpoint rejects custom tools (opencode Go: "custom tools are not
--- supported on this endpoint") — declare every tool as a function tool; freeform tools also
--- define JSON `parameters` (apply_patch: `{input}`), like Codex's function-type apply_patch.
function M.convert_tools(tools, lookup, opts)
	local custom_ok = not (opts and opts.custom == false)
	local out = {}
	for _, t in ipairs(tools or {}) do
		local def = lookup and lookup(t.name)
		local ff = custom_ok and def and def.freeform
		if ff then
			out[#out + 1] = {
				type = "custom",
				name = t.name,
				description = ff.description or t.description,
				format = { type = "grammar", syntax = ff.syntax or "lark", definition = ff.definition },
			}
		else
			out[#out + 1] = {
				type = "function",
				name = t.name,
				description = t.description,
				parameters = t.parameters,
				strict = false,
			}
		end
	end
	return out
end

--- Codex codex-api/src/rate_limits.rs: x-codex-{primary,secondary}-{used-percent,window-minutes,
--- reset-at}, credits, limit-name, rate-limit-reached-type.
function M.parse_rate_limits(h)
	local function num(k)
		return tonumber(h[k] or "")
	end
	local function window(which)
		local used = num(("x-codex-%s-used-percent"):format(which))
		if not used then
			return nil
		end
		return {
			used_percent = used,
			window_minutes = num(("x-codex-%s-window-minutes"):format(which)),
			reset_at = num(("x-codex-%s-reset-at"):format(which)),
		}
	end
	local snap = {
		primary = window("primary"),
		secondary = window("secondary"),
		credits = h["x-codex-credits-balance"] or h["x-codex-credits"],
		has_credits = h["x-codex-credits-has-credits"],
		unlimited = h["x-codex-credits-unlimited"],
		limit_name = h["x-codex-limit-name"],
		reached = h["x-codex-rate-limit-reached-type"],
	}
	if not snap.primary and not snap.secondary and not snap.reached and not snap.credits then
		return nil
	end
	return snap
end

-- errors that won't go away by retrying (Codex sse/responses.rs, api_bridge.rs)
local FATAL_HINTS = {
	insufficient_quota = "quota exceeded — check your plan and billing",
	usage_not_included = "this model is not included in your plan",
}
local FATAL = {
	insufficient_quota = true,
	usage_not_included = true,
	cyber_policy = true,
	invalid_prompt = true,
	bio_policy = true,
}

--- `try again in 1.5s` / `try again in 300ms` in a rate-limit message → ms (shared in mare_lib)
function M.retry_after_from_text(message)
	return require("mare_lib").retry_after_from_text(message)
end

--- Structured error from an API error message/code (overflow vs retryable vs fatal).
--- `err` is the decoded API error object when there is one ({type, code, plan_type, resets_at}).
function M.classify(message, code, status, err)
	local m = string.lower(tostring(message or ""))
	code = code and tostring(code) or ""
	local etype = err and err.type and tostring(err.type) or ""
	-- too many / too large images (SPEC §5.5.1): its own kind, so the agent offloads images to
	-- files and sends again; checked first — "too many" would otherwise read as a rate limit
	if
		code == "image_too_large"
		or m:find("too many images", 1, true)
		or m:find("image too large", 1, true)
		or m:find("image is too large", 1, true)
		or m:find("image size exceeds", 1, true)
		or m:find("number of images", 1, true)
	then
		return {
			message = message,
			retryable = false,
			kind = "image_limit",
			status = status,
			code = code ~= "" and code or nil,
		}
	end
	if
		code == "context_length_exceeded"
		or m:find("context window", 1, true)
		or m:find("maximum context", 1, true)
		or m:find("context_length_exceeded", 1, true)
		or m:find("prompt is too long", 1, true)
	then
		return { message = message, retryable = false, kind = "context_overflow", status = status }
	end
	if etype == "usage_limit_reached" or code == "usage_limit_reached" then
		-- subscription limit: retrying can't help before the reset (Codex UsageLimitReached)
		local resets_at = err and tonumber(err.resets_at)
		local msg = "usage limit reached" .. (err and err.plan_type and (" (" .. err.plan_type .. " plan)") or "")
		if resets_at then
			msg = msg .. "; resets at " .. os.date("%Y-%m-%d %H:%M", resets_at)
		end
		return {
			message = msg,
			retryable = false,
			kind = "usage_limit",
			status = status,
			code = "usage_limit_reached",
			plan_type = err and err.plan_type,
			resets_at = resets_at,
		}
	end
	local fatal = FATAL[code] or FATAL[etype]
	if fatal then
		local hint = FATAL_HINTS[code ~= "" and code or etype]
		return {
			message = hint and (tostring(message) .. " (" .. hint .. ")") or message,
			retryable = false,
			kind = "fatal",
			status = status,
			code = code ~= "" and code or etype,
		}
	end
	local retryable = (status ~= nil and (status == 429 or status >= 500))
		or code == "rate_limit_exceeded"
		or code == "server_error"
		or code == "internal_error"
		or code == "server_is_overloaded"
		or code == "slow_down"
		or m:find("rate limit", 1, true) ~= nil
		or m:find("overloaded", 1, true) ~= nil
		or m:find("try again", 1, true) ~= nil
		or m:find("server error", 1, true) ~= nil
	local e = { message = message, retryable = retryable, status = status, code = code ~= "" and code or nil }
	-- Codex sse/responses.rs is_server_overloaded_error → ServerOverloaded: counted against
	-- overloaded_retries, not the general retry budget
	if code == "server_is_overloaded" or code == "slow_down" then
		e.kind = "overloaded"
	end
	if retryable then
		e.retry_after_ms = M.retry_after_from_text(message)
	end
	return e
end

--- Streaming state machine: feed SSE events, get the final assistant message.
function M.new_parser(sink)
	local P = { content = {}, tools = {}, usage = nil, stop = "stop", text_idx = {}, error = nil }

	function P.feed(ev)
		local data = ev.data or ""
		if data == "[DONE]" or not data:match("%S") then
			return
		end
		local d = mare.json.decode(data)
		if type(d) ~= "table" then
			-- typed stream: an unparseable event is a protocol error, not retried (dsh sse.ts:14-17)
			error({ message = "OpenAI: malformed stream event", kind = "malformed_response" })
		end
		local t = d.type or ev.event
		if t == "response.output_item.added" then
			local item = d.item or {}
			if item.type == "function_call" or item.type == "custom_tool_call" then
				P.tools[item.id or item.call_id] = { id = item.call_id, name = item.name, args = "" }
				sink({ type = "tool_call_start", id = item.call_id, name = item.name })
			end
		elseif t == "response.output_text.delta" then
			sink({ type = "text_delta", delta = d.delta })
		elseif t == "response.reasoning_summary_text.delta" or t == "response.reasoning_text.delta" then
			sink({ type = "thinking_delta", delta = d.delta })
		elseif t == "response.reasoning_summary_part.done" then
			sink({ type = "thinking_delta", delta = "\n\n" })
		elseif t == "response.refusal.delta" then
			sink({ type = "text_delta", delta = d.delta })
		elseif t == "response.function_call_arguments.delta" or t == "response.custom_tool_call_input.delta" then
			local tc = P.tools[d.item_id]
			if tc then
				tc.args = tc.args .. (d.delta or "")
				sink({ type = "tool_call_delta", id = tc.id, delta = d.delta })
			end
		elseif t == "response.output_item.done" then
			local item = d.item or {}
			if item.type == "reasoning" then
				local parts = {}
				for _, s in ipairs(item.summary or {}) do
					parts[#parts + 1] = s.text
				end
				table.insert(
					P.content,
					{ type = "thinking", text = table.concat(parts, "\n\n"), signature = mare.json.encode(item) }
				)
			elseif item.type == "message" then
				local parts = {}
				for _, c in ipairs(item.content or {}) do
					if c.type == "output_text" then
						parts[#parts + 1] = c.text
					elseif c.type == "refusal" then
						parts[#parts + 1] = c.refusal
					end
				end
				table.insert(P.content, { type = "text", text = table.concat(parts) })
			elseif item.type == "function_call" then
				local args, perr = require("mare_lib").parse_args(item.arguments)
				table.insert(P.content, {
					type = "tool_call",
					id = item.call_id,
					name = item.name,
					arguments = args,
					parse_error = perr,
					raw_arguments = perr and item.arguments or nil,
				})
				P.stop = "tool_use"
			elseif item.type == "custom_tool_call" then
				-- freeform input arrives raw; tools see it as arguments.input
				table.insert(P.content, {
					type = "tool_call",
					id = item.call_id,
					name = item.name,
					arguments = { input = item.input or "" },
					custom = true,
				})
				P.stop = "tool_use"
			end
		elseif t == "response.completed" or t == "response.incomplete" then
			P.completed = true
			local r = d.response or {}
			local u = r.usage or {}
			local cached = u.input_tokens_details and u.input_tokens_details.cached_tokens or 0
			-- cache writes, when the server reports them (pi openai-responses usage); input never
			-- goes negative on an inconsistent report
			local written = u.input_tokens_details and u.input_tokens_details.cache_write_tokens or 0
			P.usage = {
				input = math.max(0, (u.input_tokens or 0) - cached - written),
				output = u.output_tokens or 0,
				cache_read = cached,
				cache_write = written,
				reasoning = u.output_tokens_details and u.output_tokens_details.reasoning_tokens or 0,
			}
			if t == "response.incomplete" then
				-- max_output_tokens → a normal "length" stop (the agent fails the truncated tool
				-- calls); any other reason (content filter, …) is an error naming it (Codex)
				local reason = r.incomplete_details and r.incomplete_details.reason or "unknown"
				P.incomplete_reason = reason
				if reason == "max_output_tokens" then
					P.stop = "length"
				else
					P.error = "Incomplete response returned, reason: " .. tostring(reason)
					P.error_code = "incomplete"
					P.error_obj = { code = "incomplete", reason = reason }
				end
			end
		elseif t == "response.failed" then
			local r = d.response or {}
			P.error = (r.error and r.error.message) or "response failed"
			P.error_code = r.error and r.error.code
			P.error_obj = r.error
		elseif t == "error" then
			P.error = d.message or (d.error and d.error.message) or ev.data
			P.error_code = d.code or (d.error and d.error.code)
			P.error_obj = d.error or d
		end
	end

	function P.finish()
		if P.error then
			error(M.classify(P.error, P.error_code, nil, P.error_obj))
		end
		if not P.completed then
			-- Codex: a stream that ends without response.completed was cut off; retry it
			error({ message = "stream ended before response.completed", kind = "stream_closed" })
		end
		local has_tool = false
		for _, b in ipairs(P.content) do
			if b.type == "tool_call" then
				has_tool = true
			end
		end
		return {
			role = "assistant",
			content = P.content,
			usage = P.usage or {},
			-- an incomplete response stays "length" even with tool calls: they never run (SPEC §3.6)
			stop_reason = (P.stop ~= "length" and has_tool) and "tool_use" or P.stop,
		}
	end

	return P
end

local function decode_jwt(token)
	local payload = string.match(token or "", "^[^.]+%.([^.]+)")
	local raw = payload and mare.crypto.base64url_decode(payload)
	return raw and mare.json.decode(raw) or nil
end

return {
	name = "provider-openai",
	inject = { "llm" },
	config = {
		base_url = nil, -- API-key endpoint override (default https://api.openai.com/v1)
		codex_base_url = "https://chatgpt.com/backend-api",
		auth_base_url = AUTH_BASE,
		verbosity = nil, -- override the model default (low|medium|high)
		stream_idle_timeout_ms = 300000,
		originator = "mare",
		-- extra request headers, merged over the computed ones (e.g. a proxy's auth header)
		headers = {},
		-- "auto" | "websocket" | "http" | any name a transport plugin answers on
		-- `provider/transport`. auto: a Responses WebSocket (one long connection reused across
		-- turns, Codex responses_websocket.rs) on the official OpenAI / ChatGPT endpoints, HTTP
		-- streaming elsewhere (custom base URLs, gateways) and whenever a proxy is configured;
		-- a WebSocket that can't connect falls back to HTTP for the rest of the session
		transport = "auto",
		websocket_connect_timeout_ms = 15000,
		-- request header carrying the session id on every request of a session (main and
		-- auxiliary: compaction, summaries), for endpoints that require one; nil = none
		session_header = nil,
		-- opencode Go subscription (SPEC §5.1): the same Responses wire format with an API key,
		-- plus a stable per-session `x-opencode-session` header (400 MissingSessionID without it)
		opencode_go = {
			base_url = "https://opencode.ai/inference/go/openai/v1",
			session_header = "x-opencode-session",
			-- request fields this endpoint rejects (dropped before sending; measured live)
			drop_fields = {},
		},
	},
	M = M,
	apply = function(ctx, cfg)
		local llm = ctx.llm

		local function oauth()
			return llm:auth_get("openai-codex")
		end
		local function api_key()
			return llm:api_key("openai", { "OPENAI_API_KEY" })
		end
		local function has_key()
			return llm:has_api_key("openai", { "OPENAI_API_KEY" })
		end

		-- refresh failures the user must act on (Codex login/src/auth/manager.rs:185-190, 1383-1401)
		local REFRESH_FAILED = {
			refresh_token_expired = "Your access token could not be refreshed because your refresh token has expired. Please log out and sign in again.",
			refresh_token_reused = "Your access token could not be refreshed because your refresh token was already used. Please log out and sign in again.",
			refresh_token_invalidated = "Your access token could not be refreshed because your refresh token was revoked. Please log out and sign in again.",
		}
		local function token_request(form, timeout_ms)
			local r = mare.http.request({
				method = "POST",
				url = (cfg.auth_base_url or AUTH_BASE) .. "/oauth/token",
				form = form,
				timeout_ms = timeout_ms or 30000,
			})
			local text = r:text()
			local body = mare.json.decode(text)
			if not r.ok or type(body) ~= "table" or not body.access_token then
				local code = type(body) == "table"
					and (type(body.error) == "table" and body.error.code or body.error or body.code)
				local known = code and REFRESH_FAILED[string.lower(tostring(code))]
				-- only a 401 or a known refresh-token code is permanent (log in again); 408, 429,
				-- 5xx and other failures are transient: reported, retried by the next request
				-- (Codex login/src/auth/manager.rs:1367-1376)
				if form.grant_type == "refresh_token" and (r.status == 401 or known) then
					error({
						message = known
							or "Your access token could not be refreshed. Please log out and sign in again.",
						kind = "auth",
					})
				elseif form.grant_type == "refresh_token" then
					local kind = (r.status == 429 and "rate_limit")
						or ((r.status == 408 or r.status >= 500) and "server")
						or "transport"
					error({
						message = ("token refresh failed (HTTP %d, temporary — will retry): %s"):format(
							r.status,
							text:sub(1, 300)
						),
						kind = kind,
						status = r.status,
						retry_after_ms = mare.http.retry_after(r.headers or {}),
					})
				end
				error("token request failed (" .. r.status .. "): " .. text:sub(1, 300))
			end
			local claims = decode_jwt(body.access_token) or {}
			local acct = claims[JWT_CLAIM] and claims[JWT_CLAIM].chatgpt_account_id
			-- the account's e-mail, shown masked by /status and `mare login status`
			local idc = body.id_token and decode_jwt(body.id_token) or {}
			local profile = claims["https://api.openai.com/profile"]
			local email = idc.email or (type(profile) == "table" and profile.email) or nil
			return {
				type = "oauth",
				access = body.access_token,
				refresh = body.refresh_token,
				expires = mare.task.now() + (body.expires_in or 3600) * 1000,
				account_id = acct,
				email = type(email) == "string" and email or nil,
			}
		end

		--- A valid ChatGPT token, refreshed when needed (pi ai/src/auth/resolve.ts:102-156, Codex
		--- manager.rs): refresh 5 minutes early; several mare processes (sub-agents) share auth.json,
		--- so the refresh runs under a cross-process lock and re-checks inside it — another process
		--- may have refreshed already (its token is used, the refresh token is not spent twice). A
		--- cancel only ends the wait for the lock, never a refresh in flight (the server would have
		--- rotated the token and the new one would be lost). The refresh itself has 15 s.
		local EARLY_MS = 5 * 60 * 1000
		local function fresh_oauth(force, cancel)
			local a = oauth()
			if not a then
				return nil
			end
			local function valid(t)
				return t and t.expires and t.expires - EARLY_MS > mare.task.now()
			end
			if not force and valid(a) then
				return a
			end
			local guard = mare.lock.file(mare.paths.auth .. ".lock", { cancel = cancel, timeout_ms = 30000 })
			local ok, res = pcall(function()
				local d = oauth()
				if not d then
					return nil
				end
				if a.account_id and d.account_id and d.account_id ~= a.account_id then
					-- Codex manager.rs:1715: logged out / into another account meanwhile
					error({
						message = "Your access token could not be refreshed because you have since logged out or signed in to another account. Please sign in again.",
						kind = "auth",
					})
				end
				if d.access ~= a.access and valid(d) then
					return d -- refreshed by another process while we waited
				end
				if not force and valid(d) then
					return d
				end
				local n = token_request(
					{ grant_type = "refresh_token", refresh_token = d.refresh, client_id = CLIENT_ID },
					15000
				)
				n.refresh = n.refresh or d.refresh
				n.account_id = n.account_id or d.account_id
				llm:auth_set("openai-codex", n, { locked = true }) -- the refresh holds the auth lock
				return n
			end)
			guard:release()
			if not ok then
				error(res, 0)
			end
			return res
		end

		--- Browser login (PKCE): the callback server takes 1455, or 1457 when 1455 is busy (Codex
		--- login/src/server.rs DEFAULT_PORT / FALLBACK_PORT, the two registered redirect URIs);
		--- pasting the redirect URL always works too (SSH, another machine's browser).
		local function login_browser(lio)
			local pk = mare.crypto.pkce()
			local state = mare.crypto.random_hex(16)
			local base = cfg.auth_base_url or AUTH_BASE
			local bound_tx, bound_rx = mare.task.channel()
			local function wait_callback()
				return mare.http.listen_once({
					ports = cfg.callback_ports or { 1455, 1457 },
					path = "/auth/callback",
					timeout_ms = 600000,
					on_bound = function(port)
						bound_tx:send(port)
					end,
				})
			end
			local redirect
			local idx, a, b = mare.task.select(wait_callback, function()
				local port = bound_rx:recv()
				redirect = ("http://localhost:%d/auth/callback"):format(port)
				local url = mare.http.build_url(base .. "/oauth/authorize", {
					response_type = "code",
					client_id = CLIENT_ID,
					redirect_uri = redirect,
					scope = "openid profile email offline_access",
					code_challenge = pk.challenge,
					code_challenge_method = "S256",
					state = state,
					id_token_add_organizations = "true",
					codex_cli_simplified_flow = "true",
					originator = cfg.originator,
				})
				lio.say(
					"Opening the browser for ChatGPT login. If it doesn't open, visit:\n"
						.. url
						.. "\n\nOn another machine (SSH)? Sign in there, then paste the address the browser ends up on"
						.. " (http://localhost:"
						.. port
						.. "/auth/callback?code=…)."
				)
				if not lio.no_open then
					pcall(mare.proc.open, url)
				end
				return lio.ask("Paste the redirect URL (or finish in the browser)", {
					placeholder = redirect .. "?code=...",
				})
			end)
			local code
			if idx == 1 then
				if not a then
					error(b or "callback failed", 0)
				end
				if a.query.state ~= state then
					error("state mismatch", 0)
				end
				code = a.query.code
				redirect = redirect or ("http://localhost:%d/auth/callback"):format(a.port or 1455)
			else
				local s2 = a or ""
				-- a pasted redirect URL must carry our state; a bare code is accepted (pi)
				local pasted_state = string.match(s2, "[?&]state=([^&%s]+)")
				if pasted_state and pasted_state ~= state then
					error("state mismatch", 0)
				end
				code = string.match(s2, "code=([^&%s]+)") or s2
			end
			if not code or code == "" then
				error("no authorization code", 0)
			end
			local tok = token_request({
				grant_type = "authorization_code",
				client_id = CLIENT_ID,
				code = code,
				code_verifier = pk.verifier,
				redirect_uri = redirect,
			})
			if not tok.account_id then
				error("failed to read ChatGPT account id from token", 0)
			end
			llm:auth_set("openai-codex", tok)
		end

		--- Device-code login (SSH, no display): show a URL and a one-time code, poll until the
		--- user approves it in any browser (Codex login/src/device_code_auth.rs, Apache-2.0: the
		--- /api/accounts/deviceauth endpoints, 403/404 = still pending, 15 minutes, then the code
		--- is exchanged with the redirect URI {issuer}/deviceauth/callback)
		local function login_device(lio)
			local base = (cfg.auth_base_url or AUTH_BASE):gsub("/+$", "")
			local api = base .. "/api/accounts"
			local r = mare.http.request({
				method = "POST",
				url = api .. "/deviceauth/usercode",
				json = { client_id = CLIENT_ID },
				timeout_ms = 30000,
			})
			if r.status == 404 then
				error("device code login is not enabled for this server — use the browser login", 0)
			elseif not r.ok then
				error(("device code request failed (HTTP %d)"):format(r.status), 0)
			end
			local uc = r:json() or {}
			local user_code = uc.user_code or uc.usercode
			if type(uc.device_auth_id) ~= "string" or type(user_code) ~= "string" then
				error("device code request: unexpected response", 0)
			end
			local interval = math.max(1, tonumber(uc.interval) or 5)
			lio.say(
				"Sign in with ChatGPT using a device code:\n"
					.. "  1. Open "
					.. base
					.. "/codex/device in a browser and sign in\n"
					.. "  2. Enter this one-time code (expires in 15 minutes): "
					.. user_code
					.. "\nContinue only if you started this login in mare. If a website or another person gave you this code, cancel."
			)
			local deadline = mare.task.now() + (cfg.device_code_timeout_ms or 15 * 60 * 1000)
			local got
			while true do
				local t = mare.http.request({
					method = "POST",
					url = api .. "/deviceauth/token",
					json = { device_auth_id = uc.device_auth_id, user_code = user_code },
					timeout_ms = 30000,
				})
				if t.ok then
					got = t:json() or {}
					break
				end
				if t.status ~= 403 and t.status ~= 404 then
					error(("device code login failed (HTTP %d)"):format(t.status), 0)
				end
				if mare.task.now() >= deadline then
					error("device code login timed out after 15 minutes", 0)
				end
				if not mare.task.sleep(math.min(interval * 1000, deadline - mare.task.now()), lio.cancel) then
					error("login cancelled", 0)
				end
			end
			if type(got.authorization_code) ~= "string" or type(got.code_verifier) ~= "string" then
				error("device code login: unexpected token response", 0)
			end
			local tok = token_request({
				grant_type = "authorization_code",
				client_id = CLIENT_ID,
				code = got.authorization_code,
				code_verifier = got.code_verifier,
				redirect_uri = base .. "/deviceauth/callback",
			})
			if not tok.account_id then
				error("failed to read ChatGPT account id from token", 0)
			end
			llm:auth_set("openai-codex", tok)
		end

		--- login(io): ChatGPT (browser or device code) or an API key. Without a browser (SSH, no
		--- display) the device code comes first; if it fails, the browser login is offered.
		local function login(lio)
			lio = llm:login_io(lio)
			local method = lio.method or (lio.key and "api_key")
			if not method then
				local headless = llm:no_browser()
				local items = {
					{ label = "ChatGPT subscription", detail = "browser sign-in", method = "chatgpt" },
					{
						label = "ChatGPT subscription (device code)",
						detail = "sign in on any device",
						method = "device",
					},
					{ label = "API key", detail = "platform.openai.com", method = "api_key" },
				}
				if headless then
					items[1], items[2] = items[2], items[1]
				end
				local i = lio.choose("OpenAI login", items)
				method = i and items[i] and items[i].method
			end
			if method == "auto" then
				-- `mare login`: device code where no browser can open (SSH, no display)
				method = llm:no_browser() and "device" or "chatgpt"
			end
			if method == "device" then
				local ok, err = pcall(login_device, lio)
				if not ok then
					lio.say("Device code login failed (" .. tostring(err) .. ") — falling back to the browser login.")
					login_browser(lio)
				end
			elseif method == "chatgpt" then
				login_browser(lio)
			elseif method == "api_key" then
				llm:login_api_key("openai", "OpenAI API key", lio)
			end
		end

		--- logout: revoke the ChatGPT refresh token (or the access token) before it is deleted;
		--- a failure doesn't keep the login (Codex login/src/auth/revoke.rs:55)
		local function revoke(key, entry)
			if key ~= "openai-codex" then
				return
			end
			local tok, hint = entry.refresh, "refresh_token"
			if not tok or tok == "" then
				tok, hint = entry.access, "access_token"
			end
			if not tok or tok == "" then
				return
			end
			local r = mare.http.request({
				method = "POST",
				url = (cfg.auth_base_url or AUTH_BASE) .. "/oauth/revoke",
				json = { token = tok, token_type_hint = hint, client_id = hint == "refresh_token" and CLIENT_ID or nil },
				timeout_ms = 10000,
			})
			if not r.ok then
				error(("revoking the %s failed (HTTP %d)"):format(hint, r.status), 0)
			end
		end

		--- GET {base}/models with an API key (a ChatGPT login keeps the built-in list)
		local function list_models_at(name, base, key)
			if not key then
				return nil
			end
			local resp = mare.http.request({
				method = "GET",
				url = base .. "/models",
				headers = { authorization = "Bearer " .. key, accept = "application/json" },
				timeout_ms = 15000,
			})
			if not resp.ok then
				error(("%s GET /models: HTTP %s"):format(name, tostring(resp.status)))
			end
			local j = resp:json() or {}
			local out = {}
			for _, m in ipairs(type(j.data) == "table" and j.data or {}) do
				if type(m) == "table" and type(m.id) == "string" then
					out[#out + 1] = { id = m.id, name = type(m.name) == "string" and m.name or nil }
				end
			end
			return out
		end

		local function endpoint(prov)
			if prov and prov.endpoint then
				return prov.endpoint()
			end
			local o = oauth()
			if o then
				local a = fresh_oauth()
				return cfg.codex_base_url .. "/codex/responses",
					{
						["authorization"] = "Bearer " .. a.access,
						["chatgpt-account-id"] = a.account_id or "",
						["openai-beta"] = "responses=experimental",
						["originator"] = cfg.originator,
						["accept"] = "text/event-stream",
					},
					true
			end
			local key = api_key()
			if not key then
				error({
					message = "OpenAI is not configured: run /login openai or set OPENAI_API_KEY",
					retryable = false,
				})
			end
			return llm:base_url("openai", cfg.base_url or "https://api.openai.com/v1") .. "/responses",
				{
					["authorization"] = "Bearer " .. key,
					["accept"] = "text/event-stream",
				},
				false
		end

		-- x-codex-turn-state token of the running turn (reset when a new prompt starts)
		local turn_state
		ctx:on("agent/start", function()
			turn_state = nil
		end)

		-- the provider this request goes to: OpenAI (API key or ChatGPT subscription) by default,
		-- or another Responses endpoint registered below (opencode Go)
		local OPENAI = { name = "openai", label = "OpenAI", codex_headers = true, websocket = true }
		local function session_value(req)
			return req.session_id
		end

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
		local function ws_response(prov, wire, req)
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
					-- Codex: a wrapped error event ends the stream; connection-limit and
					-- previous-response errors are retryable on a fresh connection
					if j.type == "error" and (j.status or j.status_code) then
						ws_conns[key] = nil
						pcall(conn.close, conn)
						local err = j.error or {}
						local code = err.code
						local e = M.classify(
							("%s %d: %s"):format(prov.label, j.status or j.status_code, err.message or msg),
							code,
							j.status or j.status_code,
							err
						)
						if code == "websocket_connection_limit_reached" or code == "previous_response_not_found" then
							e.retryable, e.kind = true, "transport"
						end
						error(e)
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

		local function stream_for(prov, req, sink, retried_auth)
			local url, headers, codex = endpoint(prov)
			local model = req.model
			local body = {
				model = model.id,
				instructions = req.system ~= "" and req.system or "You are a helpful assistant.",
				input = M.convert_messages(req.messages, model.id, prov.name),
				stream = true,
				store = false,
				tool_choice = req.tool_choice == "none" and "none" or "auto",
				parallel_tool_calls = true,
				include = { "reasoning.encrypted_content" },
			}
			-- Codex client.rs: verbosity only for models that support it (model default unless
			-- configured); reasoning.summary only when the model supports summaries; no service_tier
			if model.verbosity then
				body.text = { verbosity = cfg.verbosity or model.verbosity }
			end
			if req.session_id and req.cache ~= false then
				body.prompt_cache_key = req.session_id
			end
			-- Codex build_session_headers + responses.rs: session-id / thread-id, the request id,
			-- the sticky-routing token of this turn and the sub-agent kind
			if prov.codex_headers then
				if req.session_id then
					headers["session-id"] = req.session_id
					headers["thread-id"] = req.session_id
					headers["x-client-request-id"] = req.session_id
				end
				if turn_state then
					headers["x-codex-turn-state"] = turn_state
				end
				local subagent = req.subagent or (mare.mode == "child" and "collab_spawn" or nil)
				if subagent then
					headers["x-openai-subagent"] = subagent
				end
			end
			-- endpoints that want the session id in their own header (opencode Go)
			local sh = prov.session_header or cfg.session_header
			if sh and session_value(req) then
				headers[sh] = session_value(req)
			end
			local tools = M.convert_tools(req.tools, function(name)
				return ctx.tools and ctx.tools:get(name)
			end, { custom = prov.custom_tools ~= false })
			if #tools > 0 then
				body.tools = tools
			end
			if model.reasoning and req.effort then
				body.reasoning = { effort = EFFORT_MAP[req.effort] or req.effort }
				if model.reasoning_summary then
					body.reasoning.summary = cfg.reasoning_summary or "auto"
				end
			end
			if not codex and req.max_tokens then
				body.max_output_tokens = req.max_tokens
			end
			for _, f in ipairs(prov.drop_fields or {}) do
				body[f] = nil
			end
			for k, v in pairs(cfg.headers or {}) do
				headers[k] = v
			end
			-- extension points (SPEC §1): rewrite the wire request (waterfall), then let a
			-- transport plugin take it (bail → a response with :next_event()); default: HTTP SSE
			local wire = { provider = prov.name, url = url, headers = headers, body = body, model = model.id }
			wire = ctx:waterfall("provider/request", wire) or wire
			local ok, resp
			local custom = ctx:bail(
				"provider/transport",
				{ provider = prov.name, transport = cfg.transport, request = wire, cancel = req.cancel }
			)
			if custom == nil and ws_wanted(prov, wire.url) then
				local r, why = ws_response(prov, wire, req)
				if r then
					custom = r
				else
					-- can't connect / not supported: HTTP streaming for the rest of the session
					-- (Codex responses_retry.rs falls back to HTTPS the same way)
					ws_off[prov.name] = why
					mare.log("info", ("openai: WebSocket unavailable (%s), using HTTP"):format(why))
				end
			end
			if custom ~= nil then
				ok, resp = true, custom
			else
				ok, resp = pcall(mare.http.request, {
					method = "POST",
					url = wire.url,
					headers = wire.headers,
					json = wire.body,
					cancel = req.cancel,
					fresh = req.fresh_connection,
					-- mare.provider{ proxy, connect_timeout_ms } (set by llm on provider/request)
					proxy = wire.proxy,
					connect_timeout_ms = wire.connect_timeout_ms,
					idle_timeout_ms = req.idle_timeout_ms or cfg.stream_idle_timeout_ms,
					header_timeout_ms = req.header_timeout_ms,
					sse_max_line_bytes = req.sse_max_line_bytes,
					sse_max_event_bytes = req.sse_max_event_bytes,
				})
			end
			if not ok then
				error({ message = tostring(resp) })
			end
			if not resp.ok and resp.status == 401 and codex and not retried_auth then
				-- Codex: on 401 re-read credentials from disk (another process may have rotated the
				-- refresh token); if unchanged, force a refresh; then retry once
				local used = headers["authorization"]
				local disk = oauth()
				if disk and ("Bearer " .. disk.access) == used then
					local okr, rerr = pcall(fresh_oauth, true)
					if not okr then
						mare.log("warn", "openai: token refresh after a 401 failed: " .. tostring(rerr))
					end
				end
				llm:close_response(resp)
				return stream_for(prov, req, sink, true)
			end
			if not resp.ok then
				local text = llm:with_response(resp, function()
					return resp:text()
				end)
				local msg = text
				local j = mare.json.decode(text)
				if j and j.error then
					msg = j.error.message or mare.json.encode(j.error)
				end
				if j and j.detail then
					msg = tostring(j.detail)
				end
				local e = M.classify(
					("%s %d: %s"):format(prov.label, resp.status, msg),
					j and j.error and j.error.code,
					resp.status,
					j and j.error
				)
				-- Retry-After: seconds, HTTP date or retry-after-ms (parsed by mare.http)
				e.retry_after_ms = mare.http.retry_after(resp.headers or {}) or e.retry_after_ms
				local xs = resp.headers and resp.headers["x-should-retry"]
				if xs == "true" then
					e.should_retry = true
				elseif xs == "false" then
					e.should_retry = false
				end
				if not e.kind and resp.status == 413 then
					e.kind = "payload_too_large"
				elseif not e.kind and (resp.status == 401 or resp.status == 403) then
					e.kind = "auth"
				end
				error(e)
			end
			-- sticky routing (Codex x-codex-turn-state): replayed on every request of this turn
			local ts = resp.headers and resp.headers["x-codex-turn-state"]
			if ts and ts ~= "" then
				turn_state = ts
			end
			local limits = M.parse_rate_limits(resp.headers or {})
			if limits then
				ctx:emit("llm/rate-limits", { provider = prov.name, limits = limits })
			end
			local P = M.new_parser(sink)
			local hook_events = ctx:has_listeners("provider/event")
			-- closed on every exit (end, error, cancel): the connection is released now, not at GC
			local msg = llm:with_response(resp, function()
				while true do
					-- the idle watchdog lives in mare.http (any byte counts, heartbeats included) and
					-- raises a retryable `transport:` error (Codex stream_idle_timeout)
					local ev = resp:next_event()
					if not ev then
						break
					end
					-- raw stream events for observers (SPEC §1 "能接入"); returning a table replaces
					-- it. Only dispatched when someone listens: this runs per stream chunk
					if hook_events then
						ev = ctx:waterfall("provider/event", ev, { provider = prov.name }) or ev
					end
					P.feed(ev)
				end
				return P.finish()
			end)
			msg.subscription = codex or nil -- ChatGPT plan: no per-token cost
			return msg
		end
		local function stream(req, sink)
			return stream_for(OPENAI, req, sink)
		end

		--- /responses/compact (Codex endpoint/compact.rs + compact_remote.rs): the server compacts
		--- the whole input into a replacement history. Returns {items, model} | nil, err.
		local function compact(req)
			local url, headers, codex = endpoint()
			url = url .. "/compact"
			headers["accept"] = "application/json"
			local model = req.model
			local instructions = req.system ~= "" and req.system or "You are a helpful assistant."
			local input = M.trim_outputs_to_window(M.convert_messages(req.messages, model.id), instructions, model)
			local body = {
				model = model.id,
				instructions = instructions,
				input = input,
				parallel_tool_calls = true,
			}
			local tools = M.convert_tools(req.tools or {}, function(name)
				return ctx.tools and ctx.tools:get(name)
			end)
			if #tools > 0 then
				body.tools = tools
			end
			if model.reasoning and req.effort then
				body.reasoning = { effort = EFFORT_MAP[req.effort] or req.effort }
			end
			if req.session_id then
				body.prompt_cache_key = req.session_id
				headers["session-id"] = req.session_id
				headers["thread-id"] = req.session_id
				if cfg.session_header then
					headers[cfg.session_header] = req.session_id
				end
			end
			if turn_state then
				headers["x-codex-turn-state"] = turn_state
			end
			for k, v in pairs(cfg.headers or {}) do
				headers[k] = v
			end
			local wire =
				{ provider = "openai", url = url, headers = headers, body = body, model = model.id, compact = true }
			wire = ctx:waterfall("provider/request", wire) or wire
			local ok, resp = pcall(mare.http.request, {
				method = "POST",
				url = wire.url,
				headers = wire.headers,
				json = wire.body,
				cancel = req.cancel,
			})
			if not ok then
				if req.cancel and req.cancel:is_cancelled() then
					return nil, "cancelled", "cancelled"
				end
				local e = tostring(resp)
				-- a network policy refusal stops compaction; it isn't a reason to try another way
				local denied = e:find("not allowed", 1, true) or e:find("denied", 1, true)
				return nil, e, denied and "policy" or "transport"
			end
			local text = resp:text()
			if not resp.ok then
				return nil, ("OpenAI compact %d: %s"):format(resp.status, text:sub(1, 300)), "server"
			end
			local j = mare.json.decode(text)
			local items = type(j) == "table" and type(j.output) == "table" and M.keep_compacted_items(j.output) or {}
			if #items == 0 then
				return nil, "OpenAI compact returned no usable history", "invalid"
			end
			return { items = items, model = model.id, subscription = codex or nil }
		end

		llm:register_provider({
			compact = compact,
			warm_url = function()
				return (cfg.base_url or "https://api.openai.com/v1")
			end,
			name = "openai",
			label = "OpenAI",
			login = login,
			login_label = "ChatGPT subscription or API key",
			-- logging out of openai removes both (SPEC §3.3.2); the ChatGPT login wins over keys
			auth_keys = { "openai-codex", "openai" },
			oauth_key = "openai-codex",
			oauth_label = "ChatGPT",
			revoke = revoke,
			list_models = function()
				if oauth() then
					return nil -- the ChatGPT backend serves the built-in list
				end
				return list_models_at(
					"openai",
					llm:base_url("openai", cfg.base_url or "https://api.openai.com/v1"),
					api_key()
				)
			end,
			default_model = "gpt-6.1-terra",
			default_context = 400000,
			default_max_output = 128000,
			-- Responses call ids: [A-Za-z0-9_-], at most 64 characters
			tool_id_policy = { max = 64 },
			default_reasoning = true,
			is_configured = function()
				return oauth() ~= nil or has_key()
			end,
			-- before a prompt's first request (SPEC §3.6 part six): a ChatGPT token about to expire
			-- is refreshed now. Only a failure that needs a new login refuses the prompt; any
			-- other is temporary (`retryable`): llm.prepare tries it again a little, then the
			-- request goes with the cached token and refreshes itself (Codex manager.rs `auth()`)
			prepare = function(_, opts)
				if not oauth() then
					return
				end
				local ok, err = pcall(fresh_oauth, false, opts and opts.cancel)
				if ok then
					return
				elseif type(err) == "table" and err.kind == "auth" then
					error(err, 0)
				end
				local t = type(err) == "table" and err or {}
				error({
					message = type(err) == "table" and tostring(err.message) or tostring(err),
					kind = t.kind or "transport",
					retryable = true,
					retry_after_ms = t.retry_after_ms,
				}, 0)
			end,
			auth_mode = function()
				return oauth() and "chatgpt" or (has_key() and "api_key" or nil)
			end,
			stream = stream,
			models = {
				-- context_window = measured input limit, not the spec-sheet number (SPEC §4)
				{
					id = "gpt-6.1-terra",
					name = "GPT-6.1 Terra",
					context_window = 921000,
					max_output = 128000,
					reasoning = true,
					-- Codex models.json: summaries + verbosity supported, token-based output truncation
					reasoning_summary = true,
					verbosity = "low",
					truncation = { mode = "tokens", limit = 10000 },
					efforts = { "off", "low", "medium", "high", "xhigh" },
					edit_tool = "apply_patch",
					cost = { input = 1, output = 5, cache_read = 0.05, cache_write = 1.25 },
				},
				{
					id = "gpt-6.1-sol",
					name = "GPT-6.1 Sol",
					context_window = 500000,
					max_output = 128000,
					reasoning = true,
					-- Codex models.json: summaries + verbosity supported, token-based output truncation
					reasoning_summary = true,
					verbosity = "low",
					truncation = { mode = "tokens", limit = 10000 },
					efforts = { "low", "medium", "high", "xhigh" },
					edit_tool = "apply_patch",
					cost = { input = 2, output = 10, cache_read = 0.1, cache_write = 2.5 },
				},
				{
					id = "gpt-6-luna",
					name = "GPT-6 Luna",
					context_window = 272000,
					max_output = 128000,
					reasoning = true,
					-- Codex models.json: summaries + verbosity supported, token-based output truncation
					reasoning_summary = true,
					verbosity = "low",
					truncation = { mode = "tokens", limit = 10000 },
					efforts = { "minimal", "low", "medium", "high" },
					edit_tool = "apply_patch",
					cost = { input = 0.1, output = 0.5, cache_read = 0.01, cache_write = 0.125 },
				},
				{
					id = "gpt-5.6-terra",
					name = "GPT-5.6 Terra",
					context_window = 400000,
					max_output = 128000,
					reasoning = true,
					-- Codex models.json: summaries + verbosity supported, token-based output truncation
					reasoning_summary = true,
					verbosity = "low",
					truncation = { mode = "tokens", limit = 10000 },
					efforts = { "low", "medium", "high", "xhigh" },
					edit_tool = "apply_patch",
					cost = { input = 2, output = 12, cache_read = 0.2, cache_write = 2.5 },
				},
				{
					id = "gpt-5.6-sol",
					name = "GPT-5.6 Sol",
					context_window = 400000,
					max_output = 128000,
					reasoning = true,
					-- Codex models.json: summaries + verbosity supported, token-based output truncation
					reasoning_summary = true,
					verbosity = "low",
					truncation = { mode = "tokens", limit = 10000 },
					efforts = { "low", "medium", "high", "xhigh" },
					edit_tool = "apply_patch",
					cost = { input = 4, output = 20, cache_read = 0.4, cache_write = 5 },
				},
				{
					id = "gpt-5.6-luna",
					name = "GPT-5.6 Luna",
					context_window = 400000,
					max_output = 128000,
					reasoning = true,
					-- Codex models.json: summaries + verbosity supported, token-based output truncation
					reasoning_summary = true,
					verbosity = "low",
					truncation = { mode = "tokens", limit = 10000 },
					efforts = { "minimal", "low", "medium", "high" },
					edit_tool = "apply_patch",
					cost = { input = 0.2, output = 1.2, cache_read = 0.02, cache_write = 0.25 },
				},
			},
		})

		-- opencode Go subscription (SPEC §5.1): Responses API with an API key; every request of a
		-- session carries the same `x-opencode-session` (opencode docs console/go)
		local og = cfg.opencode_go or {}
		local OPENCODE = {
			name = "opencode-go",
			label = "opencode Go",
			session_header = og.session_header or "x-opencode-session",
			drop_fields = og.drop_fields or {},
			-- the endpoint rejects `custom` (freeform) tools with a 400 (found by the Harbor evals)
			custom_tools = og.custom_tools == true,
			endpoint = function()
				local key = llm:api_key("opencode-go", { "OPENCODE_API_KEY" })
				if not key then
					error({
						message = "opencode Go is not configured: run /login opencode-go or set OPENCODE_API_KEY",
						retryable = false,
						kind = "auth",
					})
				end
				return llm:base_url("opencode-go", og.base_url or "https://opencode.ai/inference/go/openai/v1")
					.. "/responses",
					{ ["authorization"] = "Bearer " .. key, ["accept"] = "text/event-stream" },
					false
			end,
		}
		llm:register_provider({
			name = "opencode-go",
			label = "opencode Go",
			models_dev = "opencode",
			login = function(lio)
				llm:login_api_key("opencode-go", "opencode Go API key", lio)
			end,
			list_models = function()
				return list_models_at(
					"opencode-go",
					llm:base_url("opencode-go", og.base_url or "https://opencode.ai/inference/go/openai/v1"),
					llm:api_key("opencode-go", { "OPENCODE_API_KEY" })
				)
			end,
			login_label = "opencode Go subscription (API key)",
			default_model = "glm-5.3-flash",
			default_context = 1000000,
			default_max_output = 32000,
			tool_id_policy = { max = 64 },
			default_reasoning = true,
			is_configured = function()
				return llm:has_api_key("opencode-go", { "OPENCODE_API_KEY" })
			end,
			auth_mode = function()
				return llm:has_api_key("opencode-go", { "OPENCODE_API_KEY" }) and "api_key" or nil
			end,
			stream = function(req, sink)
				return stream_for(OPENCODE, req, sink)
			end,
			models = {
				-- models.dev (2026-11): billed against the Go subscription (billing_source "go")
				{
					id = "glm-5.3-flash",
					name = "GLM 5.3 Flash",
					context_window = 1000000,
					max_output = 131072,
					reasoning = true,
					cost = { input = 0.15, output = 0.50, cache_read = 0.03, cache_write = 0 },
				},
				{
					id = "deepseek-v4.1-flash",
					name = "DeepSeek V4.1 Flash",
					context_window = 1000000,
					max_output = 384000,
					reasoning = true,
					-- DeepSeek V4's levels are low|high|max (off → "none"); max is sent as max, never
					-- collapsed to high, and xhigh maps to max as DeepSeek's own API reads it. The
					-- reasoning comes back as a summary-only reasoning item, which the gateway turns
					-- back into `reasoning_content` when it is replayed (interleaved thinking).
					efforts = { "off", "low", "high", "max" },
					effort_map = { xhigh = "max" },
					cost = { input = 0.15, output = 0.60, cache_read = 0.003, cache_write = 0 },
				},
				-- still served by /models but no longer in the Go docs' model list
				{
					id = "crouton-alpha-free",
					name = "Crouton Alpha (free)",
					context_window = 1000000,
					max_output = 32000,
					reasoning = true,
					cost = { input = 0, output = 0, cache_read = 0, cache_write = 0 },
				},
			},
		})

		-- mare.provider(name, { base_url = ..., wire_api = "responses", api_key = ... }): another
		-- Responses endpoint under its own name (SPEC §3.3.2: a second account of a service is a
		-- second provider name, Kimi `providers.<name>`); `wire_api = "chat"` (the default) is
		-- provider-openai-compat's
		for name, pc in pairs(mare.config.providers or {}) do
			if
				type(pc) == "table"
				and pc.wire_api == "responses"
				and type(pc.base_url) == "string"
				and name ~= "openai"
				and name ~= "opencode-go"
			then
				local envs = type(pc.api_key_env) == "string" and { pc.api_key_env } or {}
				local PROV = {
					name = name,
					label = pc.label or name,
					custom_tools = pc.custom_tools == true,
					endpoint = function()
						local key = llm:api_key(name, envs)
						local h = { ["accept"] = "text/event-stream" }
						if key then
							h["authorization"] = "Bearer " .. key
						end
						return llm:base_url(name, pc.base_url) .. "/responses", h, false
					end,
				}
				llm:register_provider({
					name = name,
					label = pc.label or name,
					login = function(lio)
						llm:login_api_key(name, nil, lio)
					end,
					login_label = "API key",
					default_model = pc.default_model,
					default_context = pc.default_context or 128000,
					default_max_output = pc.default_max_output or 16384,
					tool_id_policy = { max = 64 },
					default_reasoning = pc.reasoning ~= false,
					is_configured = function()
						return llm:has_api_key(name, envs)
					end,
					stream = function(req, sink)
						return stream_for(PROV, req, sink)
					end,
					list_models = pc.list_models ~= false and function()
						return list_models_at(name, llm:base_url(name, pc.base_url), llm:api_key(name, envs))
					end or nil,
					models = {},
				})
			end
		end
	end,
}
