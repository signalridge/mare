-- environments.binding: session binding record, resume, /new, fork, origin rule, and
-- subagent child inheritance.
local ACP_REFUSAL = "--env cannot be used with mare acp: ACP sessions run in the editor's environment"
local T = mare.i18n.bind("environments")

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

	local function set_env_error(msg, emit_notice)
		local changed = state.env_error ~= msg
		state.env_error = msg
		if emit_notice ~= false and changed then
			notify(msg, "error")
		end
	end

	local function clear_env_error()
		state.env_error = nil
		state.pending_flag_id = nil
		state.pending_flag_cwd = nil
		state.pending_flag_persist = false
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

	local function emit_bound(b)
		if ctx.bus then
			ctx.bus:emit("environments/bound", {
				env_id = b and b.id or "local",
				cwd = b and b.cwd or mare.cwd,
				fingerprint = b and b.generation or "local",
			})
		end
	end

	local function clear_binding()
		local had_bound = state.bound ~= nil
		state.bound = nil
		state.snap = { status = "local" }
		invalidate_tools_and_context()
		if had_bound then
			emit_bound(nil)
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
			if opts.persist and not opts.defer_missing then
				persist_binding(b)
			end
			invalidate_tools_and_context()
			emit_bound(b)
			if opts.notice ~= false and not opts.defer_missing then
				b.notified_missing = true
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

	local function settle_flag()
		state.flag_open = false
		clear_env_error()
	end

	local function wants_startup_resume()
		return not state.session_started
			and mare.args ~= nil
			and (mare.args["continue"] == true or mare.args.resume ~= nil)
	end

	local function bind_from_flags_or_default(persist)
		local declare = ensure_declare()
		declare.load_config()
		local origin = session_origin()
		local env_flag = mare.flags and mare.flags.get("env") or nil
		local cwd_flag = mare.flags and mare.flags.get("env-cwd") or nil

		if cwd_flag ~= nil and env_flag == nil then
			set_env_error(origin == "acp" and ACP_REFUSAL or "--env-cwd requires --env")
			clear_binding()
			return
		end
		if env_flag ~= nil then
			if origin == "acp" then
				set_env_error(ACP_REFUSAL)
				clear_binding()
				return
			end
			if origin ~= nil and not origin_allows_binding(origin) then
				set_env_error(("--env cannot be used with %s sessions"):format(origin))
				clear_binding()
				return
			end
			if env_flag == "local" then
				settle_flag()
				clear_binding()
				if persist then
					persist_binding(nil)
				end
				return
			end
			local cwd = cwd_flag
			if cwd ~= nil and not declare.is_abs_posix(cwd) then
				set_env_error(("--env-cwd %q must be an absolute POSIX path"):format(tostring(cwd)))
				clear_binding()
				return
			end
			if not declare.get(env_flag) then
				if not state.startup_done then
					state.pending_flag_id = env_flag
					state.pending_flag_cwd = cwd
					state.pending_flag_persist = persist
					apply_remote_binding(env_flag, cwd, nil, { persist = false, defer_missing = true, notice = false })
					return
				end
				clear_binding()
				set_env_error(("Environment %q is not declared."):format(env_flag))
				return
			end
			settle_flag()
			apply_remote_binding(env_flag, cwd, nil, { persist = persist })
			return
		end
		settle_flag()
		if origin == nil or not origin_allows_binding(origin) then
			clear_binding()
			return
		end
		local def_id = state.effective_default
		if type(def_id) == "string" and def_id ~= "" and def_id ~= "local" then
			apply_remote_binding(def_id, nil, nil, { persist = persist, defer_missing = not state.startup_done })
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

	local function session_has_messages(info)
		if not info or (info.count or 0) == 0 then
			return false
		end
		local session = state.svc.session
		if not (session and session.entries) then
			return false
		end
		local ok, entries = pcall(session.entries, session)
		if not ok or type(entries) ~= "table" then
			return false
		end
		for i = 1, #entries do
			local e = entries[i]
			if type(e) == "table" and e.type == "message" then
				return true
			end
		end
		return false
	end

	local function check_flag_against_existing(rec, info)
		local env_flag = mare.flags and mare.flags.get("env") or nil
		local cwd_flag = mare.flags and mare.flags.get("env-cwd") or nil
		if cwd_flag ~= nil and env_flag == nil then
			set_env_error(session_origin() == "acp" and ACP_REFUSAL or "--env-cwd requires --env")
			return false
		end
		if env_flag == nil then
			settle_flag()
			return true
		end
		local origin = session_origin()
		if origin == "acp" then
			set_env_error(ACP_REFUSAL)
			return false
		end
		if origin ~= nil and not origin_allows_binding(origin) then
			set_env_error(("--env cannot be used with %s sessions"):format(origin))
			return false
		end
		if cwd_flag ~= nil and not ensure_declare().is_abs_posix(cwd_flag) then
			set_env_error(("--env-cwd %q must be an absolute POSIX path"):format(tostring(cwd_flag)))
			return false
		end
		local existing_id = rec and rec.id or "local"
		local has_turns = session_has_messages(info)
		if (rec or has_turns) and env_flag ~= existing_id then
			set_env_error(
				("Cannot use --env %s on a resumed session bound to %s (start without --env, or /new)."):format(
					env_flag,
					existing_id
				)
			)
			return false
		end
		settle_flag()
		return true
	end

	local function init()
		local declare = ensure_declare()
		declare.load_config()
		if mare.mode == "child" then
			if bind_child_from_config() then
				state.flag_open = false
				return
			end
		end
		local rec = latest_binding_record()
		local info = session_info()
		local has_msgs = session_has_messages(info)
		-- During a full `/reload`, this plugin restarts with an empty placeholder session before
		-- session/startup restores `carried_session_id`. Wait for that restore instead of binding
		-- (and settling the flag) on the placeholder.
		if
			state.carried_session_id ~= nil
			and info ~= nil
			and info.session_id ~= state.carried_session_id
			and not rec
			and not has_msgs
		then
			return
		end
		if info and info.session_id then
			state.last_session_id = info.session_id
		end
		if rec then
			if
				state.flag_open
				and (not state.session_started or (info and info.session_id == state.carried_session_id))
			then
				check_flag_against_existing(rec, info)
			end
			apply_record(rec, { persist = false, defer_missing = not state.startup_done })
			return
		end
		if has_msgs then
			state.has_turn = true
			if
				state.flag_open
				and (not state.session_started or (info and info.session_id == state.carried_session_id))
			then
				check_flag_against_existing(nil, info)
			end
			clear_binding()
			return
		end
		-- On a fresh start with `-r` / `-c`, wait for session/started or the startup resume
		-- so a cancelled picker or missing session keeps the flag/default open instead of going local.
		if wants_startup_resume() then
			return
		end
		if state.flag_open then
			bind_from_flags_or_default(info ~= nil)
		elseif not state.startup_done then
			bind_from_flags_or_default(info ~= nil)
		else
			clear_binding()
		end
	end

	local function on_event(reason, _ev)
		if reason == "started" then
			local info = session_info()
			if info and info.session_id then
				state.last_session_id = info.session_id
			end
			local rec = latest_binding_record()
			local has_msgs = session_has_messages(info)
			state.has_turn = has_msgs
			state.session_started = true
			state.carried_session_id = nil
			if mare.mode == "child" and bind_child_from_config() then
				state.flag_open = false
				return
			end
			if state.flag_open then
				if rec or has_msgs then
					check_flag_against_existing(rec, info)
					if rec then
						apply_record(rec, { persist = false, defer_missing = not state.startup_done })
					else
						clear_binding()
					end
				else
					-- Cancelled picker, `-r <text>` Esc, `--session-id`, or plain start: bind flag now.
					bind_from_flags_or_default(info ~= nil)
				end
			elseif not rec and not has_msgs and not state.bound then
				-- No `--env` flag, e.g. `default = "dev"` after a cancelled picker.
				bind_from_flags_or_default(info ~= nil)
			end
		elseif reason == "loaded" or reason == "resume" then
			local info = session_info()
			local sid = info and info.session_id or nil
			if sid then
				state.last_session_id = sid
			end
			state.has_turn = session_has_messages(info)
			if mare.mode == "child" and bind_child_from_config() then
				state.flag_open = false
				return
			end
			local rec = latest_binding_record()
			local same_reloaded = sid ~= nil and sid == state.carried_session_id
			if reason == "loaded" and same_reloaded then
				state.carried_session_id = nil
			elseif not same_reloaded and state.carried_session_id ~= nil and reason == "resume" then
				state.carried_session_id = nil
			end
			if
				state.flag_open
				and (
					not state.session_started
					or same_reloaded
					or (reason == "loaded" and state.carried_session_id ~= nil)
				)
			then
				-- Startup `-r` / `-c` session, full `/reload` placeholder, or `/reload` restoring the same session.
				if not state.session_started or same_reloaded then
					check_flag_against_existing(rec, info)
				end
				if rec then
					apply_record(rec, { persist = false, defer_missing = not state.startup_done })
				else
					clear_binding()
				end
			else
				-- Later user `/resume` or switch: settle the flag and follow this session's record.
				settle_flag()
				if rec then
					apply_record(rec, { persist = false, defer_missing = false })
				else
					clear_binding()
				end
			end
		elseif reason == "fork" then
			if state.session_started then
				settle_flag()
			end
			local rec = latest_binding_record()
			if rec then
				apply_record(rec, { persist = false, defer_missing = not state.startup_done })
			elseif state.bound then
				persist_binding(state.bound)
			else
				clear_binding()
			end
		elseif reason == "new" then
			state.has_turn = false
			state.carried_session_id = nil
			if state.flag_open then
				-- `/new` while the flag is still open (after refusal or blocked `-c`) binds to the flag.
				clear_env_error()
				bind_from_flags_or_default(true)
			elseif state.bound then
				-- `/new` keeps the current binding (and persists it into the new session).
				clear_env_error()
				if state.bound.missing then
					apply_remote_binding(state.bound.id, state.bound.cwd, state.bound.generation, { persist = true })
				else
					persist_binding(state.bound)
					if state.bound.target then
						local decl = ensure_declare().get(state.bound.id)
						if decl then
							state.ensure_context().start_background_open(decl, state.bound.target)
						end
					end
				end
			else
				-- `/new` keeps local too: do not jump back to --env or default.
				clear_env_error()
				persist_binding(nil)
			end
		end
	end

	local function on_decl_changed(id, change)
		if change == "added" then
			if state.pending_flag_id == id then
				local cwd, persist = state.pending_flag_cwd, state.pending_flag_persist
				settle_flag()
				apply_remote_binding(id, cwd, nil, { persist = persist })
			elseif state.bound and state.bound.id == id and state.bound.missing then
				apply_remote_binding(id, state.bound.cwd, nil, { persist = false })
			elseif not state.bound and not state.has_turn and not state.env_error and state.effective_default == id then
				local info = session_info()
				if origin_allows_binding(session_origin()) then
					apply_remote_binding(id, nil, nil, { persist = info ~= nil })
				end
			end
		elseif change == "removed" then
			if state.bound and state.bound.id == id then
				apply_remote_binding(id, state.bound.cwd, state.bound.generation, {
					persist = false,
					defer_missing = not state.startup_done,
				})
			end
		end
	end

	local function on_startup_ready()
		state.startup_done = true
		if state.pending_flag_id then
			local id = state.pending_flag_id
			local cwd, persist = state.pending_flag_cwd, state.pending_flag_persist
			if ensure_declare().get(id) then
				settle_flag()
				apply_remote_binding(id, cwd, nil, { persist = persist })
			else
				state.pending_flag_id = nil
				state.pending_flag_cwd = nil
				state.pending_flag_persist = false
				clear_binding()
				set_env_error(("Environment %q is not declared."):format(id))
			end
			return
		end
		if state.bound and state.bound.missing and not state.bound.notified_missing then
			state.bound.notified_missing = true
			notify(
				("This session is bound to %s, which is no longer configured. Target-aware tools will refuse to run until it is restored."):format(
					state.bound.id
				),
				"warning"
			)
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
			if status == "idle" and h and state.open_target == h and state.open_active then
				status = "connecting"
			end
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
		if state.has_turn or session_has_messages(info) then
			return nil, "Cannot switch execution environment after the first turn."
		end
		local origin = session_origin()
		if origin ~= nil and not origin_allows_binding(origin) then
			return nil, ("Cannot bind environment in a %s session."):format(origin)
		end
		if id == "local" then
			settle_flag()
			clear_binding()
			persist_binding(nil)
			return true
		end
		local declare = ensure_declare()
		local decl = declare.get(id)
		if not decl then
			return nil, ("Unknown environment: %s"):format(tostring(id))
		end
		local ws_dirs = mare.workspace and mare.workspace.dirs and mare.workspace.dirs() or {}
		if #ws_dirs > 1 then
			return nil, T("extra directories are local; not available on {env}", { env = id })
		end
		if cwd ~= nil and not declare.is_abs_posix(cwd) then
			return nil, ("cwd must be an absolute POSIX path: %s"):format(tostring(cwd))
		end
		settle_flag()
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
		on_decl_changed = on_decl_changed,
		on_startup_ready = on_startup_ready,
		current = current,
		list = list,
		use = use,
		reconnect = reconnect,
		handle_key = handle_key,
	}
end
