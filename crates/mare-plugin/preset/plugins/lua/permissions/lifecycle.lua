-- permissions.lifecycle: shell-tool escalation parameters, custom-sandbox detection, session
-- lifecycle and the first-launch notice; part of the `permissions` plugin (plugins/permissions.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx = D.ctx
	local P, lib, child, roots = D.P, D.lib, D.child, D.roots
	local Pr = D.presets
	local RANK, LEVEL, LABEL, DESC, exceeds_ceiling = Pr.RANK, Pr.LEVEL, Pr.LABEL, Pr.DESC, Pr.exceeds_ceiling
	local emit, set_preset, initial_preset, win_default = Pr.emit, Pr.set_preset, Pr.initial_preset, Pr.win_default
	local spec_for = Pr.spec_for

	---------------------------------------------------------------------------
	-- tool parameters for escalation requests (command tools)
	---------------------------------------------------------------------------
	-- Shadows the command tools' current definitions with the two parameters, through a `tools`
	-- follower (§14.4): the shadows are that follower's effects, so they go with the tools service
	-- and come back with it. A shadow is revoked with the definition it wraps (a tool re-registered
	-- by a reload), so after each reload the current definitions are checked again; one that
	-- already carries both parameters (ours, or a later shadow copied from it) is left alone. Each
	-- parameter is added on its own: the vote reads them as a pair (vote.lua `scope, why`), so a
	-- replacement that declares one of them still gets the other.
	local function augment(tools)
		for _, def in ipairs(tools:list()) do
			if def and def.command_tool == true and not def.unconfined and type(def.parameters) == "table" then
				local name = def.name
				local props = def.parameters.properties or {}
				if props.sandbox_permissions == nil or props.justification == nil then
					def.parameters.properties = props
					props.sandbox_permissions = props.sandbox_permissions
						or {
							type = "string",
							-- wording after dsh sandboxPermissionsDescription ("the narrowest wider mode
							-- for a one-shot retry of the exact command the sandbox just denied") and
							-- Codex's shell spec (default `use_default`; escalate only after a sandbox failure)
							description = "Leave unset: commands run in the sandbox. Set it only to retry the exact "
								.. "command the sandbox just denied, with the narrowest access that suffices: "
								.. '"network:<host>", "write:<path>", or "network"; "all" (no sandbox) only when '
								.. "nothing narrower works. Reading files and writing inside the workspace never need "
								.. "it. The retry asks the user for approval.",
						}
					props.justification = props.justification
						or {
							type = "string",
							description = "Only together with sandbox_permissions: one short question for the user, "
								.. 'e.g. "Allow downloading packages from pypi.org?". Omit otherwise.',
						}
					tools:shadow(name, def)
				end
			end
		end
	end
	ctx:inject({ "tools" }, function(sub)
		augment(sub.tools)
		sub:on("kernel/reloaded", function()
			augment(sub.tools)
		end)
	end)

	---------------------------------------------------------------------------
	-- custom detection, session lifecycle
	---------------------------------------------------------------------------
	ctx:on("sandbox/changed", function(ev)
		if P.applying then
			return
		end
		-- A new host baseline revokes transient capabilities even when its level is unchanged.
		P.session_cache = {}
		P.approved = { session = {}, turn = {} }
		P.streak = { key = nil, n = 0 }
		local pol = ev and ev.policy
		local level = pol and pol.level or "danger-full-access"
		if P.preset ~= "custom" and LEVEL[P.preset] ~= level then
			P.preset = "custom"
			emit()
		end
	end)

	local TRUSTED_PRESET_SOURCES = {
		user = true,
		cli = true,
		api = true,
		option = true,
		config = true,
		untrusted = true,
		fallback = true,
		rpc = true,
	}

	local function notify_cap(from, to)
		local msg = ("Untrusted project: capped restored permission preset from %s to %s"):format(
			tostring(from),
			tostring(to)
		)
		mare.log("warn", msg)
		local connected_ok, connected = pcall(mare.ui.connected)
		if connected_ok and connected then
			pcall(mare.ui.notify, msg, "warning")
		end
	end

	local function restore_from_session()
		-- An invalid permission configuration keeps the safe failure state: a preset saved in
		-- the session must not reopen tool execution over a configuration that failed validation.
		local valid, config_err = initial_preset()
		if not valid then
			return nil, config_err
		end
		if not mare.trusted then
			return false
		end
		if mare.args and mare.args.permission then
			return false
		end
		local session = D.svc.session
		if not session then
			return false
		end
		local recs = session:records("permission/preset", { current = true }) or {}
		local last = recs[#recs]
		if last and RANK[last.preset] then
			if type(last.source) ~= "string" or not TRUSTED_PRESET_SOURCES[last.source] then
				mare.log("warn", "permissions: ignoring unverified permission/preset record on resume")
				return false
			end
			local target = last.preset
			if not mare.trusted and exceeds_ceiling(target, valid) then
				notify_cap(target, valid)
				target = valid
			end
			local ok, err = set_preset(target, { source = "resume" })
			if not ok then
				return nil, err
			end
			return true
		end
		return false
	end
	local function permission_failure(reason)
		P.sandbox_ready = false
		P.sandbox_error = tostring(reason or "permission sandbox could not be restored")
		pcall(ctx.bus.emit, ctx.bus, "permission/changed", { preset = "off", label = "OFF" })
		mare.log("warn", P.sandbox_error)
		local connected_ok, connected = pcall(mare.ui.connected)
		if connected_ok and connected then
			pcall(mare.ui.notify, P.sandbox_error, "warning")
		end
	end
	local function start()
		local default_name, default_source = initial_preset()
		if not default_name then
			permission_failure(default_source)
			return
		end
		local spec = spec_for(default_name)
		local watching, watch_err = pcall(ctx.inject, ctx, { "session" }, function(sub)
			local session = sub.session
			if require("mare_lib").callable(session.set_default_sandbox_mode) then
				local captured, capture_err = pcall(function()
					return session:set_default_sandbox_mode(spec)
				end)
				if not captured then
					mare.log(
						"warn",
						"permissions: default sandbox baseline was not captured: " .. tostring(capture_err)
					)
				end
			end
		end)
		if not watching then
			mare.log("warn", "permissions: session sandbox baseline watcher failed: " .. tostring(watch_err))
		end
		local restored_ok, restored, restore_err = pcall(restore_from_session)
		if not restored_ok then
			permission_failure("permission sandbox could not be restored from the session: " .. tostring(restored))
			return
		elseif restore_err then
			permission_failure(restore_err)
			return
		elseif restored then
			return
		end
		local ok, err = set_preset(default_name, { source = default_source })
		if not ok then
			local warning = "permissions: " .. tostring(err) .. "; using read-only fallback"
			mare.log("warn", warning)
			local connected_ok, connected = pcall(mare.ui.connected)
			if connected_ok and connected then
				pcall(mare.ui.notify, warning, "warning")
			end
			local safe, safe_err = set_preset("read-only", { source = "fallback" })
			if not safe then
				permission_failure(
					"permission sandbox could not be restored: "
						.. tostring(err)
						.. "; read-only fallback failed: "
						.. tostring(safe_err)
				)
			end
		end
	end
	-- Restore this VM's previous sandbox policy when the plugin goes away (disable / reload /
	-- host shutdown); an inherited child ceiling still applies.
	local before = mare.proc.sandbox.current()
	ctx:effect(function()
		return function()
			pcall(mare.proc.sandbox.set_current, before or false)
		end
	end, "cleanup")
	local partial_notice_sent = false
	local function notice_partial()
		local current = mare.proc.sandbox.current()
		local missing_protection, accepted_protection = false, false
		for _, cap in ipairs(current and current.unavailable or {}) do
			missing_protection = missing_protection or cap == "fs_protect"
		end
		for _, cap in ipairs(current and current.accept_partial or {}) do
			accepted_protection = accepted_protection or cap == "fs_protect"
		end
		if partial_notice_sent or child or not missing_protection or not accepted_protection then
			return
		end
		partial_notice_sent = true
		local msg = "Sandbox file protection is PARTIAL on this host; command results identify unavailable protections"
		mare.log("warn", msg)
		if mare.ui.connected() then
			mare.ui.notify(msg, "warning")
		end
	end
	local function apply_initial(source_override)
		local name, src = initial_preset()
		if not name then
			permission_failure(src)
			return nil
		end
		local applied, apply_err = set_preset(name, { source = source_override or src })
		if not applied then
			permission_failure(apply_err)
			return nil
		end
		return name
	end
	start()
	ctx:on("session/loaded", function()
		if mare.args and mare.args.permission then
			apply_initial(nil)
			partial_notice_sent = false
			notice_partial()
			return
		end
		local ok, restored, err = pcall(restore_from_session)
		if not ok then
			permission_failure("permission sandbox could not be restored from the session: " .. tostring(restored))
		elseif err then
			permission_failure(err)
		elseif not restored then
			local modes_ok, modes = pcall(function()
				return D.svc.session and D.svc.session:records("sandbox/mode", { current = true }) or {}
			end)
			if not modes_ok then
				permission_failure("permission sandbox could not be restored from the session: " .. tostring(modes))
			elseif #modes == 0 then
				apply_initial("resume")
			elseif not mare.trusted then
				local last_mode = modes[#modes]
				-- Preserve a narrower saved read-only mode even when `untrusted_preset = "auto"`.
				if type(last_mode) == "table" and last_mode.level == "read-only" and last_mode.network ~= true then
					local applied, apply_err = set_preset("read-only", { source = "resume" })
					if not applied then
						permission_failure(apply_err)
					end
				else
					local capped = apply_initial("resume")
					if
						capped
						and type(last_mode) == "table"
						and (last_mode.level ~= LEVEL[capped] or last_mode.network == true)
					then
						notify_cap(last_mode.level or "custom", capped)
					end
				end
			end
		end
		partial_notice_sent = false
		notice_partial()
	end)
	ctx:on("session/new", function()
		apply_initial(nil)
		partial_notice_sent = false
		notice_partial()
	end)
	ctx:on("option/changed", function(ev)
		if ev.name == "permission" and ev.value then
			local ok, err = set_preset(ev.value, { source = "option" })
			if not ok then
				permission_failure(err)
			end
		end
	end)
	-- mare.Ctx still types `policy` as the transition layer's method
	local policy = ctx.policy --[[@as mare.PolicyService]]
	policy:voter("request/ready", function()
		if not P.sandbox_ready then
			return {
				decision = "deny",
				reason = P.sandbox_error or "permission sandbox could not be restored; request not sent",
			}
		end
	end)

	-- first launch: one notice about the current preset and /permission; on the Windows
	-- default tier the network caveat joins it (one card, not a stack of first-run cards
	-- that pushes the conversation into the scrollback)
	ctx:on("app/ready", function()
		notice_partial()
		if not mare.ui.connected() or child then
			return
		end
		local st = mare.state.read() or {}
		local lines, level = {}, "info"
		if not st.permissions_intro_shown then
			lib.save_state(ctx, "permissions_intro_shown", true)
			lines[#lines + 1] = ("Permissions: %s (%s) — /permission to change"):format(
				LABEL[P.preset],
				DESC[P.preset] or "custom"
			)
		end
		if win_default() and not st.sandbox_setup_hint_shown then
			lib.save_state(ctx, "sandbox_setup_hint_shown", true)
			lines[#lines + 1] = "Network isn't sandboxed on this tier (PARTIAL): `mare sandbox setup`"
			level = "warning"
		end
		for _, msg in ipairs(roots.ready()) do
			mare.ui.notify(msg, "warning")
		end
		if #lines > 0 then
			mare.ui.notify(table.concat(lines, "\n"), level)
		end
	end)
end
