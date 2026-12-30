-- environments.binding: session binding record, resume, /new, fork, origin rule, and
-- subagent child inheritance.
local ACP_REFUSAL = "--env cannot be used with mare acp: ACP sessions run in the editor's environment"

return function(state, ensure_declare)
	local ctx = state.ctx

	local function session_info()
		local session = state.svc.session
		return session and session.info and session:info() or nil
	end

	local function session_origin()
		local info = session_info()
		return info and info.origin or nil
	end

	local function origin_allows_binding(origin)
		return origin == "tui" or origin == "headless"
	end

	local function notify(msg, level)
		mare.log(level == "error" and "error" or "warn", "environments: " .. msg)
		if mare.ui and mare.ui.connected and mare.ui.connected() and mare.ui.notify then
			pcall(mare.ui.notify, msg, level or "warning")
		end
	end

	local function handle_key(id, generation)
		return id .. ":" .. generation
	end

	local function get_or_connect(decl)
		local key = handle_key(decl.id, decl.generation)
		local existing = state.handles[key]
		if existing then
			return existing
		end
		local target = mare.target.connect(decl.id, {
			argv = decl.argv,
			cwd = decl.cwd,
			sandbox = decl.sandbox,
			env = decl.env,
			connect_timeout_ms = state.effective_timeout_ms or 30000,
		})
		state.handles[key] = target
		if state.ensure_context then
			state.ensure_context().watch_target(decl, target)
		end
		return target
	end

	local function persist_binding(binding)
		local session = state.svc.session
		if not (session and session.add_record) then
			return
		end
		local payload = binding and { id = binding.id, cwd = binding.cwd, generation = binding.generation }
			or { id = "local", cwd = mare.cwd, generation = "local" }
		pcall(session.add_record, session, "environments/binding", payload)
	end

	local function invalidate_tools_and_context()
		local tools = state.svc.tools
		if tools and tools.invalidate then
			pcall(tools.invalidate, tools)
		end
		local context = state.svc.context
		if context and context.invalidate then
			pcall(context.invalidate, context)
		end
	end

	local function clear_binding()
		state.bound = nil
		state.snap = { status = "local" }
		invalidate_tools_and_context()
	end

	local function emit_bound(b)
		if ctx.bus then
			ctx.bus:emit("environments/bound", { env_id = b.id, cwd = b.cwd, fingerprint = b.generation })
		end
	end

	local function apply_remote_binding(id, cwd, recorded_gen, opts)
		opts = opts or {}
		local declare = ensure_declare()
		local decl = declare.get(id)
		if not decl then
			local b = {
				id = id,
				cwd = cwd or "/",
				generation = recorded_gen or "missing",
				missing = true,
				kind = "missing",
			}
			state.bound = b
			state.snap = {
				status = "missing",
				error = ("Environment %q is no longer configured."):format(id),
				error_code = "ENV_NOT_DECLARED",
			}
			if opts.persist then
				persist_binding(b)
			end
			invalidate_tools_and_context()
			emit_bound(b)
			if opts.notice ~= false then
				notify(
					("This session is bound to %s, which is no longer configured. Target-aware tools will refuse to run until it is restored."):format(
						id
					),
					"warning"
				)
			end
			return b
		end

		if recorded_gen and recorded_gen ~= decl.generation then
			if opts.is_child then
				local b = {
					id = id,
					cwd = cwd or decl.cwd,
					generation = recorded_gen,
					changed = true,
					kind = decl.kind,
					bin = decl.bin,
				}
				state.bound = b
				state.snap = {
					status = "changed",
					error = ("%s's configuration changed since the parent bound it."):format(id),
					error_code = "ENV_CHANGED",
				}
				invalidate_tools_and_context()
				emit_bound(b)
				return b
			end
			-- Normal resume: rebind to the updated declaration with a notice.
			notify(("%s's configuration changed since this session last ran."):format(id), "warning")
			opts.persist = true
		end

		local target = get_or_connect(decl)
		local b = {
			id = decl.id,
			cwd = cwd or decl.cwd,
			generation = decl.generation,
			kind = decl.kind,
			bin = decl.bin,
			target = target,
		}
		state.bound = b
		local st, serr = target:status()
		state.snap = {
			status = st,
			info = target:info(),
			error = serr,
		}
		if opts.persist then
			persist_binding(b)
		end
		invalidate_tools_and_context()
		emit_bound(b)
		if opts.open ~= false then
			state.ensure_context().start_background_open(decl, target)
		end
		return b
	end

	local function latest_binding_record()
		local session = state.svc.session
		if not (session and session.list_records) then
			return nil
		end
		local ok, page =
			pcall(session.list_records, session, "environments/binding", { branch = "current", limit = 1000 })
		if not ok or type(page) ~= "table" or type(page.data) ~= "table" or #page.data == 0 then
			return nil
		end
		-- Active branch, last record wins (list_records returns entry payloads directly).
		local last = page.data[#page.data]
		if type(last) ~= "table" or type(last.id) ~= "string" then
			return nil
		end
		return last
	end

	local function bind_from_flags_or_default(persist)
		local declare = ensure_declare()
		declare.load_config()
		local origin = session_origin()
		local env_flag = mare.flags and mare.flags.get("env") or nil
		local cwd_flag = mare.flags and mare.flags.get("env-cwd") or nil

		if cwd_flag ~= nil and env_flag == nil then
			notify("--env-cwd requires --env", "error")
			state.acp_env_error = origin == "acp" and ACP_REFUSAL or nil
			clear_binding()
			return
		end
		if env_flag ~= nil then
			if origin == "acp" then
				state.acp_env_error = ACP_REFUSAL
				notify(ACP_REFUSAL, "error")
				clear_binding()
				return
			end
			if origin ~= nil and not origin_allows_binding(origin) then
				notify(("--env cannot be used with %s sessions: staying local"):format(origin), "warning")
				clear_binding()
				return
			end
			if env_flag == "local" then
				clear_binding()
				if persist then
					persist_binding(nil)
				end
				return
			end
			local cwd = cwd_flag
			if cwd ~= nil and not declare.is_abs_posix(cwd) then
				notify(("--env-cwd %q must be an absolute POSIX path"):format(tostring(cwd)), "error")
				clear_binding()
				return
			end
			apply_remote_binding(env_flag, cwd, nil, { persist = persist })
			return
		end
		if origin == nil or not origin_allows_binding(origin) then
			clear_binding()
			return
		end
		local def_id = state.effective_default
		if type(def_id) == "string" and def_id ~= "" and def_id ~= "local" then
			apply_remote_binding(def_id, nil, nil, { persist = persist })
		else
			clear_binding()
		end
	end

	local function apply_record(rec, opts)
		if not rec or rec.id == "local" then
			clear_binding()
			return false
		end
		apply_remote_binding(rec.id, rec.cwd, rec.generation, opts)
		return true
	end

	local function bind_child_from_config()
		local declare = ensure_declare()
		declare.load_config()
		local inherited = state.effective_bound
		if type(inherited) ~= "table" or type(inherited.id) ~= "string" then
			return false
		end
		if inherited.id == "local" then
			clear_binding()
			return true
		end
		apply_remote_binding(inherited.id, inherited.cwd, inherited.generation, { is_child = true, persist = false })
		return true
	end

	local function init()
		local declare = ensure_declare()
		declare.load_config()
		if mare.mode == "child" then
			if bind_child_from_config() then
				return
			end
		end
		local rec = latest_binding_record()
		if rec then
			apply_record(rec, { persist = false })
			return
		end
		local info = session_info()
		if info and (info.message_count or 0) > 0 then
			state.has_turn = true
			clear_binding()
			return
		end
		bind_from_flags_or_default(info ~= nil)
	end

	local function on_event(reason, _ev)
		if reason == "loaded" or reason == "resume" then
			local info = session_info()
			state.has_turn = (info and (info.message_count or 0) > 0) or false
			if mare.mode == "child" and bind_child_from_config() then
				return
			end
			local rec = latest_binding_record()
			if rec then
				apply_record(rec, { persist = false })
			else
				clear_binding()
			end
		elseif reason == "fork" then
			local rec = latest_binding_record()
			if rec then
				apply_record(rec, { persist = false })
			elseif state.bound then
				persist_binding(state.bound)
			end
		elseif reason == "new" then
			state.has_turn = false
			-- `/new` keeps the current binding (and persists it into the new session).
			if state.bound then
				persist_binding(state.bound)
				if state.bound.target then
					local decl = ensure_declare().get(state.bound.id)
					if decl then
						state.ensure_context().start_background_open(decl, state.bound.target)
					end
				end
			else
				bind_from_flags_or_default(true)
			end
		end
	end

	local function current()
		local b = state.bound
		if not b then
			return {
				env_id = "local",
				cwd = mare.cwd,
				fingerprint = "local",
				target = mare.target.localhost(),
				kind = "local",
				status = "ready",
			}
		end
		local status = state.snap and state.snap.status or "idle"
		return {
			env_id = b.id,
			cwd = b.cwd,
			fingerprint = b.generation,
			target = b.target,
			kind = b.kind,
			status = status,
			missing = b.missing,
			changed = b.changed,
		}
	end

	local function list()
		local declare = ensure_declare()
		local decls = declare.all()
		local cur = state.bound
		local ids = {}
		for id in pairs(decls) do
			ids[#ids + 1] = id
		end
		table.sort(ids)
		local out = mare.json.array()
		for _, id in ipairs(ids) do
			local d = decls[id]
			local h = state.handles[handle_key(d.id, d.generation)]
			local status = h and select(1, h:status()) or "idle"
			local info = h and h:info() or nil
			out[#out + 1] = {
				env_id = d.id,
				kind = d.kind,
				cwd = (cur and cur.id == d.id and cur.cwd) or d.cwd,
				status = status,
				fingerprint = d.generation,
				current = cur ~= nil and cur.id == d.id,
				executor_version = info and info.executor_version or nil,
			}
		end
		if cur and cur.missing then
			out[#out + 1] = {
				env_id = cur.id,
				kind = "missing",
				cwd = cur.cwd,
				status = "missing",
				fingerprint = cur.generation,
				current = true,
			}
		end
		return out
	end

	local function use(id, cwd)
		local info = session_info()
		if state.has_turn or (info and (info.message_count or 0) > 0) then
			return nil, "Cannot switch execution environment after the first turn."
		end
		local origin = session_origin()
		if origin ~= nil and not origin_allows_binding(origin) then
			return nil, ("Cannot bind environment in a %s session."):format(origin)
		end
		if id == "local" then
			clear_binding()
			persist_binding(nil)
			return true
		end
		local declare = ensure_declare()
		local decl = declare.get(id)
		if not decl then
			return nil, ("Unknown environment: %s"):format(tostring(id))
		end
		if cwd ~= nil and not declare.is_abs_posix(cwd) then
			return nil, ("cwd must be an absolute POSIX path: %s"):format(tostring(cwd))
		end
		apply_remote_binding(id, cwd, nil, { persist = true })
		return true
	end

	local function reconnect()
		local b = state.bound
		if not b then
			return nil, "No remote environment is bound in this session."
		end
		if b.missing then
			return nil, ("Environment %s is no longer configured."):format(b.id)
		end
		local decl = ensure_declare().get(b.id)
		if not decl then
			return nil, ("Environment %s is no longer configured."):format(b.id)
		end
		-- Close and reopen with the same generation (new connection epoch).
		if state.open_cancel then
			pcall(state.open_cancel.cancel, state.open_cancel)
			state.open_cancel = nil
		end
		state.open_target = nil
		state.open_active = false
		local old_key = handle_key(b.id, b.generation)
		local old = state.handles[old_key]
		if state.status_disposers[old_key] then
			pcall(state.status_disposers[old_key])
			state.status_disposers[old_key] = nil
		end
		if old then
			pcall(old.close, old)
			state.handles[old_key] = nil
		end
		apply_remote_binding(decl.id, b.cwd, nil, { persist = false })
		return true
	end

	return {
		init = init,
		on_event = on_event,
		current = current,
		list = list,
		use = use,
		reconnect = reconnect,
		handle_key = handle_key,
	}
end
