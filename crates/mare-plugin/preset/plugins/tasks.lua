-- tasks: unified live task dock (`below-editor`), `tasks` service contract for subagents
-- and workflows, and interactive child session views.
return {
	name = "tasks",
	tags = { "minimal" },
	provide = { "tasks" },
	inject = { "task", "bus" },
	config_schema = {
		dock_redraw_ms = {
			type = "integer",
			default = 100,
			desc = "Leading/trailing redraw coalescing interval in ms for task progress updates.",
		},
		dock_max_items = {
			type = "integer",
			default = 5,
			desc = "Maximum visible task rows in the below-editor dock before scrolling.",
		},
		dock_max_ratio = {
			type = "number",
			default = 0.25,
			desc = "Maximum share of screen height the task dock may occupy before scrolling.",
		},
	},
	apply = function(ctx, cfg)
		local lib = require("mare_lib")
		local svc = lib.followers(ctx, { "session", "agent", "ui", "subagent" })
		local store = require("tasks.store")(ctx, svc)

		local view_inst = nil
		local dock_inst = nil
		local function get_view()
			if not view_inst then
				view_inst = require("tasks.view")(ctx, store, svc)
			end
			return view_inst
		end
		local function get_dock()
			return dock_inst
		end

		if not mare.ui.connected() and mare.mode == "print" then
			local printed_starts, printed_ends = {}, {}
			local function fmt_dur(ms)
				local s = math.max(0, math.floor((ms or 0) / 1000))
				if s < 60 then
					return s .. "s"
				elseif s < 3600 then
					return ("%dm%02ds"):format(s // 60, s % 60)
				end
				return ("%dh%02dm"):format(s // 3600, (s % 3600) // 60)
			end
			ctx:on("tasks/changed", function(ev)
				local action = ev and ev.action
				local t = ev and ev.task
				if not t or t.parent_id ~= nil then
					return
				end
				local tid = t.task_id
				if action == "started" and not printed_starts[tid] then
					printed_starts[tid] = true
					local line = ("[task] Started %s%s"):format(
						t.label or tid,
						t.type and (" [" .. t.type .. "]") or ""
					)
					io.stderr:write(line .. "\n")
				elseif action == "finished" and not printed_ends[tid] then
					printed_ends[tid] = true
					local dur = fmt_dur((t.ended_at_ms or mare.task.now()) - (t.started_at_ms or mare.task.now()))
					local icon = t.status == "completed" and "✓" or "✗"
					local extra = t.error and (": " .. t.error) or ""
					io.stderr:write(("[task] %s %s %s (%s)%s\n"):format(icon, t.label or tid, t.status, dur, extra))
				end
			end)
		end

		ctx:inject({ "ui" }, function(ui_ctx)
			local dock = require("tasks.dock")(ui_ctx, cfg, store, get_view(), svc)
			dock_inst = dock
			dock.install()
			ui_ctx:effect(function()
				return function()
					dock.dispose()
					if dock_inst == dock then
						dock_inst = nil
					end
				end
			end)
			ui_ctx.ui:action("tasks.focus_down", function(ev)
				local d = get_dock()
				if d and d.sync_budget then
					d.sync_budget(ev and ev.tasks_max_height, ev and ev.tasks_budget_synced)
				end
				return d and d.focus_down() or false
			end, {
				desc = "enter below-editor task dock from bottom edge of editor",
				keys = { editor = { key = "<Down>", when = { "!completion_open" } } },
			})
			ui_ctx.ui:action("tasks.up", function(ev)
				local d = get_dock()
				if d and d.sync_budget then
					d.sync_budget(ev and ev.tasks_max_height, ev and ev.tasks_budget_synced)
				end
				return d and d.move(-1) or false
			end, {
				desc = "select previous task in dock or return to editor",
				keys = { ["editor.tasks"] = "<Up>" },
			})
			ui_ctx.ui:action("tasks.down", function(ev)
				local d = get_dock()
				if d and d.sync_budget then
					d.sync_budget(ev and ev.tasks_max_height, ev and ev.tasks_budget_synced)
				end
				return d and d.move(1) or false
			end, {
				desc = "select next task in dock",
				keys = { ["editor.tasks"] = "<Down>" },
			})
			ui_ctx.ui:action("tasks.toggle", function(ev)
				local d = get_dock()
				if d and d.sync_budget then
					d.sync_budget(ev and ev.tasks_max_height, ev and ev.tasks_budget_synced)
				end
				return d and d.toggle() or false
			end, {
				desc = "expand or collapse selected workflow in dock",
				keys = {
					["editor.tasks"] = {
						{ key = "<Space>", when = { "!paste_burst" } },
						{ key = "<Tab>", when = { "!paste_burst" } },
					},
				},
			})
			ui_ctx.ui:action("tasks.collapse", function(ev)
				local d = get_dock()
				if d and d.sync_budget then
					d.sync_budget(ev and ev.tasks_max_height, ev and ev.tasks_budget_synced)
				end
				return d and d.collapse() or false
			end, {
				desc = "collapse selected workflow (or parent workflow) in dock",
				keys = { ["editor.tasks"] = "<Left>" },
			})
			ui_ctx.ui:action("tasks.expand", function(ev)
				local d = get_dock()
				if d and d.sync_budget then
					d.sync_budget(ev and ev.tasks_max_height, ev and ev.tasks_budget_synced)
				end
				return d and d.expand() or false
			end, {
				desc = "expand selected workflow in dock",
				keys = { ["editor.tasks"] = "<Right>" },
			})
			ui_ctx.ui:action("tasks.open", function(ev)
				local d = get_dock()
				if d and d.sync_budget then
					d.sync_budget(ev and ev.tasks_max_height, ev and ev.tasks_budget_synced)
				end
				return d and d.open_selected() or false
			end, {
				desc = "open selected task or subagent session",
				keys = { ["editor.tasks"] = "<CR>" },
			})
			ui_ctx.ui:action("tasks.unfocus", function(ev)
				local d = get_dock()
				if d and d.sync_budget then
					d.sync_budget(ev and ev.tasks_max_height, ev and ev.tasks_budget_synced)
				end
				return d and d.unfocus() or false
			end, {
				desc = "return focus from task dock to editor",
				keys = { ["editor.tasks"] = { "<Esc>", "<C-[>" } },
			})
			ui_ctx.ui:action("tasks.cancel", function(ev)
				local d = get_dock()
				if d and d.sync_budget then
					d.sync_budget(ev and ev.tasks_max_height, ev and ev.tasks_budget_synced)
				end
				if d and d.cancel_selected() then
					return true
				end
				return get_view().cancel()
			end, {
				desc = "cancel the selected or open task",
				keys = {
					["editor.tasks"] = { key = "x", when = { "!paste_burst" } },
					transcript = "<M-x>",
				},
			})
			ui_ctx.ui:action("tasks.parent", function()
				return get_view().to_parent()
			end, {
				desc = "return from child session to parent chat",
				keys = { transcript = "<M-Up>" },
			})
			ui_ctx.ui:action("tasks.steer", function(ev)
				return get_view().steer(ev)
			end, {
				desc = "submit steering message in open subagent session",
			})
		end)

		local service = {
			list = store.list,
			get = store.get,
			register = store.register,
			update = store.update,
			finish = store.finish,
			counts = function(_, _)
				return store.bridge_counts()
			end,
			active_approval = function(_, _)
				return store.active_approval()
			end,
			approval_queue = function(_, _)
				return store.approval_queue()
			end,
			sync_approvals = function(_, _, asking_ev, pending_list, request_id)
				store.sync_approvals(asking_ev, pending_list, request_id)
			end,
			by_subagent = function(_, _, subagent_id)
				return store.bridge_by_subagent(subagent_id)
			end,
			has_workflow_parent = function(_, _, subagent_id)
				return store.has_workflow_parent(subagent_id)
			end,
			all = function(_, _)
				return store.bridge_all()
			end,
			on_redraw = function(_, caller, cb)
				local unsub = store.on_redraw(cb)
				if caller and caller.effect then
					caller:effect(function()
						return unsub
					end, "tasks.on_redraw")
				end
				return unsub
			end,
			current_view = function(_, _)
				local v = view_inst and view_inst.current() or nil
				if not v then
					return nil
				end
				return {
					view_id = v.view_id,
					task_id = v.task_id,
					subagent_id = v.subagent_id,
					from_agents = v.from_agents == true,
				}
			end,
			close_view = function(_, _)
				return view_inst and view_inst.to_parent() or false
			end,
			open_task = function(_, _, id, opts)
				return get_view().open(id, opts)
			end,
			open_subagent = function(_, _, subagent_id, opts)
				local t = store.by_subagent(subagent_id)
				if not t then
					return false
				end
				return get_view().open(t.id, opts)
			end,
		}

		lib.service(ctx, "tasks", service)
	end,
}
