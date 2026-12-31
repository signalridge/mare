-- subagent: model-callable subagent delegation/control tools and the `subagent` service.
-- Calls the host's shared AgentRegistry via `mare.subagent.*`, returns `subagent_id`,
-- and delivers completion notices to the parent agent via `ctx.agent:notify`.

local EFFORT_ENUM = { "off", "minimal", "low", "medium", "high", "xhigh", "max" }
local READ_ONLY_SANDBOX_NOTE =
	"You run in a non-interactive read-only sandbox (no file writes, temp directories, or network; operations requiring approval are denied automatically). Do not retry denied write or escalation calls—report the limitation instead."
local VALID_EFFORTS = {}
for _, e in ipairs(EFFORT_ENUM) do
	VALID_EFFORTS[e] = true
end

local CHAT_MODEL_TYPES = {
	chat = true,
	llm = true,
	vlm = true,
	reasoning = true,
	vision = true,
	completions = true,
}

local NON_CHAT_ID_PATTERNS = {
	"text%-embedding",
	"%-embed%-",
	"^embed%-",
	"%-embed$",
	"nomic%-embed",
	"mxbai%-embed",
	"embedding",
	"^bge%-",
	"^e5%-",
	"^tts%-",
	"whisper",
	"dall%-e",
	"moderation",
	"rerank",
	"sora%-",
}

local function is_chat_capable_subagent_model(descriptor, raw)
	if type(descriptor) ~= "table" or type(descriptor.ref) ~= "string" then
		return false
	end
	if descriptor.provider == "faux" then
		return false
	end
	if type(raw) == "table" then
		local mt = raw.model_type or raw.type
		if type(mt) == "string" and mt ~= "" and not CHAT_MODEL_TYPES[mt:lower()] then
			return false
		end
		if type(raw.output) == "table" and #raw.output > 0 then
			local has_text = false
			for _, mod in ipairs(raw.output) do
				if mod == "text" then
					has_text = true
					break
				end
			end
			if not has_text then
				return false
			end
		end
	end
	local id = tostring(descriptor.model_id or descriptor.ref):lower()
	for _, pat in ipairs(NON_CHAT_ID_PATTERNS) do
		if id:find(pat) then
			return false
		end
	end
	return true
end

return {
	name = "subagent",
	provide = { "subagent" },
	inject = { "tools", "task", "bus", "kernel" },
	config_schema = {
		extra_agent_dirs = {
			type = "list",
			items = { type = "string" },
			default = {},
			desc = "Additional agent definition directories; project-relative paths require trust.",
		},
		notify_inline_bytes = {
			type = "integer",
			default = 4096,
			desc = "Completion notices include a sub-agent's output up to this size.",
		},
	},
	apply = function(ctx, cfg)
		if mare.exec.current() then
			error("subagent cannot initialize inside a tool context", 0)
		end
		local lib = require("mare_lib")
		local types = require("subagent.types")(ctx, lib)
		local discovery = require("subagent.discovery")(ctx, cfg, types, lib)
		local notices = {}
		local WATCHERS_CARRY = "subagent.watchers_carry"
		local active_watchers = {}
		local unloading_gen = 0
		local unload_cancel = mare.task.token()
		local kernel = ctx.kernel
		local attach_background_watcher
		local watcher_gen = {}
		local watcher_cancels = {}
		local watch_tx, watch_rx = mare.task.channel()
		local watch_dispatcher_closed = false
		ctx:spawn(function()
			while not watch_dispatcher_closed do
				local item = watch_rx:recv()
				if not item or watch_dispatcher_closed then
					break
				end
				local ok, err = pcall(ctx.spawn, ctx, item.fn)
				if not ok then
					if item.on_fail then
						pcall(item.on_fail, err)
					else
						mare.log("warn", "subagent completion notice could not start: " .. tostring(err))
					end
				end
			end
		end)
		-- Apply-closure state shared with the `subagent.*` modules: fields that are reassigned
		-- live here so every module reads the current value; shared tables are the same instances.
		local state = {
			notices = notices,
			active_watchers = active_watchers,
			watcher_gen = watcher_gen,
			watcher_cancels = watcher_cancels,
			unload_cancel = unload_cancel,
			spawn_watcher = function(fn, on_fail)
				if watch_dispatcher_closed then
					return false, "subagent plugin is unloading"
				end
				if not watch_tx:send({ fn = fn, on_fail = on_fail }) then
					return false, "subagent watcher dispatcher is closed"
				end
				return true
			end,
			draining = false,
			unloading_for_reload = false,
			lost = {}, -- subagent_id -> interrupted subagent info (loaded session)
			lost_order = {},
			lost_owner = nil,
			ended_recorded = {},
			cli_error = nil,
		}
		local function cancel_all_watchers()
			if unload_cancel then
				unload_cancel:cancel()
			end
			for _, tok in pairs(watcher_cancels) do
				tok:cancel()
			end
		end
		local carried_watchers = mare.g[WATCHERS_CARRY]
		mare.g[WATCHERS_CARRY] = nil
		ctx:on("kernel/before-reload", function(ev)
			if type(ev) == "table" and type(ev.plugins) == "table" then
				for _, pname in ipairs(ev.plugins) do
					if pname == "subagent" then
						state.unloading_for_reload = true
						unloading_gen = kernel and kernel.reload_generation and kernel:reload_generation() or 0
						cancel_all_watchers()
						return
					end
				end
			end
		end)
		if ctx.effect then
			ctx:effect(function()
				return function()
					watch_dispatcher_closed = true
					watch_rx:close()
					cancel_all_watchers()
					if state.unloading_for_reload and next(active_watchers) ~= nil then
						mare.g[WATCHERS_CARRY] = {
							generation = unloading_gen,
							watchers = active_watchers,
						}
					end
				end
			end, "subagent watchers carry")
		end
		-- the optional agent service, read on each call
		---@alias subagent.Services { agent?: mare.AgentService, session?: mare.SessionService, llm?: mare.LlmService, tasks?: mare.TasksService, context?: mare.ContextService }
		---@type subagent.Services
		local svc = lib.followers(ctx, { "agent", "session", "llm", "tasks", "context" })
		local recorder = require("subagent.records")(ctx, lib, svc, state)
		local now_ms, record, transcript_paths = recorder.now_ms, recorder.record, recorder.transcript_paths
		local current_session_owner, reset_session_state = recorder.current_session_owner, recorder.reset_session_state
		ctx:on("session/loaded", function()
			reset_session_state()
			local session = svc.session
			if not (session and session.list_records) then
				return
			end
			local records, rec_err = lib.all_records(session, "subagent")
			if not records then
				mare.log("warn", "Failed to read subagent records from session: " .. tostring(rec_err))
				if svc.agent then
					svc.agent:notify(
						"[warning: subagent recovery records could not be read from the session ("
							.. lib.sanitize_label(rec_err)
							.. "); interrupted subagents may not appear]",
						{ wake = false }
					)
				end
				return
			end
			state.lost_owner = current_session_owner()
			local started, ended, order = {}, {}, {}
			for _, r in ipairs(records) do
				local id = r.subagent_id
				if type(id) == "string" and r.event == "start" then
					if not started[id] then
						order[#order + 1] = id
					end
					started[id] = r
					ended[id] = nil
				elseif type(id) == "string" and r.event == "end" then
					ended[id] = r
				end
			end
			local path_of = transcript_paths(session)
			local stopped = {}
			local cur_gen = ctx.kernel and ctx.kernel.reload_generation and ctx.kernel:reload_generation() or 0
			local carry_map = (type(carried_watchers) == "table" and carried_watchers.generation == cur_gen)
					and carried_watchers.watchers
				or nil
			for _, id in ipairs(order) do
				local start, done = started[id], ended[id]
				if done ~= nil and done.status ~= "interrupted" then
					state.ended_recorded[id] = true
				end
				local live_ok, live = pcall(mare.subagent.get, id)
				if live_ok and live then
					local cw = carry_map and carry_map[id] or nil
					local owner = current_session_owner()
					if done == nil then
						if
							live.status == "running"
							and svc.tasks
							and svc.tasks.by_subagent
							and not svc.tasks:by_subagent(id)
						then
							ctx.bus:emit("subagent/started", {
								subagent_id = id,
								label = start.label or live.label or start.name,
								type = live.type or start.type,
								run_id = start.run_id or live.run_id,
								seq = start.seq or live.seq,
								task = start.task or live.task,
								started_at_ms = start.started_at_ms or live.started_at_ms or (cw and cw.started_at_ms),
								parent_session_id = session.info and session:info().session_id or nil,
							})
						end
						attach_background_watcher(
							id,
							start.name or (cw and cw.name),
							start.label or live.label or (cw and cw.label),
							live.type or start.type or (cw and cw.agent_type),
							start.started_at_ms or live.started_at_ms or (cw and cw.started_at_ms),
							cw and cw.emit_notice == true or false,
							owner,
							true
						)
						if carry_map then
							carry_map[id] = nil
						end
					end
				elseif not (live_ok and live) and (done == nil or done.status == "interrupted") then
					local ended_at_ms = done and done.ended_at_ms or now_ms()
					if done == nil then
						record({
							event = "end",
							subagent_id = id,
							name = start.name,
							label = start.label,
							type = start.type,
							status = "interrupted",
							started_at_ms = start.started_at_ms,
							ended_at_ms = ended_at_ms,
							duration_ms = start.started_at_ms and math.max(0, ended_at_ms - start.started_at_ms) or nil,
						})
						local path = path_of(id)
						stopped[#stopped + 1] = ("- %s%s%s"):format(
							id,
							start.label and (": " .. mare.text.sanitize(start.label)) or "",
							path and (" (transcript: " .. path .. ")") or ""
						)
					end
					state.lost[id] = {
						subagent_id = id,
						name = start.name,
						label = start.label,
						task = start.label,
						status = "interrupted",
						started_at_ms = start.started_at_ms or ended_at_ms,
						ended_at_ms = ended_at_ms,
						error = lib.structured_error("stopped when the previous mare process exited", "interrupted"),
						error_kind = "interrupted",
					}
					state.lost_order[#state.lost_order + 1] = id
				end
			end
			-- tell the model with its next request, without inviting a blind restart of side-effecting work
			if #stopped > 0 and svc.agent then
				svc.agent:notify(
					(
						"[background subagents from the previous run were stopped when mare exited; "
						.. "their results were not delivered — verify whether any non-idempotent work already ran before repeating:\n%s]"
					):format(table.concat(stopped, "\n")),
					{ wake = false }
				)
			end
		end)
		ctx:on("kernel/reloaded", function()
			local cw_box = carried_watchers
			local cur_gen = ctx.kernel and ctx.kernel.reload_generation and ctx.kernel:reload_generation() or 0
			if type(cw_box) ~= "table" or cw_box.generation ~= cur_gen or type(cw_box.watchers) ~= "table" then
				carried_watchers = nil
				return
			end
			local cur_info = svc.session and svc.session:info() or nil
			for id, w in pairs(cw_box.watchers) do
				local same_session = cur_info ~= nil
					and type(w.owner) == "table"
					and w.owner.session_id == cur_info.session_id
					and w.owner.session_epoch == cur_info.session_epoch
				if same_session and not notices[id] and not state.ended_recorded[id] then
					cw_box.watchers[id] = nil
					local ok_live, live = pcall(mare.subagent.get, id)
					if ok_live and live then
						attach_background_watcher(
							id,
							w.name,
							w.label or live.label,
							live.type or w.agent_type,
							w.started_at_ms or live.started_at_ms,
							w.emit_notice == true,
							current_session_owner(),
							true
						)
					end
				end
			end
			if next(cw_box.watchers) == nil then
				carried_watchers = nil
			end
		end)
		local cli_name = mare.mode ~= "child" and mare.args and mare.args.agent or nil
		local cli_owner
		local function cli_type()
			local session = svc.session and svc.session:info()
			if
				not cli_name
				or not cli_owner
				or not session
				or cli_owner.session_id ~= session.session_id
				or cli_owner.session_epoch ~= session.session_epoch
			then
				return nil, nil, false
			end
			if state.cli_error then
				return nil, state.cli_error, true
			end
			discovery.ensure_discovered()
			local def = types.get(cli_name)
			if not def then
				return nil, "unknown subagent type: " .. tostring(cli_name), true
			end
			return def, nil, true
		end
		-- Model choices are disclosed as step context, not embedded in a tool schema.
		-- The visible disclosure state survives normal history replay and prevents
		-- repeated reminders until the available catalog actually changes.
		ctx:inject({ "agent", "llm" }, function(sub)
			if not sub.agent.step_participant then
				return
			end
			sub.agent:step_participant("subagent.models", function(previous, step)
				local selected, reason, active = cli_type()
				if
					active
					and (
						reason
						or (selected.tools and not table.find(selected.tools, "subagent"))
						or table.find(selected.disallowed_tools or {}, "subagent")
					)
				then
					return nil
				end
				if (step.tools and not table.find(step.tools, "subagent")) or not ctx.tools:get("subagent") then
					return nil
				end
				---@type mare.Model?
				local model = sub.llm:current()
				if not model then
					return nil
				end
				---@cast model mare.Model
				local request = sub.llm:constrain_request({
					model = model,
					messages = {},
					tools = ctx.tools:definitions(model, { "subagent" }),
					purpose = "agent",
					session_id = svc.session and svc.session:info().session_id or nil,
				})
				if #request.tools == 0 then
					return nil
				end
				local raw_by_ref = {}
				for _, raw in ipairs(sub.llm:models()) do
					if type(raw) == "table" and type(raw.ref) == "string" then
						raw_by_ref[raw.ref] = raw
					end
				end
				local refs = mare.json.array()
				for _, model in ipairs(sub.llm:list_models().data) do
					if
						model.available
						and model.ready
						and type(model.ref) == "string"
						and is_chat_capable_subagent_model(model, raw_by_ref[model.ref])
					then
						refs[#refs + 1] = model.ref
					end
				end
				table.sort(refs)
				if previous and mare.json.encode(previous.refs) == mare.json.encode(refs) then
					return nil
				end
				local choices = #refs > 0 and table.concat(refs, ", ") or "none"
				return {
					state = { refs = refs },
					disclosures = {
						{
							source = "subagent.models",
							text = "<system-reminder>Available subagent models: " .. choices .. "</system-reminder>",
						},
					},
				}
			end, { output = "transaction", failure_policy = "defer" })
		end)
		ctx:on("kernel/doctor", function(checks)
			if not (svc.context and svc.context.skills) then
				return
			end
			discovery.ensure_discovered()
			local installed = {}
			for _, sk in ipairs(svc.context:skills()) do
				if type(sk) == "table" and type(sk.name) == "string" then
					installed[sk.name] = true
				end
			end
			local missing = {}
			for _, def in ipairs(types.list().data or {}) do
				if type(def.skills) == "table" then
					for _, name in ipairs(def.skills) do
						if not installed[name] then
							missing[#missing + 1] = def.name .. ": " .. name
						end
					end
				end
			end
			if #missing > 0 then
				checks[#checks + 1] = {
					name = "subagent skills",
					ok = false,
					warn = true,
					detail = "not in loaded skills: " .. table.concat(missing, ", "),
				}
			end
		end)
		if cli_name ~= nil then
			local carry_key = "subagent.cli_type"
			local kernel = ctx.kernel
			local carried = mare.g[carry_key]
			mare.g[carry_key] = nil
			local cli_skills_dispose
			local function release_cli_skills()
				if cli_skills_dispose then
					local dispose = cli_skills_dispose
					cli_skills_dispose = nil
					pcall(dispose)
				end
			end
			local function apply_cli_skills(def)
				release_cli_skills()
				if def and def.skills ~= nil and svc.context and svc.context.select_skills then
					cli_skills_dispose = svc.context:select_skills(def.skills)
				end
			end
			if ctx.effect then
				ctx:effect(function()
					return function()
						release_cli_skills()
						if cli_owner then
							mare.g[carry_key] = {
								session_id = cli_owner.session_id,
								name = cli_name,
								error = state.cli_error,
								generation = kernel:reload_generation(),
							}
						end
					end
				end)
			end
			local function restore_cli()
				local session = svc.session and svc.session:info()
				if
					type(carried) == "table"
					and carried.name == cli_name
					and carried.generation == kernel:reload_generation()
					and session
					and session.session_id == carried.session_id
				then
					cli_owner, state.cli_error =
						{ session_id = session.session_id, session_epoch = session.session_epoch }, carried.error
					carried = nil
					apply_cli_skills(types.get(cli_name))
				end
			end
			ctx:on("session/changed", function(event)
				restore_cli()
				local session = svc.session and svc.session:info()
				if
					cli_owner
					and (
						not session
						or session.session_id ~= cli_owner.session_id
						or session.session_epoch ~= cli_owner.session_epoch
					)
				then
					release_cli_skills()
				end
				if
					carried
					and event
					and (event.reason == "new" or event.reason == "resume" or event.reason == "fork")
				then
					carried = nil
				end
			end)
			ctx:on("kernel/reloaded", restore_cli)
			ctx:inject({ "policy" }, function(sub)
				sub.policy:voter("request/ready", function()
					local _, reason = cli_type()
					if reason then
						return { decision = "deny", reason = reason }
					end
				end)
				sub.policy:voter("tool/before", function(call)
					local def, reason, active = cli_type()
					if not active then
						return nil
					end
					local name = call and call.name
					if
						reason
						or not name
						or (def.tools ~= nil and not table.find(def.tools, name))
						or table.find(def.disallowed_tools or {}, name)
					then
						return { decision = "deny", reason = reason or "Tool is outside the selected agent type" }
					end
				end)
			end)
			ctx:on("session/started", function(event)
				release_cli_skills()
				local session = svc.session and svc.session:info()
				cli_owner = session and { session_id = session.session_id, session_epoch = session.session_epoch }
					or nil
				if event and event.resumed then
					state.cli_error = "--agent cannot silently change a resumed session"
					return
				end
				discovery.ensure_discovered()
				local def = types.get(cli_name)
				if not def then
					state.cli_error = "unknown subagent type: " .. tostring(cli_name)
					return
				end
				local ok, err = pcall(function()
					if not svc.llm then
						error("llm service is unavailable")
					end
					if def.model and not mare.args.model then
						svc.llm:set_model(def.model, { target = "session", save = false })
					end
					if def.effort and not mare.args.effort then
						svc.llm:set_effort(def.effort, { target = "session", save = false })
					end
					apply_cli_skills(def)
				end)
				state.cli_error = not ok and tostring(err) or nil
			end)
			ctx:on("request/build", function(req, next)
				local def, reason, active = cli_type()
				if not active then
					return next()
				end
				if reason then
					lib.fail(state.cli_error and "invalid_arguments" or "subagent.unknown_type", reason)
				end
				if def.tools ~= nil or #(def.disallowed_tools or {}) > 0 then
					local allow, deny, filtered = {}, {}, {}
					for _, name in ipairs(def.tools or {}) do
						allow[name] = true
					end
					for _, name in ipairs(def.disallowed_tools or {}) do
						deny[name] = true
					end
					for _, tool in ipairs(req.tools or {}) do
						if (def.tools == nil or allow[tool.name]) and not deny[tool.name] then
							filtered[#filtered + 1] = tool
						end
					end
					req.tools = filtered
				end
				-- a layered built-in role is added to the default prompt (this session is not
				-- read-only); request/build reruns on an already-built request (model fallback),
				-- so the role is added only once
				local role = types.role(cli_name)
				if role then
					local base = type(req.system) == "string" and req.system or ""
					if base == "" then
						req.system = role
					elseif base ~= role and not base:find("\n\n" .. role, 1, true) then
						req.system = base .. "\n\n" .. role
					end
				elseif def.system ~= nil and def.system ~= "" then
					req.system = def.system
					if def.skills ~= nil and #def.skills > 0 and svc.context and svc.context.skills_text then
						local listing = svc.context:skills_text(req.model, req.tools)
						if listing then
							local gap = def.system:sub(-1) == "\n" and "\n" or "\n\n"
							req.system = def.system .. gap .. listing
						end
					end
				end
				return next()
			end)
		end

		local start =
			require("subagent.start")(ctx, lib, svc, state, types, discovery, cli_type, READ_ONLY_SANDBOX_NOTE)
		local resume = require("subagent.resume")(
			lib,
			svc,
			state,
			types,
			discovery,
			recorder,
			start,
			cli_type,
			READ_ONLY_SANDBOX_NOTE
		)
		local watch = require("subagent.watch")(ctx, cfg, lib, svc, state, recorder)
		attach_background_watcher = watch.attach_background_watcher
		require("subagent.service")(ctx, lib, svc, state, types, discovery, recorder, start, resume, watch)
		require("subagent.tools")(ctx, lib, types, discovery, recorder, start, resume, watch, EFFORT_ENUM)
	end,
}
