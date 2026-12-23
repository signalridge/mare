-- llm.stream_fallback: `fallback_models`: which failures another model answers, and the
-- fallback chain around one model's stream; part of the `llm` plugin (plugins/llm.lua),
-- loaded by llm/stream.lua.
return function(D, stream_one, tool_names)
	local ctx, lib, llm = D.ctx, D.lib, D.llm

	--- fallback_models: when the request failed — after its own retries — because the model
	--- is overloaded, out of quota or plan, doesn't exist, rate-limited, or hit a server error,
	--- a transport error or a closed stream, the next of up to 3 fallbacks answers this request. The answer records the
	--- model that produced it (`model` / `provider`) and `fallback_from`; `llm/fallback` and a
	--- notification say what happened. The current model stays as it is.
	local function fallback_worthy(res)
		if type(res) ~= "table" or res.stop_reason ~= "error" then
			return false
		end
		local k = res.error_kind
		if k == "persist" then
			return false
		end
		-- a retryable error whose Retry-After exceeded the limit keeps its own kind for this
		-- decision: an overloaded model asking for a long wait is still overloaded
		if k == "retry_delay_too_long" and res.original_error_kind then
			k = res.original_error_kind
		end
		if
			k == "overloaded"
			or k == "quota"
			or k == "usage_limit"
			or k == "model_not_found"
			or k == "rate_limit"
			or k == "server"
			or k == "transport"
			or k == "stream_closed"
		then
			return true
		end
		local e = string.lower(tostring(res.error or ""))
		return (k == "invalid" or k == "auth" or k == "fatal" or k == nil)
			and (
				e:find("model_not_found", 1, true) ~= nil
				or e:find("model not found", 1, true) ~= nil
				or (e:find("model", 1, true) ~= nil and e:find("does not exist", 1, true) ~= nil)
				or e:find("unknown model", 1, true) ~= nil
				or e:find(" 404:", 1, true) ~= nil
				or e:find("token plan", 1, true) ~= nil
				or e:find("in your plan", 1, true) ~= nil
				or e:find("current plan", 1, true) ~= nil
				or e:find("model_unserved", 1, true) ~= nil
				or (
					e:find("model", 1, true) ~= nil
					and (e:find("not subscribed", 1, true) ~= nil or e:find("not available in", 1, true) ~= nil)
				)
			)
	end
	local function stream_with_fallback(self, caller, req, sink, control, explicit_usage_meta, side_entry)
		local usage_meta = explicit_usage_meta
		local tools_tracker = { narrowed = false }
		local emitted = false
		local function tracked_sink(ev)
			if
				type(ev) == "table"
				and (
					ev.type == "text_delta"
					or ev.type == "reasoning_delta"
					or ev.type == "tool_call_start"
					or ev.type == "tool_call_delta"
				)
			then
				emitted = true
			end
			if sink then
				sink(ev)
			end
		end
		local res = stream_one(self, caller, req, tracked_sink, control, usage_meta, tools_tracker)
		if req.no_fallback and not (req.cancel and req.cancel:is_cancelled()) and fallback_worthy(res) then
			-- the caller opted out of `fallback_models` to run its own chain: tell it this error
			-- is one they would have answered (overloaded, missing model, quota)
			res.fallback_worthy = true
		end
		local fb = mare.config.fallback_models
		if
			(req.cancel and req.cancel:is_cancelled())
			or type(fb) ~= "table"
			or #fb == 0
			or req.no_fallback
			or not fallback_worthy(res)
		then
			return res
		end
		local first = req.model or llm.current(llm, caller)
		local tried = { [first and first.ref or ""] = true }
		for i = 1, math.min(#fb, 3) do
			if req.cancel and req.cancel:is_cancelled() then
				break
			end
			local m = llm.resolve(llm, caller, fb[i])
			if m and not tried[m.ref] then
				tried[m.ref] = true
				local why = res.error_kind or "error"
				ctx.bus:emit(
					"llm/fallback",
					{ from = first and first.ref, to = m.ref, reason = why, error = res.error }
				)
				local note = ("%s failed (%s) — answering with %s"):format(first and first.ref or "?", why, m.ref)
				mare.log("warn", note)
				if mare.ui.connected() then
					mare.ui.notify(note, "warning")
				end
				local r2 = {}
				for k, v in pairs(req) do
					r2[k] = v
				end
				r2.model = m
				local prepare_fb = type(control) == "table" and control.prepare_fallback or nil
				local send_fb = r2
				if type(prepare_fb) == "function" then
					local prepared = prepare_fb(r2)
					if type(prepared) ~= "table" then
						error("prepare_fallback must return an LlmRequest table (got " .. type(prepared) .. ")", 0)
					end
					if req.cancel and req.cancel:is_cancelled() then
						return {
							role = "assistant",
							stop_reason = "aborted",
							content = {},
							fallback_from = first and first.ref,
							fallback_reason = why,
						}
					end
					-- Copy onto a fresh call-scoped table so caller-owned `prepared` is never mutated.
					send_fb = {}
					for k, v in pairs(prepared) do
						send_fb[k] = v
					end
					if D.is_tools_constrained(prepared) and D.constrained_requests then
						D.constrained_requests[send_fb] = true
					end
					if side_entry and send_fb.cancel ~= nil and send_fb.cancel ~= side_entry.token then
						side_entry.extra_tokens = side_entry.extra_tokens or {}
						side_entry.extra_tokens[#side_entry.extra_tokens + 1] = send_fb.cancel
					end
				elseif send_fb.effort ~= nil then
					-- Direct llm:stream callers have no agent rebuild to clamp the fallback.
					send_fb.effort = llm.clamp_effort(llm, caller, m, send_fb.effort)
				end
				local cancel_watcher = nil
				if req.cancel then
					if not send_fb.cancel or send_fb.cancel == req.cancel then
						send_fb.cancel = req.cancel
					else
						local linked = send_fb.cancel:child()
						if req.cancel:is_cancelled() then
							linked:cancel()
						else
							cancel_watcher = mare.task.spawn(function()
								req.cancel:wait()
								linked:cancel()
							end)
						end
						send_fb.cancel = linked
					end
				end
				local _cancel_watch_guard <close> = cancel_watcher
						and lib.guard(function()
							cancel_watcher:abort()
						end)
					or nil
				if tools_tracker.narrowed then
					tools_tracker.narrowed = false
					if type(control) == "table" and type(control.tools_selected) == "function" then
						control.tools_selected(tool_names(send_fb.tools))
					end
				end
				local reset_cb = type(control) == "table" and control.reset or nil
				if emitted then
					local ev_err = {
						code = (type(res.error_code) == "string" and res.error_code ~= "" and res.error_code)
							or (type(why) == "string" and why ~= "" and why)
							or "error",
						message = tostring(res.error or ""),
					}
					if res.error_data ~= nil then
						ev_err.data = res.error_data
					end
					ctx.bus:emit("llm/retry", {
						attempt = 1,
						delay_ms = 0,
						error = ev_err,
						kind = why,
						reset = true,
					})
					if req.turn_id and req.step_id then
						ctx.bus:emit("step/completed", {
							turn_id = req.turn_id,
							step_id = req.step_id,
							status = "failed",
							error = ev_err,
							error_kind = why,
							will_retry = true,
							attempt = 1,
							delay_ms = 0,
							reset = true,
						})
						if reset_cb then
							pcall(reset_cb, "failed")
						end
						ctx.bus:emit("step/started", {
							turn_id = req.turn_id,
							step_id = req.step_id,
							turn = req.turn,
							model = send_fb.model,
							attempt = 1,
						})
					elseif reset_cb then
						pcall(reset_cb, "failed")
					end
					emitted = false
				end
				local res2 = stream_one(self, caller, send_fb, tracked_sink, control, usage_meta, tools_tracker)
				res2.fallback_from = first and first.ref
				res2.fallback_reason = why
				if not fallback_worthy(res2) then
					return res2
				end
				res = res2
			end
		end
		return res
	end

	return stream_with_fallback
end
