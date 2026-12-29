-- Resuming a subagent: live or on-disk target lookup, the resumed tool ceiling, and
-- flushing a finished run's `end` record before the resume supersedes its watcher.
---@param svc subagent.Services
return function(lib, svc, state, types, discovery, recorder, start, cli_type, READ_ONLY_SANDBOX_NOTE)
	local active_watchers, end_writing = state.active_watchers, recorder.end_writing
	local find_lost, finish_subagent_record = recorder.find_lost, recorder.finish_subagent_record
	local fail_start = start.fail_start

	local function resolve_disk_resume_target(id_or_name)
		local session = svc.session
		if not (session and session.children and session.info) then
			return nil
		end
		local sinfo = session:info()
		local cur_sid = sinfo and sinfo.session_id or nil
		if type(cur_sid) ~= "string" or cur_sid == "" then
			return nil
		end
		local target_id = id_or_name
		local by_name, meta_by_id, ended = {}, {}, {}
		if session.list_records then
			local records = lib.all_records(session, "subagent")
			if type(records) == "table" then
				for _, r in ipairs(records) do
					local sid = type(r) == "table" and r.subagent_id or nil
					if type(sid) == "string" and sid ~= "" then
						if r.event == "start" then
							meta_by_id[sid] = r
							ended[sid] = nil
							if type(r.name) == "string" and r.name ~= "" then
								by_name[r.name] = sid
							end
						elseif r.event == "end" then
							ended[sid] = r.status
						end
					end
				end
				if by_name[id_or_name] then
					target_id = by_name[id_or_name]
				end
			end
		end
		local ended_status = ended[target_id]
		if ended_status ~= nil and ended_status ~= "completed" then
			lib.fail(
				"subagent.resume_rejected",
				("cannot resume subagent with status '%s': %s"):format(tostring(ended_status), target_id)
			)
		end
		local ok_children, children = pcall(session.children, session)
		if not ok_children or type(children) ~= "table" then
			return nil
		end
		local by_id_match, by_label_match, label_ambiguous = nil, nil, false
		for _, entry in ipairs(children) do
			if type(entry) == "table" and type(entry.path) == "string" then
				local ok_hdr, hdr = pcall(mare.store.read_header, entry.path)
				if
					ok_hdr
					and type(hdr) == "table"
					and hdr.parent_session_id == cur_sid
					and type(hdr.session_id) == "string"
				then
					local hdr_type = type(hdr.meta) == "table" and hdr.meta.type or nil
					local m = meta_by_id[hdr.session_id]
					if hdr.session_id == target_id then
						by_id_match = {
							path = entry.path,
							session_id = hdr.session_id,
							name = m and m.name or nil,
							agent_type = (m and m.type) or hdr_type,
						}
						break
					elseif hdr.label == id_or_name then
						if by_label_match then
							label_ambiguous = true
						else
							by_label_match = {
								path = entry.path,
								session_id = hdr.session_id,
								name = m and m.name or nil,
								agent_type = (m and m.type) or hdr_type,
							}
						end
					end
				end
			end
		end
		if by_id_match then
			return by_id_match
		end
		if by_label_match and not label_ambiguous then
			local label_ended = ended[by_label_match.session_id]
			if label_ended ~= nil and label_ended ~= "completed" then
				lib.fail(
					"subagent.resume_rejected",
					("cannot resume subagent with status '%s': %s"):format(
						tostring(label_ended),
						by_label_match.session_id
					)
				)
			end
			return by_label_match
		end
		return nil
	end

	-- Make sure a finished run's `end` record is written before returning: wait for the
	-- background watcher's in-flight write, or write it now if the watcher has not started.
	-- A resume right after a wait would otherwise supersede that watcher and drop the record.
	local function needs_end_flush(session_id)
		return end_writing[session_id] ~= nil
			or (active_watchers[session_id] ~= nil and not state.ended_recorded[session_id])
	end
	local function flush_terminal_watcher(session_id, res)
		local writing = end_writing[session_id]
		if writing then
			if writing.committed then
				return
			end
			local tx, rx = mare.task.channel()
			writing.waiters[#writing.waiters + 1] = tx
			rx:recv()
			return
		end
		local w = active_watchers[session_id]
		if not w or state.ended_recorded[session_id] then
			return
		end
		finish_subagent_record(session_id, w.name, w.label, w.agent_type, w.started_at_ms, res, nil, w.owner)
	end

	---@param id_or_name string
	---@param prompt string
	---@param tool_context? mare.ToolContext
	local function resume_impl(id_or_name, prompt, tool_context)
		if type(id_or_name) ~= "string" or id_or_name:match("^%s*$") then
			lib.fail("invalid_arguments", "subagent id must not be empty")
		end
		if type(prompt) ~= "string" or prompt:match("^%s*$") then
			lib.fail("invalid_arguments", "subagent prompt must not be empty")
		end
		local lost_info = find_lost(id_or_name)
		if lost_info then
			lib.fail("subagent.resume_rejected", "cannot resume interrupted subagent: " .. lost_info.subagent_id)
		end
		local parent_type, cli_reason = cli_type()
		if cli_reason then
			lib.fail(state.cli_error and "invalid_arguments" or "subagent.unknown_type", cli_reason)
		end

		---@type mare.SubagentResumeOptions
		local resume_opts = { prompt = prompt }
		local existing = mare.subagent.get(id_or_name)
		local target_type = existing and existing.type or nil
		local disk_resume = false
		if not existing then
			local disk = resolve_disk_resume_target(id_or_name)
			-- a label resolves only on disk; a child still in memory resumes from its start spec
			local live = disk and mare.subagent.get(disk.session_id) or nil
			if live then
				existing, id_or_name, target_type = live, disk.session_id, live.type
			elseif disk then
				disk_resume = true
				resume_opts.transcript_path = disk.path
				resume_opts.subagent_id = disk.session_id
				resume_opts.name = disk.name
				target_type = disk.agent_type
			end
		end

		local def = nil
		if type(target_type) == "string" and target_type ~= "" then
			discovery.ensure_discovered()
			def = types.get(target_type)
			-- A disk transcript does not carry the type prompt; rebuild it like the start path.
			-- In-memory resumes keep their original spec (system and sections included) untouched.
			if disk_resume and def then
				local layered = start.role_sections(target_type, nil)
				local system = not layered and def.system or nil
				if types.is_read_only(target_type) and type(system) == "string" and system ~= "" then
					system = system .. " " .. READ_ONLY_SANDBOX_NOTE
				end
				resume_opts.system = system
				resume_opts.sections = layered
				-- only for a transcript that saved no selection of its own
				resume_opts.skills = def.skills
			end
			if types.is_read_only(target_type) then
				resume_opts.permission = "read-only"
				resume_opts.permission_ceiling = "read-only"
				resume_opts.approval_policy = "never"
				resume_opts.approval_policy_ceilings = type(resume_opts.approval_policy_ceilings) == "table"
						and resume_opts.approval_policy_ceilings
					or {}
				if not table.find(resume_opts.approval_policy_ceilings, "never") then
					resume_opts.approval_policy_ceilings[#resume_opts.approval_policy_ceilings + 1] = "never"
				end
				resume_opts.config = {
					plugins = {
						permissions = { enabled = true, preset = "read-only" },
					},
				}
			end
		end

		local declared = tool_context and tool_context.declared_tools or nil
		if
			declared ~= nil
			or (parent_type and (parent_type.tools ~= nil or #(parent_type.disallowed_tools or {}) > 0))
			or (def and (def.tools ~= nil or #(def.disallowed_tools or {}) > 0))
		then
			local cli_tools = type(mare.config.tools_enabled) == "table" and mare.config.tools_enabled or nil
			local denied = {}
			---@type string[]
			local denied_list = mare.json.array()
			for _, name in ipairs((def and def.disallowed_tools) or {}) do
				if not denied[name] then
					denied[name] = true
					denied_list[#denied_list + 1] = name
				end
			end
			for _, name in ipairs((parent_type and parent_type.disallowed_tools) or {}) do
				if not denied[name] then
					denied[name] = true
					denied_list[#denied_list + 1] = name
				end
			end
			if #denied_list > 0 then
				resume_opts.tool_ceiling_denied = denied_list
			end
			local candidate_pool = declared
			if candidate_pool == nil then
				candidate_pool = (def and def.tools) or (parent_type and parent_type.tools) or cli_tools
			end
			if candidate_pool ~= nil then
				---@type string[]
				local allow = mare.json.array()
				for _, name in ipairs(candidate_pool) do
					if
						not denied[name]
						and (not parent_type or parent_type.tools == nil or table.find(parent_type.tools, name))
						and (not def or def.tools == nil or table.find(def.tools, name))
						and (cli_tools == nil or table.find(cli_tools, name))
					then
						allow[#allow + 1] = name
					end
				end
				resume_opts.tools = allow
			end
		end

		local execution = mare.exec.current()
		local cancel = tool_context and tool_context.cancel or (execution and execution.cancel)
		local run_cancel = tool_context and (tool_context --[[@as table]]).run_cancel
		if (cancel and cancel:is_cancelled()) or (run_cancel and run_cancel:is_cancelled()) then
			lib.fail("cancelled", "subagent preparation was cancelled")
		end
		if existing and existing.status ~= "running" then
			local sid = existing.subagent_id
			if needs_end_flush(sid) then
				local wok, res = pcall(mare.subagent.wait, sid, { cancel = cancel })
				if (wok and type(res) == "table" and res.cancelled) or (cancel and cancel:is_cancelled()) then
					lib.fail("cancelled", "subagent preparation was cancelled")
				end
				if wok and type(res) == "table" and not res.timed_out then
					flush_terminal_watcher(sid, res)
				end
			end
		end
		local ok, handle_or_err = pcall(mare.subagent.resume, id_or_name, resume_opts)
		if not ok then
			fail_start(handle_or_err)
		end
		return handle_or_err
	end

	return {
		flush_terminal_watcher = flush_terminal_watcher,
		resume_impl = resume_impl,
	}
end
