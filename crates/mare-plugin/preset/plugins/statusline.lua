-- statusline: mode capsule · workflow · jobs | model · effort · context gauge · cwd · git branch ·
-- pull request · changed files · cost
--
-- Git stats (changed files, the branch's pull request via `gh`) refresh in the background once at
-- startup and after every turn; the status bar shows the last result and never waits for git.
--
-- External command (Claude Code `statusLine`): mare.plugin("statusline", { command = "~/bin/sl" })
-- runs the command with a JSON object on stdin — session_id, transcript_path, cwd, width, model
-- {id, name, ref}, context {used, window, percent}, cost — and shows its first output line.
-- It reruns after each turn / model change, with a timeout; failures keep the last output.
return {
	name = "statusline",
	-- in the minimal plugin set (`plugins.preset = "minimal"`, SPEC §5.8.2)
	tags = { "minimal" },
	-- stays in the transition layer until ck3/commands lands: its /statusline command registers on
	-- the commands service, which is not a mare.Service on this base yet (a native caller would not
	-- pass the old explicit caller)
	inject = { "ui", "llm" },
	config_schema = {
		command = {
			type = { "string", "table" },
			desc = "Command (string, run via the shell, or argv table) whose output joins the bar.",
		},
		command_timeout_ms = { type = "integer", default = 1000, desc = "Timeout of `command`." },
		command_replaces = {
			type = "boolean",
			default = false,
			desc = "Replace the built-in segments instead of adding the command's output to them.",
		},
		gauge_width = { type = "integer", default = 6, desc = "Cells of the context usage bar." },
		cwd_width = {
			type = "integer",
			default = 24,
			desc = "Cells of the working directory (longer paths keep their last components).",
		},
		cwd_min_terminal_width = {
			type = "integer",
			default = 100,
			desc = "The directory segment shows from this terminal width on.",
		},
		changed_files = {
			type = "boolean",
			default = true,
			desc = "Show `± N`: files `git status` reports changed (refreshed once per turn).",
		},
		pr = {
			type = "boolean",
			default = true,
			desc = "Show the current branch's pull request via `gh pr view` (when gh is installed).",
		},
		git_timeout_ms = { type = "integer", default = 3000, desc = "Timeout of git queries." },
		pr_timeout_ms = { type = "integer", default = 5000, desc = "Timeout of the pull request query." },
		-- segments not shown (`/statusline` toggles them and saves the choice in state.json):
		-- mode, model, effort, context, cwd, branch, pr, changes, cost, quota
		hidden = { type = "list", items = { type = "string" }, default = {}, desc = "Segments not shown." },
		-- the bar's layout (statusline.looks; a candidate set, the classic bar stays the default):
		-- nil/"classic" | "codex" | "kimi" | "combined" | a name in `looks` | a look table.
		-- `layout_opts` overrides single elements of it (`{ sep = "space", flash = 0 }`) and
		-- `looks` adds or replaces named looks (segments, order and drop priority are data).
		layout = {
			type = { "string", "table" },
			desc = "The bar's layout: a built-in look, a name in `looks`, or a look table.",
		},
		layout_opts = { type = "map", desc = "Overrides single elements of the layout." },
		looks = { type = "map", desc = "Adds or replaces named looks." },
		layout_margin = {
			type = "integer",
			default = 2,
			desc = "Cells kept free at the right edge when fitting a layout.",
		},
	},
	apply = function(ctx, cfg)
		local git = require("statusline.git")
		local S = {
			shown = require("statusline.visibility").setup(ctx, cfg),
			-- permissions and session are optional: their state is read when each comes up
			-- (ctx:inject below), since on the cordis tree they may start after this plugin
			mode = "full-access",
			partial = false,
			workflow = false,
			ephemeral = true,
			readonly_view = false,
			jobs_running = {},
			limits = nil,
		}
		ctx:inject({ "permissions" }, function(c)
			local permissions = c.permissions
			S.mode = permissions:preset() or "full-access"
			if permissions.is_partial then
				local ok, current = pcall(function()
					return permissions:is_partial()
				end)
				S.partial = ok and current == true
			end
			ctx.ui:invalidate("left")
		end)
		ctx:inject({ "session" }, function()
			S.ephemeral = (mare.args and mare.args.no_session) and true or false
			ctx.ui:invalidate("left")
		end)
		local refresh_git = git.setup(ctx, cfg, S)
		local helpers = require("statusline.bars").setup(ctx, cfg, S)
		local run_external = require("statusline.external").setup(ctx, cfg, S)

		local function refresh()
			for _, id in ipairs({ "right", "cost" }) do
				ctx.ui:invalidate(id)
			end
			run_external()
		end
		-- the local channel while statusline is in the transition layer (§14.12 ②: on goes native)
		ctx:on_local("llm/model-changed", refresh)
		ctx:on("llm/providers-changed", refresh)
		ctx:on("usage/changed", refresh)
		ctx:on("agent/end", function()
			run_external()
			local b = git.branch()
			if b ~= S.branch then
				S.branch = b
				ctx.ui:invalidate("right")
			end
			refresh_git()
		end)

		local look = require("statusline.looks").resolve(cfg)
		if look then
			require("statusline.layout").install(ctx, cfg, {
				shown = S.shown,
				fmt_k = helpers.fmt_k,
				MODE_TEXT = helpers.MODE_TEXT,
				MODE_STYLE = helpers.MODE_STYLE,
				mode = function()
					return ctx:get("permissions") and S.mode or "full-access", S.partial
				end,
				ephemeral = function()
					return S.ephemeral
				end,
				readonly = function()
					return S.readonly_view
				end,
				mcp_connecting = helpers.mcp_connecting,
				jobs = helpers.count_jobs,
				branch = function()
					return S.branch
				end,
				changed = function()
					return S.changed
				end,
				pr = function()
					return S.pr_branch == S.branch and S.pr or nil
				end,
				quota = helpers.quota_text,
			}, look)
		end
	end,
}
