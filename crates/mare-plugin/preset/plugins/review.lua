-- review: two things under one name.
--
-- /review: a real code review (Codex /review, jcode): a read-only one-shot agent session
-- (mare.agent.spawn with the `read-only` permission preset and read-only tools) reviews
-- uncommitted changes (staged, unstaged and untracked files), a commit, the changes against a
-- base branch, or follows custom instructions. Its findings are shown in the transcript; they
-- never enter this conversation's context. The target prompts and the review rubric are adapted
-- from Codex `codex-rs/prompts/src/review_request.rs` and `templates/review/rubric.md`
-- (Apache-2.0, see THIRD_PARTY_NOTICES.md).
--
--   /review                     pick a target
--   /review <sha>               review that commit       /review commit [sha]
--   /review base [branch]       against a base branch    /review uncommitted
--   /review changes [path]      the change viewer (below) /review <anything else> = instructions
--
-- Ctrl+R: the change viewer (Cursor Ctrl+R; SPEC §5.4.1/§6.8): mare's own edits per turn (the
-- `changes` journal), or git's unstaged / staged / last commit. Word-level diffs come from the
-- core diff renderer; lockfiles and huge diffs start collapsed.

return {
	name = "review",
	-- started after the first frame (SPEC 3.2.1 deferred startup): neither it nor the first request needs it
	startup = "deferred",
	provide = { "review" },
	cordis = true,
	inject = { "ui", "bus", "task" },
	config_schema = {
		key = { type = "string", default = "<C-r>", desc = "Key that opens the review." },
		collapse_lines = {
			type = "integer",
			default = 400,
			desc = "Diffs longer than this many lines start collapsed.",
		},
		scopes = {
			type = "list",
			items = { type = "string" },
			default = { "turns", "unstaged", "staged", "committed" },
			desc = "Diff scopes offered, in order.",
		},
		-- /review: the diff included in the reviewer's prompt is cut at this many bytes (the
		-- reviewer can still run git itself)
		prompt_diff_bytes = {
			type = "integer",
			default = 120 * 1024,
			desc = "/review: the diff in the reviewer's prompt is cut at this many bytes.",
		},
		-- untracked files: at most this many, each at most `untracked_file_bytes`
		untracked_files = { type = "integer", default = 50, desc = "Most untracked files included." },
		untracked_file_bytes = { type = "integer", default = 256 * 1024, desc = "Most bytes of one untracked file." },
		-- the reviewer's tools (read-only; bash runs under the read-only preset's sandbox)
		tools = {
			type = "list",
			items = { type = "string" },
			default = { "read", "ls", "bash" },
			desc = "The reviewer's tools (read-only).",
		},
	},
	apply = function(ctx, cfg)
		-- the optional services, read on each call (ck2-interface §14.4); commands is a follower below
		local follow = require("mare_lib").follow
		local svc = { changes = follow(ctx, "changes"), llm = follow(ctx, "llm") }
		local viewer = require("review.viewer").create(ctx, cfg, svc)
		local runner = require("review.runner")
		local run_review = runner.create(ctx, cfg, svc)

		local review = {}
		--- run(target) -> findings | nil, err. target: {kind = "uncommitted"} | {kind = "commit",
		--- sha} | {kind = "base", branch} | {kind = "custom", text}
		function review.run(_, _, target)
			return run_review(target)
		end
		function review.viewer(_, _, only)
			return viewer(only)
		end
		-- a mare.Service (SPEC 3.2, CK-3)
		require("mare_lib").service(ctx, "review", review)

		if cfg.key and cfg.key ~= "" then
			ctx.ui:key(cfg.key, function()
				ctx:spawn(viewer)
			end, "review changes: mare's edits per turn, or git unstaged / staged / last commit")
		end
		-- registered while the optional `commands` service is up (a child fiber on the cordis tree)
		ctx:inject({ "commands" }, function(ctx)
			ctx.commands:register("review", {
				description = "Review code in a read-only session (/review [sha|base <branch>|<instructions>])",
				args = "[sha|commit|base|changes|instructions]",
				auto_execute = true,
				availability = "idle",
				run = function(args)
					ctx:spawn(function()
						local target = runner.parse(args) or runner.pick_target()
						if not target then
							return
						end
						if target.kind == "viewer" then
							viewer(target.only)
							return
						end
						local _, err = run_review(target)
						if err then
							ui.notify("Review: " .. tostring(err), "warning")
						end
					end)
				end,
			})
		end)
	end,
}
