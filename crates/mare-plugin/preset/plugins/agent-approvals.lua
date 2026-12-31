-- agent-approvals: how a sub-agent's approval request looks in the parent —
-- the dialog titled with the sub-agent, its run and task, the text of the rule it offers to
-- remember, and a `below-editor` fallback line listing queued requests when `tasks` is absent.
--
-- Presentation only: the host keeps
-- the queue (one dialog at a time, in arrival order), the rule snapshot and its one-time token,
-- the elevation and the `approval/resolved` report. It asks this plugin through the bail event
-- `agent/approval-dialog {call, info, verdict, rule?}` and accepts only
-- `{choice = "allow"|"allow_session"|"allow_amend"|"deny"|"abort", reason?}` (no choice =
-- dismissed); with this plugin off, failing or answering anything else the request is
-- `unavailable` — denied, never approved. A plugin listening ahead of it (`prepend`) replaces the
-- dialog; `rule` is a copy of what the host stores, whatever the answer carries.
return {
	name = "agent-approvals",
	-- in the minimal plugin set
	tags = { "minimal" },
	-- the parent's dialog and fallback waiting line for sub-agent approvals
	apply = function(ctx)
		local dialog = require("agent-approvals.dialog")
		local line_mod = nil
		local function get_line()
			if not line_mod then
				line_mod = require("agent-approvals.line")
			end
			return line_mod
		end

		ctx:on("agent/approval-dialog", function(ev)
			return dialog.ask(ev)
		end)

		ctx:inject({ "ui" }, function(ui_ctx)
			local lib = require("mare_lib")
			local waiting = {}
			local pending_origins = {}
			local asking_origin = nil
			local asking_request_id = nil
			local cur_sid = nil
			local cur_epoch = nil
			local function refresh_session_identity()
				local sess = ui_ctx:get("session")
				local info = sess and sess.info and sess:info()
				if type(info) == "table" then
					cur_sid = info.session_id or cur_sid
					cur_epoch = info.session_epoch or cur_epoch
				end
			end
			refresh_session_identity()
			local function belongs(o)
				if type(o) ~= "table" then
					return false
				end
				if o.parent_session_id ~= nil and cur_sid ~= nil and o.parent_session_id ~= cur_sid then
					return false
				end
				if o.parent_session_epoch ~= nil and cur_epoch ~= nil and o.parent_session_epoch ~= cur_epoch then
					return false
				end
				return true
			end
			local has_tasks = ui_ctx:get("tasks") ~= nil
			local function clear_approvals()
				local had = waiting[1] ~= nil or pending_origins[1] ~= nil or asking_origin ~= nil
				waiting = {}
				pending_origins = {}
				asking_origin = nil
				asking_request_id = nil
				if had then
					ui_ctx.ui:invalidate("agent-approvals")
				end
			end
			local function on_session_reset(data, ev)
				local sid = type(data) == "table" and data.session_id or nil
				local ep = type(ev) == "table" and ev.session_epoch or nil
				refresh_session_identity()
				if sid then
					cur_sid = sid
				end
				if ep then
					cur_epoch = ep
				end
				clear_approvals()
			end
			ui_ctx.ui:widget("agent-approvals", {
				slot = "below-editor",
				order = 1000,
				render = function()
					if has_tasks then
						return nil
					end
					return get_line().render(waiting)
				end,
			})
			ui_ctx:on("session/new", on_session_reset)
			ui_ctx:on("session/loaded", on_session_reset)
			ui_ctx:on("session/changed", on_session_reset)
			ui_ctx:on("session/started", function(data, ev)
				local prev_sid, prev_epoch = cur_sid, cur_epoch
				local sid = type(data) == "table" and data.session_id or nil
				local ep = type(ev) == "table" and ev.session_epoch or nil
				refresh_session_identity()
				if sid then
					cur_sid = sid
				end
				if ep then
					cur_epoch = ep
				end
				if (prev_sid ~= nil and cur_sid ~= prev_sid) or (prev_epoch ~= nil and cur_epoch ~= prev_epoch) then
					clear_approvals()
				end
			end)
			ui_ctx:on("agent/child-approval", function(ev)
				if type(ev) == "table" and belongs(ev.origin) then
					asking_origin = lib.copy_deep(ev.origin)
					asking_request_id = ev.request_id
				end
			end)
			ui_ctx:on("pipeline/approval-decided", function(ev)
				local req_id = type(ev) == "table" and ev.child_approval_id or nil
				if asking_origin and asking_request_id ~= nil and req_id == asking_request_id then
					asking_origin = nil
					asking_request_id = nil
				end
			end)
			ui_ctx:on("agent/approval-queue", function(ev)
				waiting = {}
				pending_origins = {}
				for _, o in ipairs(type(ev) == "table" and ev.pending or {}) do
					if belongs(o) then
						local copy = lib.copy_deep(o)
						waiting[#waiting + 1] = copy
						pending_origins[#pending_origins + 1] = copy
					end
				end
				ui_ctx.ui:invalidate("agent-approvals")
			end)
			ui_ctx:inject({ "tasks" }, function(tasks_ctx)
				has_tasks = true
				local tasks = tasks_ctx and tasks_ctx.tasks
				if tasks and tasks.sync_approvals and (asking_origin ~= nil or pending_origins[1] ~= nil) then
					tasks:sync_approvals(asking_origin, pending_origins, asking_request_id)
				end
				if waiting[1] then
					ui_ctx.ui:invalidate("agent-approvals")
				end
				return function()
					has_tasks = false
					if waiting[1] then
						ui_ctx.ui:invalidate("agent-approvals")
					end
				end
			end)
			ui_ctx:on("theme/changed", function()
				if waiting[1] and not has_tasks then
					ui_ctx.ui:invalidate("agent-approvals")
				end
			end)
			ui_ctx:on("locale/changed", function()
				if waiting[1] and not has_tasks then
					ui_ctx.ui:invalidate("agent-approvals")
				end
			end)
		end)
	end,
}
