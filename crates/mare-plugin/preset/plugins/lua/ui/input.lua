-- ui.input: input routing (queue, submit, steer, follow-up, Esc) and the welcome line;
-- part of the `ui` plugin (plugins/ui.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg, U = D.ctx, D.cfg, D.U
	local service, redraw_status = D.service.service, D.service.redraw_status

	---------------------------------------------------------------------------
	-- input routing: the fallback after the ui:handler chains (§14 ordered chains, run by
	-- ui.service on every frontend); a handled event is left alone
	---------------------------------------------------------------------------
	-- Queued messages (Claude Code / Kimi): Enter while the agent works queues the message; it is
	-- shown above the input until the agent takes it, then appears in the transcript as a
	-- normal user message. Ctrl+S (input/steer) injects it into the running turn instead.
	-- (plugins/lua/ui/queue_edit.lua: the list, ↑ to select one, Enter to edit it in place)
	local Q = require("ui.queue_edit")({ ctx = ctx, U = U, service = service })
	local function refresh_queue()
		Q.refresh()
	end
	ctx:on("input/queue-select", Q.select)
	ctx:on("input/queue-move", function(ev)
		Q.move(ev.delta or 0)
	end)
	ctx:on("input/queue-edit", Q.edit)
	ctx:on("input/queue-cancel", Q.cancel)
	ctx:on("input/queue-remove", Q.remove)

	-- Enter on an empty input while messages wait: send now / steer / interrupt and send
	ctx:on("input/queue-menu", function()
		ctx:spawn(function()
			local i = U.select({
				title = "Queued messages",
				items = {
					{ label = "Steer now", detail = "inject them into the running turn" },
					{ label = "Interrupt and send", detail = "stop the current turn, then send them" },
					{ label = "Keep queued", detail = "send when the turn finishes" },
				},
			})
			if not i or i == 3 or not ctx:get("agent") then
				return
			end
			local ok, err = pcall(function()
				local agent_service = ctx:get("agent")
				local lane = i == 1 and "steer" or "follow_up"
				for _, item in ipairs(agent_service:list_queue().data or {}) do
					agent_service:update_queued(item.input_id, { lane = lane })
				end
				if i ~= 1 then
					-- Keep every stable identity durably queued while the current turn stops.
					agent_service:cancel({ clear_queue = false })
					while agent_service:get().busy do
						mare.task.sleep(20)
					end
					agent_service:continue()
				end
			end)
			if not ok then
				U.notify("Queued input was not changed: " .. tostring(err), "error")
			end
			refresh_queue()
		end)
	end)
	ctx:on("queue/changed", refresh_queue)
	ctx:on("item/completed", function(ev)
		if ev and ev.item and ev.item.message then
			refresh_queue()
		end
	end)
	ctx:on("turn/completed", refresh_queue)
	ctx:on("turn/started", refresh_queue)

	-- Submission transfers editor ownership only after durable acceptance. Merge a rejected
	-- attempt ahead of any text/images typed while persistence was waiting.
	local function submit_prompt(text, ev)
		ctx:spawn(function()
			local ok, res = pcall(function()
				return ctx:get("agent"):submit(text, { images = ev.images, image_markers = ev.image_markers })
			end)
			if not ok then
				local msg = type(res) == "table" and res.message or tostring(res)
				U.notify(msg, "warning")
				if mare.ui.connected() and type(text) == "string" and text ~= "" then
					mare.ui.set_editor(text, { prepend = true, images = ev.images, image_markers = ev.image_markers })
				end
			elseif type(res) == "table" and res.error then
				U.notify(res.error, "warning")
				if mare.ui.connected() and type(text) == "string" and text ~= "" then
					mare.ui.set_editor(text, { prepend = true, images = ev.images, image_markers = ev.image_markers })
				end
			end
		end)
	end

	local function queue_input(method, ev)
		local agent_service = ctx:get("agent")
		local ok, res = pcall(function()
			if method == "steer" then
				return agent_service:steer_input(ev.text, { images = ev.images, image_markers = ev.image_markers })
			end
			return agent_service:submit(
				ev.text,
				{ when_busy = "queue", images = ev.images, image_markers = ev.image_markers }
			)
		end)
		local accepted = ok
			and type(res) == "table"
			and (res.status == "queued" or res.status == "started" or res.input_id ~= nil)
		if not accepted then
			local err = ok
					and (type(res) == "table" and (res.error or res.status) or "input acceptance was not acknowledged")
				or (type(res) == "table" and res.message or tostring(res))
			U.set_editor(ev.text, { prepend = true, images = ev.images, image_markers = ev.image_markers })
			U.notify("Input was not queued: " .. tostring(err), "error")
		end
		refresh_queue()
		return accepted
	end

	ctx:on("input/submit", function(ev)
		if ev.handled or not ctx:get("agent") then
			return
		end
		local text = ev.text
		if Q.submit(ev) then
			return
		end
		if string.match(text, "^%s*$") and not (ev.images and #ev.images > 0) then
			return
		end
		if ctx:get("agent"):get().busy then
			queue_input("follow_up", ev)
			return
		end
		submit_prompt(text, ev)
	end)

	-- steer: inject into the running turn (delivered after the current tool calls)
	ctx:on("input/steer", function(ev)
		if not ctx:get("agent") or not ev.text or string.match(ev.text, "^%s*$") then
			return
		end
		if ctx:get("agent"):get().busy then
			queue_input("steer", ev)
		else
			submit_prompt(ev.text, ev)
		end
	end)

	-- kept for compatibility (Alt+Enter): same as Enter while busy — queue
	ctx:on("input/follow-up", function(ev)
		if not ctx:get("agent") then
			return
		end
		if ctx:get("agent"):get().busy then
			queue_input("follow_up", ev)
		else
			submit_prompt(ev.text, ev)
		end
	end)

	-- Esc: interrupt while working; pressed twice quickly while idle, open the /undo picker
	-- (SPEC §6.8.1 row 1: Kimi's undo selector, Claude Code's double-Esc rewind selector).
	-- Runs after the plugins that stop their own work (a running `!cmd`, a compaction): they
	-- set `ev.handled`, and that press is neither an interrupt of the agent nor half a double-Esc.
	local last_esc = 0
	ctx:on("key/interrupt", function(ev)
		if type(ev) == "table" and ev.handled then
			last_esc = 0
			return
		end
		local agent_service = ctx:get("agent")
		if agent_service and agent_service:get().busy then
			agent_service:cancel()
			last_esc = 0
			return
		end
		-- only with an empty input (Codex app_backtrack.rs:150 composer_is_empty): Esc on a
		-- draft never rewinds, and /undo would put the old prompt over it
		if type(ev) == "table" and ev.editor_empty == false then
			last_esc = 0
			return
		end
		local now = mare.task.clock()
		if now - last_esc < cfg.double_esc_ms then
			last_esc = 0
			local cmds = ctx:get("commands")
			if cmds then
				-- `/undo` can raise `commands.command_unavailable` (e.g. under `--no-session`);
				-- never let an error escape `key/interrupt` into plugin `problems`.
				local ok, err = pcall(cmds.run, cmds, "/undo")
				if
					not ok
					and err ~= nil
					and not (type(err) == "table" and err.code == "commands.command_unavailable")
				then
					ui.notify(tostring(err), "warning")
				end
			end
		else
			last_esc = now
		end
	end)

	-- welcome line: local data only, so it goes into the very first frame when the UI is
	-- already attached (SPEC §6.7: nothing visible should arrive after the first frame). It is
	-- the transcript's first entry once per process (SPEC §6.3.2) and stays a live block until
	-- startup is ready (`app/ready`): the provider plugins register after this one, so the
	-- model fills in as they do, and a reload before then (trusting the folder reloads `ui`)
	-- replaces it instead of committing a second copy (Codex chatwidget.rs:1217-1224 keeps its
	-- placeholder session header as the active cell until the session is configured).
	local WELCOMED = "ui.welcomed" -- mare.g: committed already, a later reload shows none
	local welcome_id
	local function welcome_node()
		local llm_service = ctx:get("llm")
		local m = llm_service and llm_service:current()
		-- `~` and middle elision (`…/uxlab/repo`): the rule shared with the status bar and the
		-- trust question; what's left of the line after `mare <version>  ` and the model
		local cwd = U.display_path(mare.cwd, math.max(16, math.min(48, U.width() - 40)))
		local info = { version = mare.version, cwd = cwd, model = m and m.ref or nil }
		-- SPEC §6.3.2: the pixel logo only opens a new, empty session (Neovim intro); resumed
		-- sessions, narrow / 16-color terminals, ascii icons and logo = "compact" get one line
		local o = mare.o or mare.config or {}
		local args = mare.args or {}
		local logo = o.logo
		if logo == nil then
			logo = true
		end
		local resumed = args.continue or args.resume ~= nil
		if logo == false then
			return nil
		end
		local full = logo == true
			and not resumed
			and U.width() >= (ui.Logo.min_width or 52)
			and ui.color_depth() ~= "16"
			and ui.color_depth() ~= "none"
			and (U.icon_set and U.icon_set() or "unicode") ~= "ascii"
		return ui.Lines({ full and ui.Logo:render(info) or ui.Logo:compact(info), ui.Gap() })
	end
	local function welcome()
		if mare.g[WELCOMED] then
			return
		end
		local node = welcome_node()
		if welcome_id then
			U.update(welcome_id, { node = node or ui.Lines({}) })
		elseif node then
			welcome_id = U.push("info", { node = node })
		end
		redraw_status()
	end
	if U.connected() then
		welcome()
	end
	ctx:on("llm/providers-changed", welcome)
	ctx:on("llm/model-changed", welcome)
	ctx:on("app/ready", function()
		welcome()
		if welcome_id then
			U.finish(welcome_id)
		end
		mare.g[WELCOMED] = true
		welcome_id = nil
	end, { prepend = true })
	ctx:effect(function()
		return function()
			if welcome_id then
				U.remove(welcome_id)
			end
		end
	end, "ui welcome")
end
