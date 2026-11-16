-- agent-approvals: how a sub-agent's approval request looks in the parent (SPEC §5.9 part six) —
-- the dialog titled with the sub-agent, its run and task, the text of the rule it offers to
-- remember, and the line under the editor listing the requests waiting their turn.
--
-- Presentation only (dsh `client/ui-approval` beside the `ApprovalService` policy): the host keeps
-- the queue (one dialog at a time, in arrival order), the rule snapshot and its one-time token,
-- the elevation and the `tool/approval-result` report. It asks this plugin through the bail event
-- `agent/approval-dialog {call, info, verdict, rule?}` and accepts only
-- `{choice = "allow"|"allow_session"|"allow_amend"|"deny"|"abort", reason?}` (no choice =
-- dismissed); with this plugin off, failing or answering anything else the request is
-- `unavailable` — denied, never approved. A plugin listening with a higher priority replaces the
-- dialog; `rule` is a copy of what the host stores, whatever the answer carries.
return {
	name = "agent-approvals",
	-- in the minimal plugin set (`plugins.preset = "minimal"`, SPEC §5.8.2)
	tags = { "minimal" },
	optional = { "ui" },
	desc = "the parent's dialog and waiting line for sub-agent approvals",
	apply = function(ctx)
		local dialog = require("agent-approvals.dialog")
		local line = require("agent-approvals.line")

		ctx:on_local("agent/approval-dialog", function(ev)
			return dialog.ask(ev)
		end)

		-- the waiting line follows the optional ui service (a child fiber on the cordis tree, where
		-- ui may start after this plugin; widget and handlers go with the service)
		ctx:inject({ "ui" }, function(ctx)
			local waiting = {}
			ctx.ui:widget("agent-approvals", {
				slot = "below-editor",
				-- after any other widget there (where the line has always been)
				order = 1000,
				render = function()
					return line.render(waiting)
				end,
			})
			ctx:on("agent/approval-queue", function(ev)
				waiting = {}
				for i, o in ipairs(type(ev) == "table" and ev.pending or {}) do
					waiting[i] = line.label_of(o)
				end
				ctx.ui:invalidate("agent-approvals")
			end)
			-- a widget's styles are resolved when it is drawn: redraw after theme-default re-applies
			-- the theme (a new terminal background, `mare.o.flavor` / `mare.o.theme`; lower priority =
			-- after it), so a visible line never keeps the old colors
			local function retheme()
				if waiting[1] then
					ctx.ui:invalidate("agent-approvals")
				end
			end
			ctx:on("ui/background", retheme, { priority = -100 })
			ctx:on("option/changed", function(ev)
				if type(ev) == "table" and (ev.name == "flavor" or ev.name == "theme") then
					retheme()
				end
			end, { priority = -100 })
		end)
	end,
}
