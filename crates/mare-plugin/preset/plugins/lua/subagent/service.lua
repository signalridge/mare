-- The `subagent` service: start, types, drain, list / get / transcript, wait, steer, resume
-- and cancel.
---@param ctx mare.Ctx
---@param svc subagent.Services
return function(ctx, lib, svc, state, types, discovery, recorder, start, resume, watch)
	local notices = state.notices
	local find_lost, lost_wait, with_lost = recorder.find_lost, recorder.lost_wait, recorder.with_lost
	local transcript_paths, supersede_watcher = recorder.transcript_paths, recorder.supersede_watcher
	local start_impl, fail_steer = start.start_impl, start.fail_steer
	local resume_impl, flush_terminal_watcher = resume.resume_impl, resume.flush_terminal_watcher
	local attach_background_watcher = watch.attach_background_watcher

	lib.service(ctx, "subagent", {
		---@param opts { prompt: string, type?: string, fork?: mare.SubagentFork, name?: string, run_id?: string, seq?: integer, label?: string, phase?: string, task?: string, description?: string, model?: string, effort?: string, params?: table<string, any>, system?: string, persona?: string, sections?: table[], cwd?: string, tools?: string[], skills?: string[], messages?: table[], config?: table, output_schema?: table, permission?: string, permission_ceiling?: string, approval_policy?: string, approval_policy_ceilings?: string[], approval_review_required?: boolean, required_services?: string[], no_session?: boolean, agent_label?: string, tool_discovery_sources?: string[], tool_discovery_names?: string[], tool_ceiling_denied?: string[] }
		start = function(_, _, opts)
			local handle_or_err = start_impl(opts)
			---@cast handle_or_err mare.SubagentHandle
			local info = handle_or_err:info()
			attach_background_watcher(
				info.subagent_id,
				opts and opts.name,
				opts and (opts.label or opts.task or opts.name),
				info.type,
				info.started_at_ms,
				false
			)
			return info
		end,
		register_type = function(_, caller, definition, opts)
			return types.register(caller, definition, opts)
		end,
		list_types = function()
			discovery.ensure_discovered()
			return types.list()
		end,
		drain = function()
			state.draining = true
			local guard <close> = setmetatable({}, {
				__close = function()
					state.draining = false
				end,
			})
			mare.subagent.drain_session()
			local pending = {}
			for _, rx in pairs(notices) do
				pending[#pending + 1] = rx
			end
			for _, rx in ipairs(pending) do
				rx:recv()
			end
			return {}
		end,
		---@param opts? {cursor?: string, limit?: integer}
		list = function(_, _, opts)
			local raw = mare.subagent.list() or {}
			return lib.paginate(with_lost(raw), opts)
		end,
		get = function(_, _, subagent_id)
			local info = mare.subagent.get(subagent_id)
			if not info and find_lost(subagent_id) then
				return lib.copy_deep(find_lost(subagent_id))
			end
			if not info then
				lib.fail("subagent.unknown_subagent", "unknown subagent: " .. tostring(subagent_id))
			end
			return info
		end,
		get_transcript = function(_, _, subagent_id)
			local ok, reader_or_err = pcall(mare.subagent.open_transcript, subagent_id)
			if not ok then
				local info = find_lost(subagent_id)
				if info then
					local session = svc.session
					local path = session and transcript_paths(session)(info.subagent_id) or nil
					local messages
					if path then
						local rok, entries = pcall(mare.store.read, path, { lenient = true })
						if rok and type(entries) == "table" then
							messages = mare.json.array()
							for _, e in ipairs(entries) do
								if type(e) == "table" and e.type == "message" and type(e.message) == "table" then
									messages[#messages + 1] = e.message
								end
							end
						end
					end
					return {
						subagent_id = info.subagent_id,
						live = false,
						status = "interrupted",
						has_session_file = path ~= nil,
						messages = messages,
						error = info.error and lib.copy_deep(info.error) or nil,
					}
				end
				local msg = lib.clean_error(reader_or_err)
				if msg:find("unknown subagent:", 1, true) then
					lib.fail("subagent.unknown_subagent", msg)
				end
				mare.log("debug", ("subagent get_transcript failed: %s"):format(tostring(reader_or_err)))
				error(msg ~= "" and msg or reader_or_err, 0)
			end
			local ok_snap, snap_or_err = pcall(reader_or_err.snapshot, reader_or_err)
			pcall(reader_or_err.close, reader_or_err)
			if not ok_snap then
				mare.log("debug", ("subagent snapshot failed: %s"):format(tostring(snap_or_err)))
				local msg = lib.clean_error(snap_or_err)
				error(msg ~= "" and msg or snap_or_err, 0)
			end
			return snap_or_err
		end,
		---@param opts? mare.SubagentWaitOpts
		wait = function(_, _, subagent_id, opts)
			local ok, res = pcall(mare.subagent.wait, subagent_id, opts)
			if not ok then
				local msg = lib.clean_error(res)
				if msg:find("unknown subagent:", 1, true) and find_lost(subagent_id) then
					return lost_wait(find_lost(subagent_id))
				elseif msg:find("unknown subagent:", 1, true) then
					lib.fail("subagent.unknown_subagent", msg)
				elseif msg:find("invalid timeout_ms:", 1, true) then
					lib.fail("invalid_arguments", msg)
				end
				mare.log("debug", ("subagent wait failed: %s"):format(tostring(res)))
				error(msg ~= "" and msg or res, 0)
			end
			if type(res) == "table" and not res.cancelled and not res.timed_out then
				flush_terminal_watcher(res.subagent_id, res)
			end
			return res
		end,
		steer = function(_, _, subagent_id, text)
			local ok, delivered = pcall(mare.subagent.steer, subagent_id, text)
			if not ok and find_lost(subagent_id) then
				delivered = false
			elseif not ok then
				fail_steer(delivered)
			end
			if not delivered then
				lib.fail("subagent.steer_rejected", "subagent is already finished: " .. tostring(subagent_id))
			end
			return {}
		end,
		resume = function(_, _, subagent_id, prompt)
			local handle = resume_impl(subagent_id, prompt)
			---@cast handle mare.SubagentHandle
			local info = handle:info()
			supersede_watcher(info.subagent_id)
			attach_background_watcher(info.subagent_id, info.name, info.label, info.type, info.started_at_ms, false)
			return info
		end,
		cancel = function(_, _, subagent_id)
			local ok, err = pcall(mare.subagent.cancel, subagent_id)
			if not ok and find_lost(subagent_id) then
				return {}
			elseif not ok then
				local msg = lib.clean_error(err)
				if msg:find("unknown subagent:", 1, true) then
					lib.fail("subagent.unknown_subagent", msg)
				end
				mare.log("debug", ("subagent cancel failed: %s"):format(tostring(err)))
				error(msg ~= "" and msg or err, 0)
			end
			return {}
		end,
	})
end
