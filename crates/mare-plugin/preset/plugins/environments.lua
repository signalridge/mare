-- environments: declared remote execution environments, session binding, background open,
-- model context section, `/env`, and status segment.
--
-- Declarations and default selection come strictly from user config (never project config) or
-- trusted plugins via `ctx.environments:declare(id, decl)`.
-- Local-machine tools are hidden in bound sessions; target-aware tools run on the bound target
-- through `tctx.target`.

return {
	name = "environments",
	provide = { "environments" },
	inject = { "bus", "task", "policy", "kernel" },
	flags = {
		env = {
			type = "string",
			description = "Bind the new session to a declared remote environment.",
		},
		["env-cwd"] = {
			type = "string",
			description = "Override the bound environment's starting directory (requires --env).",
		},
	},
	config_schema = {
		default = {
			type = "string",
			desc = "Environment id used for new TUI and headless sessions without --env.",
		},
		connect_timeout_ms = {
			type = "integer",
			min = 1,
			default = 30000,
			desc = "Handshake deadline in milliseconds for opening remote environments.",
		},
		list = {
			type = "map",
			default = {},
			desc = "Declared remote environments by id (ssh, docker or command).",
		},
		bound = {
			type = "object",
			desc = "Internal: binding inherited by a subagent from its parent session.",
			fields = {
				id = { type = "string" },
				cwd = { type = "string" },
				generation = { type = "string" },
			},
		},
	},
	apply = function(ctx, cfg)
		local lib = require("mare_lib")
		local kernel = ctx.kernel
		local function reload_generation()
			return kernel and kernel.reload_generation and kernel:reload_generation() or 0
		end
		local CARRY = "environments.carry"
		local carried = mare.g[CARRY]
		mare.g[CARRY] = nil
		if type(carried) ~= "table" or carried.generation ~= reload_generation() then
			carried = nil
		end
		local has_flag = mare.flags ~= nil and (mare.flags.get("env") ~= nil or mare.flags.get("env-cwd") ~= nil)
		---@type { id: string, cwd: string, generation: string, missing?: boolean, changed?: boolean, target?: mare.Target, kind?: string, bin?: string }?
		local initial_bound = nil
		local state = {
			ctx = ctx,
			cfg = cfg,
			svc = lib.followers(ctx, { "session", "tools", "context", "commands", "ui" }),
			decls = nil, -- populated lazily by environments.declare
			plugin_decls = {}, -- id -> decl from ctx.environments:declare
			handles = {}, -- "id:generation" -> mare.Target
			---@type { id: string, cwd: string, generation: string, missing?: boolean, changed?: boolean, notified_missing?: boolean, target?: mare.Target, kind?: string, bin?: string }?
			bound = initial_bound,
			has_turn = false,
			-- Single startup-flag rule: open until settled by (a) startup binding matching the flag,
			-- (b) a later user /resume, switch, or fork, or (c) /env use <id|local>.
			-- Carried across /reload and /reload config so refusals and settled local resumes persist.
			flag_open = carried and (carried.flag_open == true) or (not carried and has_flag) or false,
			env_error = carried and carried.env_error or nil,
			session_started = carried and (carried.session_started == true) or false,
			carried_session_id = carried and carried.carried_session_id or nil,
			last_session_id = carried and carried.carried_session_id or nil,
			startup_done = (mare.app and mare.app.ready and mare.app.ready()) == true,
			pending_flag_id = carried and carried.pending_flag_id or nil,
			pending_flag_cwd = carried and carried.pending_flag_cwd or nil,
			pending_flag_persist = carried and carried.pending_flag_persist or false,
			reported_errors = {}, -- "id:generation:epoch:msg" -> true
			config_loaded = false,
			warnings = {},
			snap = { status = "local" },
			---@type mare.Token?
			open_cancel = nil,
			open_active = false,
			open_waiters = {},
			status_disposers = {},
		}

		local declare_mod, binding_mod, context_mod, commands_mod
		local function ensure_declare()
			if not declare_mod then
				declare_mod = require("environments.declare")(state)
			end
			return declare_mod
		end
		local function ensure_binding()
			if not binding_mod then
				binding_mod = require("environments.binding")(state, ensure_declare)
			end
			return binding_mod
		end
		local function ensure_context()
			if not context_mod then
				context_mod = require("environments.context")(state, ensure_declare, ensure_binding)
			end
			return context_mod
		end
		local function ensure_commands()
			if not commands_mod then
				commands_mod = require("environments.commands")(state, ensure_declare, ensure_binding, ensure_context)
			end
			return commands_mod
		end
		state.ensure_context = ensure_context
		state.ensure_binding = ensure_binding
		state.ensure_declare = ensure_declare

		local function has_any_env_config()
			if type(cfg.list) == "table" and next(cfg.list) ~= nil then
				return true
			end
			if type(cfg.default) == "string" and cfg.default ~= "" then
				return true
			end
			if type(cfg.bound) == "table" and type(cfg.bound.id) == "string" then
				return true
			end
			if mare.flags and (mare.flags.get("env") ~= nil or mare.flags.get("env-cwd") ~= nil) then
				return true
			end
			if next(state.plugin_decls) ~= nil then
				return true
			end
			local sources = mare.config_sources and mare.config_sources()
			if type(sources) == "table" then
				for k, src in pairs(sources) do
					if
						(k == "plugins.environments" or k:sub(1, 21) == "plugins.environments.")
						and type(src) == "table"
						and src.layer == "project"
					then
						return true
					end
				end
			end
			return false
		end

		local function has_binding_records()
			local session = state.svc.session
			if not (session and session.list_records) then
				return false
			end
			local ok, page =
				pcall(session.list_records, session, "environments/binding", { branch = "current", limit = 1 })
			return ok and type(page) == "table" and type(page.data) == "table" and #page.data > 0
		end

		-- Release caller-owned target handles/status listeners and carry flag state across reload.
		ctx:effect(function()
			return function()
				mare.g[CARRY] = {
					generation = reload_generation(),
					flag_open = state.flag_open,
					env_error = state.env_error,
					session_started = state.session_started,
					carried_session_id = state.last_session_id,
					pending_flag_id = state.pending_flag_id,
					pending_flag_cwd = state.pending_flag_cwd,
					pending_flag_persist = state.pending_flag_persist,
				}
				local open_cancel = state.open_cancel
				if open_cancel then
					pcall(open_cancel.cancel, open_cancel)
					state.open_cancel = nil
				end
				for _, dispose in pairs(state.status_disposers) do
					pcall(dispose)
				end
				state.status_disposers = {}
				for k, target in pairs(state.handles) do
					pcall(target.close, target)
					state.handles[k] = nil
				end
				if mare.config_set_warnings then
					mare.config_set_warnings("environments", nil)
				end
			end
		end, "environments handles")

		-- Service implementation (`ctx.environments`).
		local service = {}

		function service.declare(_, caller, id, decl)
			local remove = ensure_declare().register_plugin(id, decl, caller)
			return lib.owned(caller, remove, "environment " .. tostring(id))
		end

		function service.list(_, _)
			if not has_any_env_config() and not state.bound then
				return mare.json.array()
			end
			return ensure_binding().list()
		end

		function service.current(_, _)
			if not state.bound then
				return {
					env_id = "local",
					cwd = mare.cwd,
					fingerprint = "local",
					target = mare.target.localhost(),
					kind = "local",
					status = "ready",
				}
			end
			return ensure_binding().current()
		end

		function service.use(_, _, id, cwd)
			return ensure_binding().use(id, cwd)
		end

		function service.resolve(_, _, id, cancel)
			if (id == nil or id == "local") and not state.bound then
				return mare.target.localhost()
			end
			if id == "local" then
				return mare.target.localhost()
			end
			return ensure_context().resolve(id, cancel)
		end

		function service.child_binding(_, _)
			local b = state.bound
			if not b or type(b.id) ~= "string" or b.id == "" or b.id == "local" then
				return nil
			end
			return { env_id = b.id, cwd = b.cwd, fingerprint = b.generation }
		end

		function service.snapshot(_, _)
			if not state.bound then
				if state.env_error then
					return { status = "error", error = state.env_error, error_code = "ENV_REFUSED" }
				end
				return { status = "local" }
			end
			return ensure_context().snapshot()
		end

		lib.service(ctx, "environments", service)

		local function maybe_init_binding(reason, ev)
			if
				not state.bound
				and not state.flag_open
				and state.env_error == nil
				and not has_any_env_config()
				and not has_binding_records()
			then
				return
			end
			ensure_binding().on_event(reason, ev)
		end

		-- Session lifecycle events.
		ctx:on("session/loaded", function(ev)
			maybe_init_binding("loaded", ev)
		end)
		ctx:on("session/started", function(ev)
			maybe_init_binding("started", ev)
		end)
		ctx:on("session/new", function(ev)
			maybe_init_binding("new", ev)
		end)
		ctx:on("session/changed", function(ev)
			local reason = type(ev) == "table" and ev.reason or nil
			if reason == "new" or reason == "fork" or reason == "resume" then
				maybe_init_binding(reason, ev)
			end
		end)
		ctx:on("turn/started", function()
			state.has_turn = true
		end)

		-- Safety net: refuse every prompt while a requested --env / --env-cwd flag is unsatisfied.
		ctx.policy:voter("request/ready", function()
			if state.env_error then
				return { decision = "deny", reason = state.env_error }
			end
			if state.flag_open then
				local want = mare.flags and mare.flags.get("env") or nil
				local cwd_flag = mare.flags and mare.flags.get("env-cwd") or nil
				if want == nil and cwd_flag ~= nil then
					return { decision = "deny", reason = "--env-cwd requires --env" }
				end
				local cur_id = state.bound and state.bound.id or "local"
				if want == "local" then
					if cur_id ~= "local" then
						return {
							decision = "deny",
							reason = ("Session is bound to %s, not local (--env local)."):format(cur_id),
						}
					end
				elseif want ~= nil and cur_id ~= want then
					return {
						decision = "deny",
						reason = ("Session is not bound to --env %s (start without --env, or /new)."):format(want),
					}
				elseif want ~= nil and state.bound and state.bound.missing then
					return {
						decision = "deny",
						reason = ("Environment %q is not declared."):format(want),
					}
				end
			end
			return { decision = "allow" }
		end)

		-- Re-evaluate binding immediately on plugin apply (handles `/reload`, child VMs, and
		-- sessions that are already loaded before this plugin finishes starting).
		ctx:inject({ "session" }, function()
			if
				state.cfg.bound
				or state.flag_open
				or state.env_error ~= nil
				or has_any_env_config()
				or has_binding_records()
			then
				ensure_binding().init()
			end
		end)

		-- Finalize any deferred plugin-declared environment check once startup completes.
		ctx:on_ready(function()
			ensure_binding().on_startup_ready()
		end)

		-- Context section (order 10000, runtime = true): hidden when unbound (local).
		lib.prompt_section(ctx, {
			name = "environments",
			runtime = true,
			order = 10000,
			interpolate = false,
			text = function()
				if not state.bound then
					return nil
				end
				return ensure_context().section_text()
			end,
		})

		-- `/env` command, registered while the optional `commands` service is up.
		ctx:inject({ "commands" }, function(sub)
			sub.commands:register("env", {
				acp_args = false,
				args = "[list|status|use <id> [cwd]|reconnect]",
				auto_execute = true,
				description = "Show or switch the remote execution environment",
				run = function(args)
					return ensure_commands().run(args)
				end,
			})
		end)

		-- Status bar segment: hidden when unbound (local); refresh immediately on binding/status changes.
		ctx:inject({ "ui" }, function(sub)
			sub.ui:status("environments", {
				align = "right",
				order = 50,
				render = function()
					local b = state.bound
					if not b then
						return nil
					end
					local status = state.snap and state.snap.status or "idle"
					local hl = (status == "ready" and not b.missing and not b.changed) and "MareMuted" or "MareWarning"
					return ui.Line({ ui.Span(b.id):hl(hl) })
				end,
			})
			local function refresh_status()
				pcall(sub.ui.invalidate, sub.ui, "environments")
			end
			sub:on("environments/bound", refresh_status)
			sub:on("environments/changed", refresh_status)
		end)
	end,
}
