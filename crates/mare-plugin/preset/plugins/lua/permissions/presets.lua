-- permissions.presets: the preset tables (built-ins < `presets` option), presets → sandbox specs
-- and switching presets; part of the `permissions` plugin (plugins/permissions.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local P, lib, child = D.P, D.lib, D.child
	local record, existing_dirs = D.record, D.existing_dirs
	local sandbox = mare.proc.sandbox
	local sandbox_current = sandbox.current
	local snapshot_current = sandbox.snapshot_current
	local snapshot_policy = sandbox.snapshot_policy
	local restore_snapshot = sandbox.restore_snapshot
	local host_set_current = sandbox.set_current

	local RANK = { ["read-only"] = 1, auto = 2, ["full-access"] = 3 }
	local LEVEL = { ["read-only"] = "read-only", auto = "workspace-write", ["full-access"] = "danger-full-access" }
	local PRESETS = { "read-only", "auto", "full-access" }
	local LABEL = { ["read-only"] = "READ", auto = "AUTO", ["full-access"] = "FULL", custom = "CUSTOM" }
	local DESC = {
		["read-only"] = "read anywhere; writing files or going online needs your approval",
		auto = "write in this workspace and temp dirs; asks only when leaving the sandbox",
		["full-access"] = "no sandbox, never asks",
	}

	local function copy_table(t)
		local out = {}
		for k, v in pairs(t) do
			out[k] = v
		end
		return out
	end

	local function same_value(a, b)
		if type(a) ~= type(b) then
			return false
		end
		if type(a) ~= "table" then
			return a == b
		end
		for k, v in pairs(a) do
			if not same_value(v, b[k]) then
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
	local function same_policy(a, b)
		if a == false then
			a = nil
		end
		if b == false then
			b = nil
		end
		return same_value(a, b)
	end

	-- preset tables: built-ins < `presets` option
	local LEVEL_RANK = { ["read-only"] = 1, ["workspace-write"] = 2, ["danger-full-access"] = 3 }
	local APPROVAL_RANK = { ["read-only"] = 1, auto = 2, ["full-access"] = 3 }
	local RANK, LEVEL, LABEL, DESC, PRESETS, LIKE, EXTRA =
		copy_table(RANK), copy_table(LEVEL), copy_table(LABEL), copy_table(DESC), copy_table(PRESETS), {}, {}
	local configured = cfg.presets or {}
	-- Resolve from the original configuration, not the partially built tables: pairs() order
	-- must not change the approval behavior of a chain of custom presets.
	local function resolve_like(name, def)
		local next_name = def.like
		if next_name == nil then
			return APPROVAL_RANK[name] and name or "auto"
		end
		local seen = { [name] = true }
		while true do
			if type(next_name) ~= "string" or seen[next_name] and not APPROVAL_RANK[next_name] then
				mare.log("warn", "permissions: invalid or cyclic preset like for " .. tostring(name))
				return "read-only"
			end
			if APPROVAL_RANK[next_name] then
				return next_name
			end
			seen[next_name] = true
			local next_def = configured[next_name]
			if type(next_def) ~= "table" then
				mare.log("warn", "permissions: unknown preset like for " .. tostring(name))
				return "read-only"
			end
			if next_def.like == nil then
				return "auto"
			end
			next_name = next_def.like
		end
	end
	for _, name in ipairs(PRESETS) do
		LIKE[name] = name
	end
	-- Apply built-in sandbox overrides first so a custom preset's default level is deterministic.
	for name, def in pairs(configured) do
		if APPROVAL_RANK[name] and type(def) == "table" and def.level then
			LEVEL[name] = def.level
		end
	end
	for name, def in pairs(configured) do
		local like = resolve_like(name, def)
		if not RANK[name] then
			PRESETS[#PRESETS + 1] = name
		end
		LIKE[name] = like
		LEVEL[name] = def.level or LEVEL[name] or LEVEL[like]
		RANK[name] = LEVEL_RANK[LEVEL[name]] or RANK[like]
		LABEL[name] = def.label or LABEL[name] or string.upper(name)
		DESC[name] = def.desc or DESC[name] or ("like " .. like)
		EXTRA[name] = def
	end

	---------------------------------------------------------------------------
	-- presets → sandbox specs
	---------------------------------------------------------------------------
	-- Capabilities come from probing (child processes, started in the background at launch);
	-- they're looked up lazily so loading this plugin never waits for the probe. Without an
	-- explicit accept_partial option, missing fs_protect is the one default partial capability;
	-- the Windows default tier also implicitly accepts its existing network limitation.
	local CAPS
	local function caps()
		CAPS = CAPS or mare.proc.sandbox.capabilities()
		return CAPS
	end
	local function has_cap(name)
		for _, c in ipairs(caps().caps or {}) do
			if c == name then
				return true
			end
		end
		return false
	end
	local function no_net_control()
		return caps().mechanism ~= "none" and not has_cap("net_block") and not has_cap("net_proxy")
	end
	local function win_default()
		if cfg.accept_partial ~= nil then
			return false
		end
		-- Only the default Windows tier has implicit acceptance. An enhanced tier whose
		-- per-call network isolation is unavailable must require explicit acceptance.
		if mare.os == "windows" then
			return caps().mechanism == "windows-acl" and no_net_control()
		end
		-- Tests can simulate the default tier's capability set on other platforms.
		return (mare.env("MARE_SANDBOX_CAPS") or "") ~= "" and no_net_control()
	end
	local function accepted()
		if cfg.accept_partial ~= nil then
			return cfg.accept_partial
		end
		local defaults = win_default() and { "network" } or {}
		defaults[#defaults + 1] = "fs_protect"
		return defaults
	end
	local function accepts_network()
		for _, n in ipairs(accepted()) do
			if n == "network" or n == "net_block" or n == "net_proxy" then
				return true
			end
		end
		return false
	end

	--- options every sandbox spec carries (capability acceptance, listed sockets)
	local function with_common(spec)
		if type(spec) == "table" then
			spec.accept_partial = spec.accept_partial or accepted()
			spec.unix_sockets = spec.unix_sockets or cfg.unix_sockets
			spec.deny_read = spec.deny_read or cfg.deny_read
		end
		return spec
	end

	--- the sandbox spec of a preset (false = no sandbox)
	local function spec_for(preset)
		local def = EXTRA[preset] or {}
		local level = LEVEL[preset] or "workspace-write"
		if level == "danger-full-access" then
			return false
		elseif level == "read-only" then
			return with_common({
				level = "read-only",
				readable = def.readable or cfg.readable,
				deny_read = def.deny_read,
			})
		end
		local network = def.network
		if network == nil then
			network = cfg.network
		end
		return with_common({
			level = "workspace-write",
			writable = existing_dirs(def.writable or cfg.writable),
			readable = def.readable or cfg.readable,
			deny_read = def.deny_read,
			network = network,
		})
	end
	local function base_spec()
		return sandbox_current() or false
	end

	local function apply_sandbox(spec)
		local captured, previous, previous_snapshot = pcall(snapshot_current)
		if not captured then
			return false, "could not capture the current host sandbox policy: " .. tostring(previous)
		end
		local normalized, expected = pcall(function()
			return snapshot_policy(spec)
		end)
		if not normalized then
			return false, tostring(expected)
		end
		P.applying = true
		local result = table.pack(pcall(function()
			local session = D.svc.session
			if session and session.set_sandbox_mode then
				return session:set_sandbox_mode(spec)
			else
				return host_set_current(spec)
			end
		end))
		P.applying = false
		local failure
		if not result[1] then
			failure = tostring(result[2])
		elseif result[2] == false or (result[2] == nil and result.n > 2 and result[3] ~= nil) then
			failure = tostring(result[3] or "session sandbox setter refused the policy")
		elseif not same_policy(sandbox_current(), expected) then
			failure = "session sandbox setter returned without applying the requested policy"
		else
			return true
		end

		-- A replacement session provider can expose the required setter but fail to apply its
		-- contract. Restore the last verified host policy before refusing future requests.
		local restored, restored_policy = pcall(restore_snapshot, previous_snapshot or false)
		if not restored then
			return false, failure .. "; previous host sandbox restore failed: " .. tostring(restored_policy)
		end
		if not same_policy(sandbox_current(), restored_policy) then
			return false, failure .. "; previous host sandbox policy could not be confirmed"
		end
		return false, failure .. "; previous host sandbox policy restored"
	end

	--- Network-specific gap: used for the read-only shell approval warning.
	local function is_network_partial()
		if not (accepts_network() and no_net_control()) then
			return false
		end
		local cur = mare.proc.sandbox.current()
		return cur ~= nil and cur.network ~= true
	end
	-- Only accepted missing capabilities are reported as partial; the default fs_protect
	-- acceptance is added to the sandbox spec when accept_partial is not explicitly configured.
	local function is_partial()
		local cur = mare.proc.sandbox.current()
		if not cur then
			return false
		end
		local accepted = {}
		for _, cap in ipairs(cur.accept_partial or {}) do
			accepted[cap] = true
		end
		for _, cap in ipairs(cur.unavailable or {}) do
			if accepted[cap] then
				return true
			end
		end
		return false
	end
	local function emit()
		local partial = is_partial()
		ctx.bus:emit("permission/changed", {
			preset = P.preset,
			label = partial and "PARTIAL" or LABEL[P.preset],
			partial = partial or nil,
		})
	end

	local function approval_rank_of(name)
		local like = LIKE[name] or name
		return APPROVAL_RANK[like] or RANK[like] or 0
	end
	local function exceeds_ceiling(name, ceiling)
		if not (name and ceiling and RANK[name] and RANK[ceiling]) then
			return false
		end
		if RANK[name] > RANK[ceiling] then
			return true
		end
		return approval_rank_of(name) > approval_rank_of(ceiling)
	end

	--- switch preset. opts: {source = "user"|"cli"|"rpc"|"resume"|"init", confirm = bool,
	--- session = the session service to apply the sandbox through (restore: the active one)}
	local function set_preset(name, opts)
		opts = opts or {}
		if name == "yolo" then
			name = "full-access"
		end
		if not RANK[name] then
			return nil, "unknown preset: " .. tostring(name) .. " (" .. table.concat(PRESETS, " | ") .. ")"
		end
		-- sub-agents inherit the parent's preset and may only be stricter
		local ceiling = child and mare.args and mare.args.permission_ceiling
		if ceiling and exceeds_ceiling(name, ceiling) then
			return nil, ("a sub-agent can't widen permissions beyond %s"):format(ceiling)
		end
		-- first switch to full access: confirm once (interactive switches only)
		if LIKE[name] == "full-access" and opts.confirm and LIKE[P.preset] ~= "full-access" then
			local st = mare.state.read() or {}
			if not st.full_access_confirmed then
				if not mare.ui.connected() then
					return nil, "full access needs a confirmation the first time"
				end
				local ok = mare.ui.confirm(
					"Full access: commands run without a sandbox and nothing asks for approval. Continue?",
					false
				)
				if not ok then
					return nil, "cancelled"
				end
				lib.save_state(ctx, "full_access_confirmed", true)
			end
		end
		local ok, err = apply_sandbox(spec_for(name))
		if not ok then
			P.sandbox_ready = false
			P.sandbox_error = "permission sandbox could not be restored: " .. tostring(err)
			pcall(ctx.bus.emit, ctx.bus, "permission/changed", { preset = "off", label = "OFF" })
			return nil, P.sandbox_error
		end
		P.sandbox_ready = true
		P.sandbox_error = nil
		local prev = P.preset
		P.preset = name
		P.session_cache = {}
		P.approved = { session = {}, turn = {} }
		P.streak = { key = nil, n = 0 }
		if opts.source ~= "resume" then
			record("preset", { preset = name, from = prev, source = opts.source })
		end
		emit()
		return name
	end

	local function validate_preset(name, label)
		if name == "yolo" then
			name = "full-access"
		end
		if type(name) ~= "string" or not RANK[name] then
			return nil, ("unknown %s: %s (%s)"):format(label, tostring(name), table.concat(PRESETS, " | "))
		end
		return name
	end

	--- the preset a new session starts with
	local function initial_preset()
		if cfg.untrusted_preset ~= nil then
			local _, uerr = validate_preset(cfg.untrusted_preset, "untrusted_preset")
			if uerr then
				return nil, uerr
			end
		end
		if cfg.preset ~= nil then
			local _, perr = validate_preset(cfg.preset, "preset")
			if perr then
				return nil, perr
			end
		end
		local explicit = mare.args and mare.args.permission
		if explicit ~= nil then
			local norm, err = validate_preset(explicit, "preset")
			if not norm then
				return nil, err
			end
			return norm, "cli"
		end
		if not mare.trusted then
			local norm = validate_preset(cfg.untrusted_preset or "read-only", "untrusted_preset")
			return norm, "untrusted"
		end
		local o = mare.config and mare.config.permission
		if o ~= nil then
			local norm, err = validate_preset(o, "preset")
			if not norm then
				return nil, err
			end
			return norm, "option"
		end
		local norm = validate_preset(cfg.preset or "auto", "preset")
		return norm, "config"
	end

	return {
		RANK = RANK,
		LEVEL = LEVEL,
		LABEL = LABEL,
		DESC = DESC,
		PRESETS = PRESETS,
		LIKE = LIKE,
		win_default = win_default,
		with_common = with_common,
		spec_for = spec_for,
		base_spec = base_spec,
		is_partial = is_partial,
		is_network_partial = is_network_partial,
		emit = emit,
		set_preset = set_preset,
		initial_preset = initial_preset,
		exceeds_ceiling = exceeds_ceiling,
	}
end
