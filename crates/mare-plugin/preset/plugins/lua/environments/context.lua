-- environments.context: background open, snapshot(), status watching, error formatting,
-- and the model-facing `environments` system prompt section.
local OS_NAMES = { linux = "Linux", macos = "macOS", windows = "Windows" }

return function(state, ensure_declare, _ensure_binding)
	local ctx = state.ctx

	local function handle_key(id, generation)
		return id .. ":" .. generation
	end

	local function format_error_for_model(id, err, code, bin)
		if code == "ENV_NOT_DECLARED" then
			return ("This session is bound to %s, which is no longer configured. Tell the user."):format(id)
		elseif code == "ENV_CHANGED" then
			return ("%s's configuration changed after this call was approved. Call the tool again."):format(id)
		elseif code == "ENV_EXECUTOR_MISSING" then
			if bin then
				return ("mare could not be started on %s at %s."):format(id, bin)
			end
			return ("mare could not be started on %s."):format(id)
		elseif code == "ENV_LOST" then
			return ("The connection to %s dropped while this call was running, so it may or may not have taken effect. Check its result on %s before repeating it."):format(
				id,
				id
			)
		elseif code == "ENV_UNSUPPORTED" then
			return tostring(err or ("Not supported on " .. id))
		end
		return ("Could not reach %s: %s. The call did not run. Tell the user; don't try it on another machine."):format(
			id,
			tostring(err or "connection failed")
		)
	end

	local function report_open_failure(decl, target, err, code)
		local epoch = target:epoch()
		local key = ("%s:%s:%d:%s"):format(decl.id, decl.generation, epoch, tostring(code or err))
		if state.reported_errors[key] then
			return
		end
		state.reported_errors[key] = true
		local msg
		if code == "ENV_EXECUTOR_MISSING" then
			if decl.bin then
				msg = ("mare could not be started on %s at %s (%s). Install mare on %s or set `bin` in its declaration."):format(
					decl.id,
					decl.bin,
					tostring(err or "executor missing"),
					decl.id
				)
			else
				msg = ("mare could not be started on %s (%s). Check the environment's command declaration."):format(
					decl.id,
					tostring(err or "executor missing")
				)
			end
		else
			msg = ("Could not connect to %s: %s."):format(decl.id, tostring(err or "offline"))
		end
		mare.log("warn", "environments: " .. msg)
		if mare.ui and mare.ui.connected and mare.ui.connected() and mare.ui.notify then
			pcall(mare.ui.notify, msg, "warning")
		end
	end

	local function emit_changed(decl, target, status, reason)
		if ctx.bus then
			ctx.bus:emit("environments/changed", {
				env_id = decl.id,
				status = status,
				fingerprint = decl.generation,
				epoch = target:epoch(),
				reason = reason,
			})
		end
	end

	local function invalidate_context()
		local context = state.svc.context
		if context and context.invalidate then
			pcall(context.invalidate, context)
		end
	end

	local function watch_target(decl, target)
		local key = handle_key(decl.id, decl.generation)
		if state.status_disposers[key] then
			return
		end
		local dispose = target:on_status(function(status, err)
			if state.bound and state.bound.id == decl.id and state.bound.generation == decl.generation then
				state.snap = {
					status = status,
					info = target:info(),
					error = err,
					error_code = err and tostring(err):match("(ENV_[A-Z_]+)") or nil,
				}
				invalidate_context()
			end
			emit_changed(decl, target, status, err)
		end)
		state.status_disposers[key] = dispose
	end

	local function start_background_open(decl, target)
		if not target or target:is_local() then
			return
		end
		local st = target:status()
		if st == "ready" then
			state.snap = { status = "ready", info = target:info() }
			return
		end
		if state.open_target == target and state.open_active then
			return
		end
		if state.open_cancel then
			pcall(state.open_cancel.cancel, state.open_cancel)
		end
		local tok = mare.task.token()
		state.open_cancel = tok
		state.open_target = target
		state.open_active = true
		if state.bound and state.bound.id == decl.id and state.bound.generation == decl.generation and st == "idle" then
			state.snap = { status = "connecting", info = target:info() }
		end
		ctx:spawn(function()
			local timeout_ms = state.effective_timeout_ms or 30000
			local info, err, code
			local timed_out = false
			local which = mare.task.select(function()
				info, err, code = target:open({ cancel = tok })
			end, function()
				if mare.task.sleep(timeout_ms, tok) then
					timed_out = true
					tok:cancel()
				end
			end)
			if state.open_cancel == tok then
				state.open_cancel = nil
				state.open_target = nil
				state.open_active = false
			end
			if state.bound and state.bound.id == decl.id and state.bound.generation == decl.generation then
				if info and which == 1 and not timed_out then
					state.snap = { status = "ready", info = info }
					invalidate_context()
				else
					local final_code = timed_out and "ENV_OFFLINE" or (code or "ENV_OFFLINE")
					local final_err = timed_out and ("connection timed out after %dms"):format(timeout_ms) or err
					local prev_status = target:status()
					state.snap = {
						status = "lost",
						info = target:info(),
						error = final_err,
						error_code = final_code,
					}
					invalidate_context()
					report_open_failure(decl, target, final_err, final_code)
					-- watch_target's on_status already emits for target-driven transitions; only emit on local timeout.
					if timed_out and prev_status ~= "lost" then
						emit_changed(decl, target, "lost", final_err)
					end
				end
			end
		end)
	end

	local function resolve(id, cancel)
		local b = state.bound
		if not b then
			if id == nil or id == "local" then
				return mare.target.localhost()
			end
			return nil, ("Unknown environment: %s"):format(tostring(id)), "ENV_NOT_DECLARED"
		end
		if id ~= nil and id ~= b.id then
			return nil, ("Environment %s is not bound in this session."):format(tostring(id)), "ENV_UNSUPPORTED"
		end
		if b.missing then
			return nil, format_error_for_model(b.id, nil, "ENV_NOT_DECLARED", b.bin), "ENV_NOT_DECLARED"
		end
		if b.changed then
			return nil, format_error_for_model(b.id, nil, "ENV_CHANGED", b.bin), "ENV_CHANGED"
		end
		local decl = ensure_declare().get(b.id)
		if not decl then
			return nil, format_error_for_model(b.id, nil, "ENV_NOT_DECLARED", b.bin), "ENV_NOT_DECLARED"
		end
		if decl.generation ~= b.generation then
			return nil, format_error_for_model(b.id, nil, "ENV_CHANGED", b.bin), "ENV_CHANGED"
		end
		local target = b.target
		if not target then
			return nil, format_error_for_model(b.id, "handle unavailable", "ENV_OFFLINE", b.bin), "ENV_OFFLINE"
		end
		local st = target:status()
		if st == "ready" then
			return target
		end
		if cancel and cancel:is_cancelled() then
			return nil, "Tool call cancelled", "CANCELLED"
		end
		-- Wait for the open (bounded by connect_timeout_ms and caller cancel token).
		local timeout_ms = state.effective_timeout_ms or 30000
		local tok = mare.task.token()
		local info, err, code
		local timed_out = false
		local cancelled = false
		local which
		if cancel then
			which = mare.task.select(function()
				info, err, code = target:open({ cancel = tok })
			end, function()
				if mare.task.sleep(timeout_ms, tok) then
					timed_out = true
					tok:cancel()
				end
			end, function()
				cancel:wait()
				cancelled = true
				tok:cancel()
			end)
		else
			which = mare.task.select(function()
				info, err, code = target:open({ cancel = tok })
			end, function()
				if mare.task.sleep(timeout_ms, tok) then
					timed_out = true
					tok:cancel()
				end
			end)
		end
		if cancelled or (cancel and cancel:is_cancelled()) then
			return nil, "Tool call cancelled", "CANCELLED"
		end
		if info and which == 1 and not timed_out then
			state.snap = { status = "ready", info = info }
			return target
		end
		local final_code = timed_out and "ENV_OFFLINE" or (code or "ENV_OFFLINE")
		local final_err = timed_out and ("connection timed out after %dms"):format(timeout_ms) or err
		state.snap = {
			status = "lost",
			info = target:info(),
			error = final_err,
			error_code = final_code,
		}
		report_open_failure(decl, target, final_err, final_code)
		return nil, format_error_for_model(b.id, final_err, final_code, b.bin), final_code
	end

	local function snapshot()
		local s = state.snap or { status = "idle" }
		return {
			info = s.info,
			instructions = s.instructions,
			skills = s.skills,
			status = s.status,
			error = s.error,
			error_code = s.error_code,
		}
	end

	local function target_aware_tool_names()
		local tools = state.svc.tools
		if not (tools and tools.list) then
			return {}
		end
		local names = {}
		for _, def in ipairs(tools:list()) do
			if type(def.target) == "table" then
				names[#names + 1] = def.name
			end
		end
		table.sort(names)
		return names
	end

	local function section_text()
		local b = state.bound
		if not b then
			return nil
		end
		local lines = {}
		lines[#lines + 1] = ("Execution environment: %s (%s)."):format(b.id, b.kind or "remote")
		if b.missing then
			lines[#lines + 1] = ("%s is no longer configured. Tell the user. Never redo the work on another machine."):format(
				b.id
			)
			return table.concat(lines, "\n")
		end
		if b.changed then
			lines[#lines + 1] = ("%s's configuration changed. Tell the user. Never redo the work on another machine."):format(
				b.id
			)
			return table.concat(lines, "\n")
		end
		lines[#lines + 1] = ("Files and commands run by target-aware tools in this session live on %s, not on the user's machine."):format(
			b.id
		)
		local target_tools = target_aware_tool_names()
		if #target_tools > 0 then
			lines[#lines + 1] = ("These tools act on %s: %s."):format(b.id, table.concat(target_tools, ", "))
		end
		lines[#lines + 1] = "Local-machine tools are hidden in this session."
		lines[#lines + 1] = ("Web, MCP, @path, /add-dir, instructions and skills still use the user's machine today; bash and !cmd run on %s without a sandbox (foreground only)."):format(
			b.id
		)
		lines[#lines + 1] = ("Working directory on %s: %s"):format(b.id, b.cwd)
		local s = state.snap or {}
		local info = s.info
		if s.status == "ready" and info then
			local os_name = OS_NAMES[info.os] or tostring(info.os)
			lines[#lines + 1] = ("OS: %s (%s)."):format(os_name, tostring(info.arch or "unknown"))
			if info.shell and info.shell.path then
				lines[#lines + 1] = ("Shell for commands: %s (%s)"):format(
					tostring(info.shell.kind or "sh"),
					tostring(info.shell.path)
				)
			end
		elseif s.status == "connecting" or s.status == "idle" then
			lines[#lines + 1] = ("%s is connecting."):format(b.id)
		else
			lines[#lines + 1] = ("%s is not reachable right now."):format(b.id)
		end
		lines[#lines + 1] = ("If %s cannot be reached, tell the user. Never redo the work on another machine."):format(
			b.id
		)
		return table.concat(lines, "\n")
	end

	return {
		watch_target = watch_target,
		start_background_open = start_background_open,
		resolve = resolve,
		snapshot = snapshot,
		section_text = section_text,
		format_error_for_model = format_error_for_model,
	}
end
