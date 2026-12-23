-- The model-callable tools: subagent, subagent_resume, subagent_wait, subagent_steer,
-- subagent_cancel and subagent_list, plus the `subagent` call's empty-override rewriter.
---@param ctx mare.Ctx
return function(ctx, lib, types, discovery, recorder, start, resume, watch, EFFORT_ENUM)
	local now_ms, capture_owner, supersede_watcher = recorder.now_ms, recorder.capture_owner, recorder.supersede_watcher
	local begin_subagent_record, finish_subagent_record =
		recorder.begin_subagent_record, recorder.finish_subagent_record
	local find_lost, lost_wait, with_lost = recorder.find_lost, recorder.lost_wait, recorder.with_lost
	local start_impl, resume_impl = start.start_impl, resume.resume_impl
	local attach_background_watcher = watch.attach_background_watcher

	local function completed_tool_content(res)
		local text = res.text or ""
		if res.truncated == true then
			local note = "[output truncated: max output tokens reached]"
			return text ~= "" and (text .. "\n\n" .. note) or note
		end
		return text
	end

	local function compact_wait_details(res, fallback_id, fallback_name)
		if type(res) ~= "table" then
			return nil
		end
		return {
			subagent_id = res.subagent_id or fallback_id,
			name = res.name or fallback_name,
			status = res.status,
			final_status = res.final_status,
			usage = res.usage,
			truncated = res.truncated,
			stop_reason = res.stop_reason,
			timed_out = res.timed_out,
			cancelled = res.cancelled,
			error = res.error,
			error_kind = res.error_kind,
		}
	end

	local non_whitespace_re
	local function has_non_whitespace(s)
		if type(s) ~= "string" or s == "" then
			return false
		end
		if non_whitespace_re == nil then
			non_whitespace_re = mare.text.regex("\\S")
		end
		return non_whitespace_re:is_match(s)
	end
	-- Treat omitted-like optional overrides at the model-callable `subagent` tool entry as nil:
	-- `type` and `model` treat empty or whitespace-only strings as omitted, while `effort` and
	-- `system` treat only exact empty strings (`""`) as omitted; invalid non-empty values stay
	-- rejected by schema/type validation.
	local WHITESPACE_OMITTED_FIELDS = { type = true, model = true }
	local OPTIONAL_OVERRIDE_FIELDS = { "type", "model", "effort", "system" }
	local function should_omit_override(key, value)
		if value == "" then
			return true
		end
		return WHITESPACE_OMITTED_FIELDS[key] == true and type(value) == "string" and not has_non_whitespace(value)
	end
	local function strip_empty_overrides(args)
		if type(args) ~= "table" then
			return nil
		end
		local changed = false
		for _, key in ipairs(OPTIONAL_OVERRIDE_FIELDS) do
			if should_omit_override(key, args[key]) then
				changed = true
				break
			end
		end
		if not changed then
			return nil
		end
		local out = {}
		for k, v in pairs(args) do
			out[k] = v
		end
		for _, key in ipairs(OPTIONAL_OVERRIDE_FIELDS) do
			if should_omit_override(key, out[key]) then
				out[key] = nil
			end
		end
		return out
	end
	ctx:inject({ "policy" }, function(c)
		c.policy:rewriter("tool/rewrite", function(call)
			if call.name ~= "subagent" then
				return nil
			end
			return strip_empty_overrides(call.arguments)
		end, { prepend = true })
	end)

	---@param wait_cancel mare.Token|nil
	local function finish_tool_subagent(handle, name, label, wait, wait_cancel, verb)
		local session_id = handle:subagent_id()
		local info = mare.subagent.get(session_id)
		local owner = capture_owner()
		local agent_type = info and info.type or nil
		local started_at_ms = info and info.started_at_ms or now_ms()
		supersede_watcher(session_id)
		begin_subagent_record(session_id, name, label, agent_type, started_at_ms, owner)
		local function attach_tool_watcher()
			attach_background_watcher(session_id, name, label, agent_type, started_at_ms, true, owner, true)
		end
		if wait == true then
			local wok, res = pcall(mare.subagent.wait, session_id, { cancel = wait_cancel })
			if not wok then
				mare.log("debug", ("subagent(wait) failed for %s: %s"):format(tostring(session_id), tostring(res)))
				attach_tool_watcher()
				return { content = lib.clean_error(res), is_error = true }
			end
			if type(res) == "table" and not res.subagent_id then
				res.subagent_id = session_id
			end
			if res.cancelled or res.timed_out then
				-- Subagent continues running in the background: persist start record and
				-- attach completion watcher so resume recovery, completion notice, and
				-- registry collection all stay intact.
				attach_tool_watcher()
				return {
					content = ("Subagent %s is still running (wait interrupted)."):format(session_id),
					details = compact_wait_details(res, session_id, info and info.name or nil),
				}
			end
			finish_subagent_record(session_id, name, label, agent_type, started_at_ms, res, nil, owner)
			if res.status ~= "completed" then
				local err_text = lib.clean_error(res.error)
				return {
					content = err_text ~= "" and err_text or ("subagent " .. session_id .. " " .. tostring(res.status)),
					is_error = true,
					details = compact_wait_details(res, session_id, info and info.name or nil),
				}
			end
			return {
				content = completed_tool_content(res),
				details = compact_wait_details(res, session_id, info and info.name or nil),
			}
		end
		attach_tool_watcher()
		return {
			content = ("%s subagent %s%s (status: running)."):format(
				verb,
				session_id,
				name and (" (" .. name .. ")") or ""
			),
			details = {
				subagent_id = session_id,
				name = name,
				status = "running",
			},
		}
	end

	ctx.tools:register("subagent", {
		snippet = "Delegate a task to an independent subagent",
		description = "Start an independently managed subagent with its own context and return its id. "
			.. "By default it runs in the background and delivers a completion notice when finished; "
			.. "set wait = true to block until it finishes. Use subagent_wait, subagent_steer, "
			.. "subagent_resume, subagent_cancel, and subagent_list to inspect, control, or continue subagents. "
			.. "Delegate only when an independent context or parallel branch genuinely helps; handle "
			.. "small, direct lookups yourself. Give the child concrete context and goals without "
			.. "steering it toward an unverified conclusion, summarize its results for the user, and "
			.. "do not poll with shell sleep while waiting.",
		parameters = function()
			discovery.ensure_discovered()
			local names, choices = mare.json.array(), {}
			for _, def in ipairs(types.list().data) do
				names[#names + 1] = def.name
				choices[#choices + 1] = def.name .. ": " .. (def.when_to_use or def.description)
			end
			return {
				type = "object",
				properties = {
					prompt = { type = "string", description = "Task instructions for the subagent" },
					type = {
						type = "string",
						enum = names,
						description = "Registered type (default: general). " .. table.concat(choices, " "),
					},
					fork = {
						oneOf = { { type = "string", enum = { "none", "all" } }, { type = "integer" } },
						description = "none, all, or a positive number of completed parent turns",
					},
					description = { type = "string", description = "Short 3-5 word summary of the task" },
					name = { type = "string", description = "Optional unique name for this subagent" },
					cwd = { type = "string", description = "Optional working directory" },
					model = {
						type = "string",
						description = "Optional model ref override. Omit to inherit the current default unless the user or project instructions request a specific model.",
					},
					effort = {
						type = "string",
						enum = EFFORT_ENUM,
						description = "Optional reasoning effort override. Omit to inherit the default unless explicitly requested.",
					},
					tools = {
						type = "array",
						items = { type = "string" },
						description = "Optional tool allowlist for the subagent",
					},
					system = { type = "string", description = "Optional system prompt override" },
					wait = {
						type = "boolean",
						description = "Wait for completion before returning (default false)",
					},
				},
				additionalProperties = false,
				required = { "prompt" },
			}
		end,
		summary = function(a)
			local target = a.name or a.description or "task"
			return ("Subagent(%s)"):format(mare.text.trunc_width(tostring(target), 40))
		end,
		transcript = {
			defer_until_result = true,
			suppress_result = function(_, res, extra)
				local details = type(res) == "table" and type(res.details) == "table" and res.details or nil
				local sid = details and details.subagent_id or nil
				if type(sid) ~= "string" or sid == "" then
					return false
				end
				if type(extra) == "table" and extra.mode == "replay" then
					local recs = type(extra.subagent_records) == "table" and extra.subagent_records or nil
					return recs ~= nil and recs[sid] == true
				end
				return true
			end,
		},
		execute = function(a, t)
			a = strip_empty_overrides(a) or a
			---@type { prompt: string, type?: string, fork?: mare.SubagentFork, name?: string, run_id?: string, seq?: integer, label?: string, phase?: string, task?: string, description?: string, model?: string, effort?: string, params?: table<string, any>, system?: string, persona?: string, sections?: table[], cwd?: string, tools?: string[], messages?: table[], config?: table, output_schema?: table, permission?: string, permission_ceiling?: string, approval_policy?: string, approval_policy_ceilings?: string[], approval_review_required?: boolean, required_services?: string[], no_session?: boolean, agent_label?: string, tool_discovery_sources?: string[], tool_discovery_names?: string[], tool_ceiling_denied?: string[] }
			local opts = {
				prompt = a.prompt,
				type = a.type,
				fork = a.fork,
				name = a.name,
				label = a.name or a.description,
				task = a.description,
				cwd = a.cwd or t.cwd,
				model = a.model,
				effort = a.effort,
				tools = a.tools,
				system = a.system,
			}
			local ok, handle_or_err = pcall(start_impl, opts, t)
			if not ok then
				mare.log("debug", ("subagent tool start failed: %s"):format(tostring(handle_or_err)))
				return { content = "failed to start subagent: " .. lib.clean_error(handle_or_err), is_error = true }
			end
			return finish_tool_subagent(
				handle_or_err,
				a.name,
				a.description or a.name,
				a.wait,
				t and t.cancel or nil,
				"Started"
			)
		end,
	})

	ctx.tools:register("subagent_resume", {
		snippet = "Continue a completed subagent with a follow-up prompt",
		description = "Continue an existing completed subagent by id or name with a follow-up prompt, "
			.. "preserving its prior conversation context. By default it runs in the background and delivers "
			.. "a completion notice when finished; set wait = true to block until it finishes.",
		parameters = {
			type = "object",
			additionalProperties = false,
			properties = {
				id = { type = "string", description = "Subagent id or unique name" },
				prompt = { type = "string", description = "Follow-up instructions for the subagent" },
				wait = {
					type = "boolean",
					description = "Wait for completion before returning (default false)",
				},
			},
			required = { "id", "prompt" },
		},
		summary = function(a)
			return ("SubagentResume(%s)"):format(mare.text.trunc_width(tostring(a.id or "?"), 40))
		end,
		transcript = {
			defer_until_result = true,
			suppress_result = function(_, res, extra)
				local details = type(res) == "table" and type(res.details) == "table" and res.details or nil
				local sid = details and details.subagent_id or nil
				if type(sid) ~= "string" or sid == "" then
					return false
				end
				if type(extra) == "table" and extra.mode == "replay" then
					local recs = type(extra.subagent_records) == "table" and extra.subagent_records or nil
					return recs ~= nil and recs[sid] == true
				end
				return true
			end,
		},
		execute = function(a, t)
			local ok, handle_or_err = pcall(resume_impl, a.id, a.prompt, t)
			if not ok then
				mare.log("debug", ("subagent_resume tool failed: %s"):format(tostring(handle_or_err)))
				return { content = "failed to resume subagent: " .. lib.clean_error(handle_or_err), is_error = true }
			end
			local info = handle_or_err:info()
			return finish_tool_subagent(
				handle_or_err,
				info and info.name or nil,
				info and (info.label or info.name) or a.id,
				a.wait,
				t and t.cancel or nil,
				"Resumed"
			)
		end,
	})

	ctx.tools:register("subagent_wait", {
		snippet = "Wait for a subagent to finish",
		description = "Wait for a subagent by id or name to finish, or return early on timeout.",
		parameters = {
			type = "object",
			additionalProperties = false,
			properties = {
				id = { type = "string", description = "Subagent id or unique name" },
				timeout_ms = { type = "integer", description = "Optional timeout in milliseconds" },
			},
			required = { "id" },
		},
		side_effect = "read",
		transcript = {
			defer_until_result = true,
			suppress_result = function(_, res)
				return not (type(res) == "table" and res.is_error == true)
			end,
		},
		summary = function(a)
			local target = a.id
			if target then
				local ok, info = pcall(mare.subagent.get, target)
				if ok and type(info) == "table" then
					target = info.label or info.name or target
				end
			end
			return ("SubagentWait(%s)"):format(mare.text.trunc_width(tostring(target or "?"), 40))
		end,
		execute = function(a, t)
			local ok, res = pcall(mare.subagent.wait, a.id, { timeout_ms = a.timeout_ms, cancel = t.cancel })
			if not ok and find_lost(a.id) then
				local info = find_lost(a.id)
				return {
					content = ("Subagent %s was interrupted: it stopped when the previous mare process exited."):format(
						info.subagent_id
					),
					is_error = true,
					details = lost_wait(info),
				}
			end
			if not ok then
				mare.log("debug", ("subagent_wait tool failed for %s: %s"):format(tostring(a.id), tostring(res)))
				return { content = lib.clean_error(res), is_error = true }
			end
			if res.cancelled then
				return {
					content = ("Subagent %s is still %s (wait cancelled)."):format(res.subagent_id, res.status),
					cancelled = true,
					details = compact_wait_details(res),
				}
			end
			if res.timed_out then
				local active = res.status == "running" and (a.timeout_ms == nil or a.timeout_ms > 0)
				return {
					content = ("Subagent %s is still %s (timed out)."):format(res.subagent_id, res.status),
					wait_progress = active or nil,
					details = compact_wait_details(res),
				}
			end
			if res.status ~= "completed" then
				local err_text = lib.clean_error(res.error)
				return {
					content = err_text ~= "" and err_text or ("Subagent %s %s."):format(res.subagent_id, res.status),
					is_error = true,
					details = compact_wait_details(res),
				}
			end
			return { content = completed_tool_content(res), details = compact_wait_details(res) }
		end,
	})

	ctx.tools:register("subagent_steer", {
		snippet = "Send steering input to a running subagent",
		description = "Deliver a steering message to a currently running subagent by id or name.",
		parameters = {
			type = "object",
			additionalProperties = false,
			properties = {
				id = { type = "string", description = "Subagent id or name" },
				message = { type = "string", description = "Steering message" },
			},
			required = { "id", "message" },
		},
		transcript = {
			defer_until_result = true,
			suppress_result = function(_, res)
				return not (type(res) == "table" and res.is_error == true)
			end,
		},
		summary = function(a)
			return ("SubagentSteer(%s)"):format(tostring(a.id or "?"))
		end,
		execute = function(a)
			local ok, delivered = pcall(mare.subagent.steer, a.id, a.message)
			if not ok and find_lost(a.id) then
				ok, delivered = true, false
			end
			if not ok then
				mare.log("debug", ("subagent_steer tool failed for %s: %s"):format(tostring(a.id), tostring(delivered)))
				return { content = lib.clean_error(delivered), is_error = true }
			end
			if not delivered then
				return { content = a.id .. " is not running", is_error = true }
			end
			return { content = "Steered " .. a.id }
		end,
	})

	ctx.tools:register("subagent_cancel", {
		snippet = "Cancel a running subagent",
		description = "Request cancellation of a subagent and its descendants by id or name.",
		parameters = {
			type = "object",
			additionalProperties = false,
			properties = {
				id = { type = "string", description = "Subagent id or name" },
			},
			required = { "id" },
		},
		idempotent = true,
		transcript = {
			defer_until_result = true,
			suppress_result = function(_, res)
				return not (type(res) == "table" and res.is_error == true)
			end,
		},
		summary = function(a)
			return ("SubagentCancel(%s)"):format(tostring(a.id or "?"))
		end,
		execute = function(a)
			local ok, cancelled = pcall(mare.subagent.cancel, a.id)
			if not ok and find_lost(a.id) then
				ok, cancelled = true, false
			end
			if not ok then
				mare.log(
					"debug",
					("subagent_cancel tool failed for %s: %s"):format(tostring(a.id), tostring(cancelled))
				)
				return { content = lib.clean_error(cancelled), is_error = true }
			end
			return { content = cancelled and ("Cancelled " .. a.id) or (a.id .. " is already finished") }
		end,
	})

	ctx.tools:register("subagent_list", {
		snippet = "List subagents",
		description = "List subagents spawned in this session with their id, name, status, and task.",
		parameters = { type = "object", additionalProperties = false, properties = {} },
		side_effect = "read",
		summary = function()
			return "SubagentList"
		end,
		execute = function()
			local list = with_lost(mare.subagent.list() or {})
			if #list == 0 then
				return { content = "No subagents." }
			end
			local lines = {}
			for _, item in ipairs(list) do
				local name = item.name and (" [" .. item.name .. "]") or ""
				local task = item.task and (" — " .. mare.text.sanitize(item.task)) or ""
				lines[#lines + 1] = ("%s%s %s%s"):format(item.subagent_id, name, item.status, task)
			end
			return { content = table.concat(lines, "\n"), details = { agents = list } }
		end,
	})
end
