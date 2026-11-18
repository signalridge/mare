-- session.lifecycle: opening a session file (load_file / load_opened), new sessions, the
-- per-session sandbox mode and model restore, then the service is provided;
-- part of the `session` plugin (plugins/session.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg, S, disabled, session = D.ctx, D.cfg, D.S, D.disabled, D.session
	local close_file, reset, changed, add = D.store.close_file, D.store.reset, D.store.changed, D.store.add
	-- Capture the host binding before plugins can replace the public Lua table field. The opaque
	-- PolicyUd snapshot bypasses Lua-table parsing when restoring the session baseline.
	local restore_sandbox_base = mare.proc.sandbox.restore_snapshot
	local restoring_model = false -- resume sets the model: not a new model record
	local warn = D.store.warn
	-- the llm provider's plumbing (spi): restoration setters and state snapshots
	local function llm_spi()
		return D.follow.llm() --[[@as mare.LlmSpi]]
	end
	-- nil alone is a legitimate success for setters; false or nil accompanied by
	-- an error is a reported failure and must not be mistaken for restoration.
	local function critical_call(fn, ...)
		local result = table.pack(fn(...))
		if result[1] == false or (result[1] == nil and result.n > 1 and result[2] ~= nil) then
			error(tostring(result[2] or "restoration refused"), 0)
		end
		return table.unpack(result, 1, result.n)
	end
	local function same_state(a, b)
		if type(a) ~= type(b) then
			return false
		end
		if type(a) ~= "table" then
			return a == b
		end
		for k, v in pairs(a) do
			if not same_state(v, b[k]) then
				return false
			end
		end
		for k in pairs(b) do
			if a[k] == nil then
				return false
			end
		end
		return true
	end
	-- Restoring a session's settings (or falling back to the defaults) changes the model and the
	-- effort. Work done for a peer needs those operations' authorization, checked before the
	-- session is published so a refusal leaves everything as it was (SPEC 5.8.1 part six).
	local DENIED = {
		__name = "mare.Error",
		__tostring = function(e)
			return e.code .. ": " .. e.message
		end,
	}
	function D.authorize_settings()
		if not D.follow.llm() then
			return
		end
		for _, operation in ipairs({ "set_model", "set_effort" }) do
			if not mare.contracts.permitted("llm", operation) then
				error(
					setmetatable({
						code = "denied",
						message = ("restoring session settings needs llm.%s, not allowed for the connection this runs for"):format(
							operation
						),
					}, DENIED),
					0
				)
			end
		end
	end
	-- A setter error is recoverable only when the setter left its own observable state unchanged.
	-- Its checked events happen after mutation, so a listener error must retain the poison barrier.
	-- A refused authorization is never recoverable: no fallback may run in its place.
	local function recoverable_llm_call(fn, ...)
		local spi = llm_spi()
		local before = spi:restore_snapshot()
		local result = table.pack(pcall(fn, ...))
		local failure
		if not result[1] and type(result[2]) == "table" and result[2].code == "denied" then
			error(result[2], 0)
		end
		if not result[1] then
			failure = result[2] or "setter failed"
		elseif result[2] == false then
			failure = result[3] or "restoration refused"
		elseif result[2] == nil and result.n > 2 and result[3] ~= nil then
			failure = result[3]
		else
			return true, table.unpack(result, 2, result.n)
		end
		if not same_state(before, spi:restore_snapshot()) then
			error(tostring(failure), 0)
		end
		return false, failure
	end
	local function restore_default_model()
		local restored, model = recoverable_llm_call(D.follow.llm().reset_session_model, D.follow.llm())
		if not restored then
			warn("default model not restored: " .. tostring(model))
			return false
		end
		if not model then
			warn("no available default model; configure one before the next turn")
			return false
		end
		return true
	end
	local function restore_default_effort(note)
		local restored, err = recoverable_llm_call(D.follow.llm().reset_session_effort, D.follow.llm())
		if restored then
			warn(note)
		else
			warn(note .. "; default effort not restored: " .. tostring(err))
		end
	end
	-- Sandbox level per session (SPEC §5.9): a switch is written to the session log, applies
	-- from the next call and comes back on resume; a session without one uses the policy that
	-- was current before any session switched (the permissions plugin's default).
	local sandbox_base -- false = unconfined; nil = not captured yet
	local sandbox_base_snapshot
	local function capture_sandbox_base()
		if sandbox_base ~= nil then
			return
		end
		local policy, snapshot, omitted = mare.proc.sandbox.snapshot_current()
		sandbox_base = policy or false
		sandbox_base_snapshot = snapshot or false
		for _, path in ipairs(omitted) do
			warn("sandbox additional writable directory no longer exists: " .. path)
		end
	end
	local function sandbox_apply(mode)
		capture_sandbox_base()
		local target = mode or sandbox_base or nil
		local omitted = {}
		if mode and type(mode) == "table" then
			target = {}
			for k, v in pairs(mode) do
				target[k] = v
			end
			for _, key in ipairs({ "writable", "write" }) do
				if type(mode[key]) == "table" then
					local roots = {}
					for _, path in ipairs(mode[key]) do
						if type(path) == "string" and mare.proc.sandbox.root_missing(path) then
							omitted[#omitted + 1] = path
						else
							roots[#roots + 1] = path
						end
					end
					target[key] = roots
				end
			end
		end
		local before_generation = mare.proc.sandbox.generation()
		local before_policy = mare.proc.sandbox.current()
		local ok, pol = pcall(critical_call, mare.proc.sandbox.set_current, target)
		local emit_changed = true
		if not ok then
			local failure = pol
			if
				mare.proc.sandbox.generation() ~= before_generation
				or not same_state(before_policy, mare.proc.sandbox.current())
			then
				error("sandbox mode restore failed after changing policy: " .. tostring(failure), 0)
			end
			local fallback_generation = mare.proc.sandbox.generation()
			local fallback_policy = mare.proc.sandbox.current()
			local restored, fallback = pcall(critical_call, mare.proc.sandbox.set_current, sandbox_base or nil)
			if not restored then
				local current = mare.proc.sandbox.current()
				if
					mare.proc.sandbox.generation() ~= fallback_generation
					or not same_state(fallback_policy, current)
				then
					error("sandbox default policy restore failed after changing policy: " .. tostring(fallback), 0)
				end
				local host_generation = mare.proc.sandbox.generation()
				local host_policy = mare.proc.sandbox.current()
				local host_restored, host_fallback, omitted_default, host_snapshot =
					pcall(restore_sandbox_base, sandbox_base_snapshot or false)
				if not host_restored then
					local after = mare.proc.sandbox.current()
					if mare.proc.sandbox.generation() ~= host_generation or not same_state(host_policy, after) then
						error(
							"host sandbox default restore failed after changing policy: " .. tostring(host_fallback),
							0
						)
					end
					if
						not same_state(after, sandbox_base or nil)
						or tostring(host_fallback):find("SANDBOX_INVALID_ROOT", 1, true)
					then
						error(
							"sandbox default policy cannot be confirmed after both restore paths failed: "
								.. tostring(host_fallback),
							0
						)
					end
					pol = after
					emit_changed = false
					warn(
						"session sandbox mode not restored: "
							.. tostring(failure)
							.. "; Lua and host setters failed before mutation; retained the known default policy: "
							.. tostring(host_fallback)
					)
				else
					pol = host_fallback
					sandbox_base = host_fallback or false
					sandbox_base_snapshot = host_snapshot or false
					warn(
						"session sandbox mode not restored: "
							.. tostring(failure)
							.. "; restored the default policy through the captured host PolicyUd snapshot after Lua fallback failed: "
							.. tostring(fallback)
					)
					for _, path in ipairs(omitted_default or {}) do
						warn("sandbox additional writable directory no longer exists: " .. path)
					end
				end
			else
				pol = fallback
				warn("session sandbox mode not restored: " .. tostring(failure) .. "; using the default policy")
			end
		end
		for _, path in ipairs(omitted) do
			if not mare.proc.sandbox.root_missing(path) then
				error("sandbox additional writable directory changed during restoration: " .. path, 0)
			end
			warn("sandbox additional writable directory no longer exists: " .. path)
		end
		if emit_changed then
			ctx.bus:emit("sandbox/changed", { policy = pol })
		end
		return pol
	end

	local load_opened -- the rest of load_file, once the open was tried
	function D.prepare_settings(leaf, history_mod, snapshot)
		local target = snapshot or S
		local hist = history_mod or D.history
		local settings = hist.settings_for(leaf)
		if target.restore_cwd ~= false then
			local cwd = settings.cwd or target.resume_cwd or mare.cwd
			local st = mare.fs.stat(cwd)
			if not (st and st.kind == "dir") then
				settings.cwd_warning = "the selected shell directory no longer exists: " .. tostring(cwd)
				cwd = target.resume_cwd or mare.cwd
			end
			settings.shell_cwd = cwd
		end
		return settings
	end
	function D.restore_settings(leaf, settings)
		settings = settings or D.prepare_settings(leaf)
		if settings.cwd_warning then
			warn(settings.cwd_warning)
		end
		S.shell_cwd = settings.shell_cwd
		S.sandbox_mode = settings.sandbox
		if settings.sandbox or sandbox_base ~= nil then
			sandbox_apply(settings.sandbox)
		end
		if D.follow.llm() then
			local rec = settings.model
			local src = mare.config_sources and (mare.config_sources() or {}).model
			local requested = src and src.layer == "cli" and mare.config.model or nil
			local source_model = rec and rec.model or nil
			if not source_model and requested then
				-- An explicit model record on this path is authoritative. With none,
				-- the last assistant's current-format metadata identifies the source.
				local path = D.history.path_to(leaf)
				for i = #path, 1, -1 do
					local message = path[i].type == "message" and path[i].message
					if message and message.role == "assistant" and message.model and message.provider then
						source_model = message.provider .. "/" .. message.model
						break
					end
				end
			end
			local msgs = ctx.agent:messages()
			if requested and not source_model and #msgs > 0 then
				ctx.bus:emit_checked("llm/model-changing", { model = D.follow.llm():current(), source_unknown = true })
			end
			if not requested or rec or source_model then
				restoring_model = true
				local restoring <close> = setmetatable({}, {
					__close = function()
						restoring_model = false
					end,
				})
				local restored_default_model = false
				if not rec then
					if not requested then
						restored_default_model = restore_default_model()
					end
					if not restored_default_model then
						restore_default_effort("branch has no effort record")
					end
				end
				if source_model then
					local restored, err = recoverable_llm_call(
						llm_spi().select_model,
						llm_spi(),
						source_model,
						{ save = false, checked = true, restoring = true }
					)
					if not restored then
						warn("session model not restored: " .. tostring(err))
						if requested then
							ctx.bus:emit_checked(
								"llm/model-changing",
								{ model = D.follow.llm():current(), source_unknown = true }
							)
						end
						restored_default_model = restore_default_model()
					end
				end
				if rec and not rec.effort and not requested and not restored_default_model then
					restore_default_effort("branch has no effort record")
				end
				if rec and rec.effort then
					local restored, err = recoverable_llm_call(
						llm_spi().select_effort,
						llm_spi(),
						rec.effort,
						{ save = false, checked = true }
					)
					if not restored then
						restore_default_effort("session effort not restored: " .. tostring(err))
					end
				end
			end
			if requested then
				-- CLI/child overrides must pass the same budget gate as Lua and RPC.
				-- Failure leaves the restored model in place and blocks startup requests.
				restoring_model = false
				critical_call(llm_spi().select_model, llm_spi(), requested, { save = false, checked = true })
			end
		end
	end

	local function load_file(path, known, opts)
		local skip_policy = type(opts) == "table" and opts.skip_policy == true
		if not skip_policy then
			local before =
				ctx.policy:decide("session/before-switch", table.pack({ reason = "resume", target_path = path }))
			if not before or before.decision ~= "allow" then
				error((before and before.reason) or "session switch cancelled", 0)
			end
		end
		local lease <close> = D.store.begin_switch()
		D.store.require_idle()
		local owner = S.id
		local drained, drain_err = D.store.drain_side(nil, owner)
		if not drained then
			if mare.ui.connected() then
				ui.notify(drain_err, "warning")
			end
			error(drain_err, 0)
		end
		-- one writer per session (SPEC §3.6): take the lock first — `open` validates the file,
		-- checks its format under the lock — and only then read. A file
		-- locked elsewhere or damaged (a bad line that isn't a torn tail) is left untouched; the
		-- user chooses a read-only view or a fork.
		-- --no-session (and a child agent) persist nothing (SPEC §5.1): `open` would take the
		-- lock the file and the session would then append to it — refused
		-- before anything touches the file
		if disabled then
			error(
				mare.mode == "child" and "a child agent doesn't resume sessions"
					or "--no-session: sessions are neither resumed nor written",
				0
			)
		end
		D.store.require_idle()
		-- Keep the current writer open while reading its own session. A concurrent turn must not
		-- lose its journal or fail because this load temporarily owns its lock.
		local revision = D.store.revision()
		local reuse = S.file ~= nil and S.file:matches_path(path)
		local opened, f
		if reuse then
			lease.reuse_path = path
			opened, f = true, S.file
		else
			-- `existing`: a missing path never creates a new headerless session.
			opened, f = pcall(mare.store.open, path, { existing = true, defer_activation = true })
			if opened then
				lease.target = f
				lease.discard_target = true
			end
		end
		-- Anything failing before handing the opened handle to S.file releases it now.
		local res = table.pack(pcall(load_opened, path, known, opened, f, revision, reuse, lease))
		if not res[1] then
			error(res[2], 0)
		end
		return table.unpack(res, 2, res.n)
	end
	local load_helpers = require("session.load_helpers")
	load_opened = function(path, known, opened, f, revision, reuse, lease)
		local fork_it, readonly, lenient = false, false, false
		if not opened then
			fork_it, readonly, lenient = load_helpers.resolve_unopened_mode(D, path, known, f)
		end
		local tail, skipped, stable = load_helpers.read_session_tail(D, path, known, opened, f, lease, fork_it, lenient)
		local active = S
		local snap = D.store.new_snapshot()
		local history = require("session.history")({ ctx = ctx, S = snap, disabled = disabled, store = D.store })
		snap.path = path
		snap.lenient = lenient or nil
		snap.partial = tail.partial
		if tail.header and tail.header.id then
			snap.id = tail.header.id
			snap.parent_session = tail.header.parent_session
			snap.created = tail.header.created
		end
		local readonly_opened, preparation_warnings
		readonly, readonly_opened, preparation_warnings =
			load_helpers.resolve_resume_cwd(cfg, tail, path, opened, f, reuse, lease, snap, readonly)
		local source_path = path
		local msgs, made_fork, precomputed_settings, usage_stale
		snap, msgs, f, path, opened, readonly, made_fork, precomputed_settings, usage_stale =
			load_helpers.hydrate_snapshot(
				D,
				ctx,
				disabled,
				snap,
				history,
				tail,
				path,
				known,
				opened,
				f,
				lease,
				fork_it,
				readonly,
				readonly_opened,
				stable
			)
		D.authorize_settings()
		D.store.publish(lease, snap, revision, msgs)
		return load_helpers.run_finish_switch(D, ctx, active, critical_call, changed, lease, {
			preparation_warnings = preparation_warnings,
			opened = opened,
			made_fork = made_fork,
			f = f,
			readonly = readonly,
			msgs = msgs,
			path = path,
			skipped = skipped,
			fork_it = fork_it,
			source_path = source_path,
			precomputed_settings = precomputed_settings,
			usage_stale = usage_stale,
		})
	end
	--- hold() -> release: bind a call to the current session; switches are refused (retry)
	--- until every hold is released
	function session.hold(_, _)
		return D.store.hold()
	end
	function session.switching(_, _)
		return D.store.switching()
	end
	function session.load(_, _, path)
		return load_file(path)
	end
	local function new_session(opts)
		local before = ctx.policy:decide("session/before-switch", table.pack({ reason = "new" }))
		if not before or before.decision ~= "allow" then
			error((before and before.reason) or "session switch cancelled", 0)
		end
		local lease <close> = D.store.begin_switch()
		D.store.require_idle()
		local expected = type(opts) == "table" and opts.expected_session or nil
		if expected then
			if
				S.id ~= expected.id
				or S.generation ~= expected.generation
				or S.path ~= expected.path
				or S.file ~= expected.file
			then
				error("active session changed before switch", 0)
			end
		end
		local owner = S.id
		local drained, drain_err = D.store.drain_side(nil, owner)
		if not drained then
			if mare.ui.connected() then
				ui.notify(drain_err, "warning")
			end
			error(drain_err, 0)
		end
		if type(opts) == "table" and opts.close_entries then
			lease.close_entries = opts.close_entries
		end
		local revision = D.store.revision()
		local snapshot = D.store.new_snapshot()
		D.store.publish(lease, snapshot, revision, {})
		return D.store.finish_switch(lease, function(attempt)
			attempt(function()
				if sandbox_base ~= nil then
					sandbox_apply(nil)
				end
			end, true)
			attempt(function()
				ctx.bus:emit("agent/messages-replaced", { messages = {} })
			end)
			attempt(function()
				changed("new")
			end)
			attempt(function()
				ctx.bus:emit("session/new", { id = S.id, path = S.planned })
			end)
		end)
	end
	function session.new(_, _)
		return new_session()
	end
	--- set_sandbox_mode(spec) -> policy | nil (unconfined): switch this session's sandbox policy
	--- (`mare.proc.sandbox.set_current` spec). Logged in the session, effective from the next
	--- call, restored on resume. Errors on an invalid spec (e.g. a bad extra root).
	function session.set_sandbox_mode(_, _, spec)
		capture_sandbox_base()
		local pol = mare.proc.sandbox.set_current(spec)
		S.sandbox_mode = pol or { level = "danger-full-access" }
		add({
			type = "custom",
			kind = "sandbox/mode",
			data = S.sandbox_mode,
			provenance = "session-host",
			at = S.leaf or false,
			timestamp = mare.task.now(),
		}, S.file ~= nil)
		ctx.bus:emit("sandbox/changed", { policy = pol })
		return pol
	end
	-- Optional internal hook for the permissions plugin: set the host's configured baseline before
	-- applying its initial preset, even when the session service was loaded first with no policy.
	function session.set_default_sandbox_mode(_, _, spec)
		local policy, snapshot, omitted = mare.proc.sandbox.snapshot_policy(spec)
		sandbox_base = policy or false
		sandbox_base_snapshot = snapshot or false
		for _, path in ipairs(omitted) do
			warn("sandbox additional writable directory no longer exists: " .. path)
		end
		return true
	end
	ctx:on("llm/model-changed", function(ev)
		if ev.model and not restoring_model and not ev.scoped_only then
			local effort = ev.global_effort
			if effort == nil and ev.scope == nil then
				effort = ev.effort
			end
			local ok, err =
				add({ type = "model", model = ev.model.ref, effort = effort, at = S.leaf or false }, S.file ~= nil)
			if not ok then
				-- not fatal (the next resume picks the default model), but never silent
				mare.log("warn", "model switch not recorded in the session: " .. tostring(err))
			end
		end
	end)

	return { load_file = load_file, new_session = new_session, reset = reset }
end
