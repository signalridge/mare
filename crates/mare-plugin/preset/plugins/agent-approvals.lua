-- agent-approvals: how a sub-agent's approval request looks in the parent (SPEC §5.9 part six) —
-- the dialog titled with the sub-agent, its run and task, and the text of the rule it offers to
-- remember.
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
	desc = "the parent's dialog for sub-agent approvals",
	apply = function(ctx)
		local dialog = require("agent-approvals.dialog")

		ctx:on("agent/approval-dialog", function(ev)
			return dialog.ask(ev)
		end)
	end,
}
