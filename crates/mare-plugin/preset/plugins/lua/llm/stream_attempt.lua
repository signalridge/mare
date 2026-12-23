-- llm.stream_attempt: one request's attempt loop: resend, backoff, Retry-After, the reply
-- cap and the auth refresh, with the retry events between attempts; part of the `llm` plugin
-- (plugins/llm.lua), loaded by llm/stream.lua. Per-call state comes in `st` (see llm/stream.lua).
return function(D, R, tool_names, send_meta)
	local ctx, cfg = D.ctx, D.cfg
	local providers, lib, llm = D.providers, D.lib, D.llm
	local classify = D.errors.classify
	local projection = require("llm.projection")
	local err_text, is_scalar, safe_error_kind = R.err_text, R.is_scalar, R.safe_error_kind

	local function before_retry(st, next_attempt_num, delay_ms, err_res, kind, reset, max_attempts)
		local req, control = st.req, st.control
		-- the discarded conversation attempt was still billed (side attempts reported it already)
		if (req.purpose or "other") == "agent" then
			R.emit_usage(st, err_res, true)
		end
		-- the caller records the new attempt (request marker) before it is sent
		local before_retry_cb = type(control) == "table" and control.before_retry or nil
		if before_retry_cb then
			local okr, perr = pcall(before_retry_cb, next_attempt_num)
			if not okr then
				mare.log("warn", "before_retry failed before a retry: " .. err_text(perr))
			elseif perr ~= true and perr ~= false then
				mare.log("warn", "before_retry returned non-boolean before a retry: " .. type(perr))
			end
			if not okr or perr ~= true then
				return R.failed(st, { message = "session write failed before a retry", kind = "persist" }, "persist")
			end
		end
		local ev_err = {
			code = (
				type(err_res) == "table"
				and type(err_res.code) == "string"
				and err_res.code ~= ""
				and err_res.code
			)
				or (type(kind) == "string" and kind ~= "" and kind)
				or "error",
			message = err_text(err_res),
		}
		if type(err_res) == "table" and err_res.data ~= nil then
			ev_err.data = err_res.data
		end
		ctx.bus:emit("llm/retry", {
			attempt = next_attempt_num,
			max_attempts = max_attempts,
			delay_ms = math.floor((delay_ms or 0) + 0.5),
			error = ev_err,
			kind = kind,
			reset = reset == true,
		})
		if req.turn_id and req.step_id then
			ctx.bus:emit("step/completed", {
				turn_id = req.turn_id,
				step_id = req.step_id,
				status = "failed",
				error = ev_err,
				error_kind = kind,
				will_retry = true,
				attempt = next_attempt_num,
				max_attempts = max_attempts,
				delay_ms = delay_ms,
				reset = reset,
			})
		end
		local reset_cb = type(control) == "table" and control.reset or nil
		if reset and reset_cb then
			pcall(reset_cb, "failed")
		end
		if req.turn_id and req.step_id then
			ctx.bus:emit("step/started", {
				turn_id = req.turn_id,
				step_id = req.step_id,
				turn = req.turn,
				model = req.model,
				attempt = next_attempt_num,
			})
		end
		return nil
	end
	--- Run the attempts of one prepared request (`st`, built by llm.stream) until one returns
	--- a message, a failure is final, or the request is cancelled.
	---@param st table this call's state (llm/stream.lua)
	---@param req_cancel? mare.Token the caller's cancel token, passed apart from `st` so its type stays provable
	local function attempts(st, req_cancel)
		local req, sink, control, model, p = st.req, st.sink, st.control, st.model, st.p
		local retries, mare_code = st.retries, st.mare_code
		local tools_constrained, tools_tracker = st.tools_constrained, st.tools_tracker
		local default_first_event_timeout_ms = st.default_first_event_timeout_ms
		local reply_cap = nil
		local attempt, overloaded, empty = 0, 0, 0
		local auth_refreshed = false
		local reply_capped = false
		local saw_tools_selected = false
		while true do
			-- nothing is committed before the provider's end signal: a failed attempt's partial
			-- text and tool-call deltas are discarded and the UI is reset
			local emitted = false
			st.partial = {}
			local filtered = projection.sink()
			local function publish(ev)
				if ev.type == "text_delta" then
					local last = st.partial[#st.partial]
					if not last or last.tool_call_id ~= ev.tool_call_id then
						last = { tool_call_id = ev.tool_call_id, buffer = mare.stream.buffer() }
						st.partial[#st.partial + 1] = last
					end
					local delta = ev.delta or ""
					if last.buffer and type(delta) == "string" then
						last.buffer:append(delta)
					else
						-- Keep Lua concatenation behavior for an out-of-contract provider value.
						if last.buffer then
							last.text, last.buffer = last.buffer:snapshot(), nil
						end
						last.text = last.text .. delta
					end
				end
				if sink then
					sink(ev)
				end
			end
			local send_req = projection.request(tools_constrained and req or D.constrain_tools(req))
			local tools_selected_cb = type(control) == "table"
					and type(control.tools_selected) == "function"
					and control.tools_selected
				or nil
			-- Reset caller tool bindings to this attempt's prepared declarations if a previous attempt
			-- narrowed them, so an unfiltered resend/fallback starts from the full attempt declarations.
			if saw_tools_selected then
				saw_tools_selected = false
				if tools_tracker then
					tools_tracker.narrowed = false
				end
				if tools_selected_cb then
					tools_selected_cb(tool_names(send_req.tools))
				end
			end
			local function wrapped(ev)
				if type(ev) == "table" and ev.type == "tools_selected" then
					saw_tools_selected = true
					if tools_tracker then
						tools_tracker.narrowed = true
					end
					if tools_selected_cb then
						tools_selected_cb(ev.names or {})
					end
					return
				end
				emitted = true
				local safe = filtered:push(ev)
				if safe then
					publish(safe)
				end
			end
			local ok, res
			local aborted_by_persist = nil
			do
				local meta = {
					reply_cap = reply_cap,
					default_first_event_timeout_ms = default_first_event_timeout_ms,
					before_resend = function(resend_kind, resend_err, reencode, reused_names)
						attempt = attempt + 1
						local persist_err =
							before_retry(st, attempt, 0, resend_err, resend_kind, emitted, math.max(retries, attempt))
						if persist_err then
							aborted_by_persist = persist_err
							return false
						end
						if reencode == false then
							if reused_names ~= nil then
								saw_tools_selected = true
								if tools_tracker then
									tools_tracker.narrowed = true
								end
								if tools_selected_cb then
									tools_selected_cb(reused_names)
								end
							elseif saw_tools_selected then
								saw_tools_selected = false
								if tools_tracker then
									tools_tracker.narrowed = false
								end
								if tools_selected_cb then
									tools_selected_cb(tool_names(send_req.tools))
								end
							end
						elseif saw_tools_selected then
							saw_tools_selected = false
							if tools_tracker then
								tools_tracker.narrowed = false
							end
							if tools_selected_cb then
								tools_selected_cb(tool_names(send_req.tools))
							end
						end
						return true
					end,
				}
				send_meta[send_req] = meta
				send_meta[wrapped] = meta
				local _restore_meta <close> = lib.guard(function()
					send_meta[send_req] = nil
					send_meta[wrapped] = nil
				end)
				ok, res = pcall(p.stream, send_req, wrapped)
			end
			if aborted_by_persist then
				return aborted_by_persist
			end
			local flushed, flush_error = pcall(function()
				if ok and type(res) == "table" and res.stop_reason ~= "aborted" and res.stop_reason ~= "error" then
					for _, ev in ipairs(filtered:finish()) do
						publish(ev)
					end
				else
					filtered:close()
				end
			end)
			if not flushed then
				ok, res = false, flush_error
			end

			res = projection.message(res)
			-- Preserve usage already returned by a side attempt, even if its empty
			-- response is subsequently retried or another provider is tried.
			if (req.purpose or "other") ~= "agent" then
				R.emit_usage(st, res)
			end
			if ok and res and res.stop_reason ~= "error" and type(res.usage) == "table" then
				local cw = type(model) == "table" and tonumber(model.context_window) or nil
				if cw and cw > 0 then
					local u = res.usage
					local input_tokens = lib.usage_window_input(u)
					local len_input, len_output = lib.usage_length_window(u)
					local silent_stop = res.stop_reason == "stop" and input_tokens > cw
					local silent_length = res.stop_reason == "length" and len_output == 0 and len_input >= cw * 0.99
					if silent_stop or silent_length then
						st.partial = {}
						ok, res =
							false, {
								message = ("silent context overflow (%s): input tokens (%d) reached context window (%d)"):format(silent_stop and "stop" or "length", silent_stop and input_tokens or len_input, cw),
								kind = "context_overflow",
								usage = u,
							}
					end
				end
			end
			local has_visible = false
			if ok and res then
				for _, b in ipairs(res.content or {}) do
					if type(b) == "table" then
						local is_text_like = b.type == "text"
							or (type(b.type) == "string" and b.type:find(".", 1, true) ~= nil)
						if is_text_like then
							if lib.has_non_whitespace(b.text) then
								has_visible = true
								break
							end
						elseif b.type ~= "reasoning" then
							has_visible = true
							break
						end
					end
				end
			end
			if
				ok
				and res
				and res.stop_reason ~= "aborted"
				and res.stop_reason ~= "filtered"
				and res.stop_reason ~= "paused"
				and not has_visible
				and res.stop_reason ~= "error"
			then
				-- Never persist reasoning-only or whitespace-only text as an interrupted partial reply.
				st.partial = {}
				if res.stop_reason == "length" then
					-- thinking/reasoning consumed the entire max_tokens budget with zero visible
					-- output; retrying with the same parameters would burn the budget again
					ok, res =
						false, {
							message = "empty response from model (cut at max_tokens — thinking exhausted output budget; increase max_tokens or lower reasoning effort)",
							kind = "invalid",
							should_retry = false,
							usage = res.usage,
						}
				else
					-- a clean end with no content is transient;
					-- an empty answer the content filter produced is not
					ok, res =
						false, {
							message = "empty response from model",
							kind = "server",
							empty_reply = true,
							usage = res.usage,
						}
				end
			end
			if ok then
				if res.stop_reason == "aborted" and (mare.projection.active() or #(res.content or {}) == 0) then
					res.content = R.partial_content(st)
					res.interrupted = #res.content > 0 or nil
				end
				res.model_id = res.model_id or model.id
				res.provider_id = model.provider
				if res.stop_reason == "error" then
					local rcode_raw = res.raw_stop_reason ~= nil and res.raw_stop_reason or res.raw_code
					local err_tbl = {
						message = (type(res.error) == "string" and res.error ~= "") and res.error or err_text(res),
						kind = safe_error_kind(res.error_kind) or "malformed_response",
						code = is_scalar(rcode_raw) and rcode_raw or nil,
						raw_code = is_scalar(rcode_raw) and rcode_raw or nil,
						raw_type = is_scalar(res.raw_type) and res.raw_type or nil,
						status = is_scalar(res.status) and res.status or nil,
						provider = model.provider,
						source = "stream",
					}
					local rkind, _ = classify(err_tbl, false)
					rkind = safe_error_kind(rkind) or "malformed_response"
					local rcode = mare_code(rkind)
					res.error = mare.projection.project(err_tbl.message)
					res.error_kind = rkind
					res.error_code = rcode
					res.original_error_kind = safe_error_kind(res.original_error_kind)
					res.error_data = {
						kind = rkind,
						error_code = rcode,
						raw_code = err_tbl.raw_code ~= nil and mare.projection.project(tostring(err_tbl.raw_code))
							or nil,
						raw_type = err_tbl.raw_type ~= nil and mare.projection.project(tostring(err_tbl.raw_type))
							or nil,
						status = err_tbl.status,
						provider = model.provider,
						source = "stream",
					}
				end
				return res
			end
			local cancelled = req.cancel and req.cancel:is_cancelled()
			-- prompt fits in the context window, only prompt + max_tokens exceeded it:
			-- cap max_tokens to the remaining window and resend once instead of compacting
			local model_tbl = type(model) == "table" and model --[[@as table]] or nil
			local min_reply = tonumber(model_tbl and model_tbl.min_output_tokens)
			if min_reply then
				min_reply = math.max(1, math.floor(min_reply))
			else
				min_reply = math.min(1024, math.max(1, tonumber(model_tbl and model_tbl.max_tokens) or 1024))
			end
			local current_cap = (req.params_overlay and req.params_overlay.reserved) or req.max_tokens
			if
				not cancelled
				and not reply_capped
				and attempt < retries
				and type(res) == "table"
				and type(res.reply_left) == "number"
				and res.reply_left >= min_reply
				and (current_cap == nil or current_cap > res.reply_left)
			then
				reply_capped = true
				req.max_tokens = res.reply_left
				reply_cap = res.reply_left
				attempt = attempt + 1
				local persist_err = before_retry(st, attempt, 0, res, "context_overflow", emitted, retries)
				if persist_err then
					return persist_err
				end
				goto next_attempt
			end
			local kind, retryable
			if type(res) == "table" and (not res._classified or res.source ~= nil or type(p.errors) == "table") then
				local _, k, r =
					D.errors.classify_raw(res, { provider = model.provider, cancelled = cancelled }, providers)
				kind, retryable = k, r
			elseif type(res) == "table" and res._classified and not cancelled then
				kind = D.errors.canonical_kind(res.kind) or "fatal"
				retryable = res.retryable == true
				local code = mare_code(kind)
				res.kind, res.retryable, res.error_code = kind, retryable, code
				if type(res.data) == "table" then
					res.data.kind = kind
					res.data.error_code = code
				end
			else
				kind, retryable = classify(res, cancelled)
				if type(res) == "table" then
					local code = mare_code(kind)
					res.kind, res.retryable, res.error_code = kind, retryable, code
					if type(res.data) == "table" then
						res.data.kind = kind
						res.data.error_code = code
					end
				end
			end
			if kind == "aborted" then
				return R.aborted(st)
			end
			-- a key/header/query helper's value was rejected: run it again once (a 401 forces a refresh)
			if kind == "auth" and not auth_refreshed and D.api_keys.has_cmd_auth(model.provider) then
				auth_refreshed = true
				llm.invalidate_api_key(llm, nil, model.provider)
				attempt = attempt + 1
				local persist_err = before_retry(st, attempt, 0, res, kind, emitted, math.max(retries, attempt))
				if persist_err then
					return persist_err
				end
				goto next_attempt
			end
			attempt = attempt + 1
			if kind == "overloaded" then
				overloaded = overloaded + 1
			end
			-- an empty / reasoning-only reply is retried once: a second one fails (or falls back)
			local empty_reply = type(res) == "table" and res.empty_reply == true
			if empty_reply then
				empty = empty + 1
			end
			if
				not retryable
				or attempt > retries
				or (kind == "overloaded" and overloaded > (cfg.overloaded_retries or 3))
				or empty > 1
			then
				return R.failed(st, res, kind)
			end
			local server_ms = type(res) == "table" and res.retry_after_ms or nil
			if not server_ms and kind == "rate_limit" then
				server_ms = lib.retry_after_from_text(type(res) == "table" and res.message)
			end
			local delay
			if server_ms then
				if server_ms > (cfg.retry_after_max_ms or 60000) then
					local t = type(res) == "table" and res or nil
					return R.failed(st, {
						message = ("the server asked to wait %ds before retrying (limit %ds): %s"):format(
							math.ceil(server_ms / 1000),
							math.ceil((cfg.retry_after_max_ms or 60000) / 1000),
							err_text(res)
						),
						kind = "retry_delay_too_long",
						original_kind = kind,
						raw_code = t and t.raw_code or nil,
						raw_type = t and t.raw_type or nil,
						status = t and t.status or nil,
						request_id = t and t.request_id or nil,
						source = t and t.source or nil,
						provider = (t and t.provider) or model.provider,
					}, "retry_delay_too_long", kind)
				end
				delay = server_ms
			else
				-- exponential backoff with symmetric ±10% jitter, clamped at the cap
				local cap = cfg.retry_max_ms
				local base = math.min(cfg.retry_base_ms * 2 ^ (attempt - 1), cap)
				delay = math.min(base * (0.9 + math.random() * 0.2), cap)
			end
			-- a transport failure retries on a new connection, not a pooled one
			if kind == "transport" or kind == "stream_closed" then
				req.fresh_connection = true
			end
			local max_attempts = kind == "overloaded"
					and math.min(retries, attempt - overloaded + (cfg.overloaded_retries or 3))
				or empty_reply and math.min(retries, attempt - empty + 1)
				or retries
			local persist_err = before_retry(st, attempt, delay, res, kind, emitted, max_attempts)
			if persist_err then
				return persist_err
			end
			if not mare.task.sleep(delay, req_cancel) then
				return R.aborted(st)
			end
			::next_attempt::
		end
	end

	return attempts
end
