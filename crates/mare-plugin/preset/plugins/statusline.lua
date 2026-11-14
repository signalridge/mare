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
	inject = { "ui", "llm" },
	optional = { "usage", "session", "status", "permissions", "commands", "mcp", "compact" },
	config_types = {
		command = { "string", "table" },
		layout = { "string", "table" },
		layout_opts = "table",
		looks = "table",
	},
	config = {
		command = nil, -- string (run via the shell) or argv table
		command_timeout_ms = 1000,
		-- replace the built-in segments instead of adding the command's output to them
		command_replaces = false,
		gauge_width = 6, -- context usage bar cells
		cwd_width = 24, -- working directory cells (longer paths keep their last components)
		cwd_min_terminal_width = 100, -- the directory segment shows from this terminal width on
		changed_files = true, -- `± N`: files `git status` reports changed (refreshed once per turn)
		pr = true, -- the current branch's pull request via `gh pr view` (when gh is installed)
		git_timeout_ms = 3000,
		pr_timeout_ms = 5000,
		-- segments not shown (`/statusline` toggles them and saves the choice in state.json):
		-- mode, model, effort, context, cwd, branch, pr, changes, cost, quota
		hidden = {},
		-- the bar's layout (statusline.looks; a candidate set, the classic bar stays the default):
		-- nil/"classic" | "codex" | "kimi" | "combined" | a name in `looks` | a look table.
		-- `layout_opts` overrides single elements of it (`{ sep = "space", flash = 0 }`) and
		-- `looks` adds or replaces named looks (segments, order and drop priority are data).
		layout = nil,
		layout_opts = nil,
		looks = nil,
		layout_margin = 2, -- cells kept free at the right edge when fitting a layout
	},
	apply = function(ctx, cfg)
		local compact_threshold = require("statusline.compact")
		-- the segment picker (/statusline; Claude Code /statusline, Codex status-line items)
		local SEGMENTS = {
			{ "mode", "permission mode capsule (READ / AUTO / FULL)" },
			{ "model", "model name" },
			{ "effort", "reasoning effort next to the model" },
			{ "context", "context window gauge" },
			{ "cwd", "working directory (wide terminals)" },
			{ "branch", "git branch" },
			{ "pr", "the branch's pull request (gh)" },
			{ "changes", "number of changed files" },
			{ "cost", "session cost" },
			{ "quota", "subscription quota left" },
		}
		local hidden = {}
		local function load_hidden()
			hidden = {}
			for _, n in ipairs(type(cfg.hidden) == "table" and cfg.hidden or {}) do
				hidden[n] = true
			end
			local ok, st = pcall(mare.state.read)
			local saved = ok and type(st) == "table" and st.statusline_hidden
			if type(saved) == "table" then
				hidden = {}
				for _, n in ipairs(saved) do
					hidden[n] = true
				end
			end
		end
		load_hidden()
		local function shown(n)
			return not hidden[n]
		end
		local function git_branch()
			local dir = mare.cwd
			while dir and dir ~= "" do
				local head = mare.fs.read(dir .. "/.git/HEAD")
				if head then
					return string.match(head, "ref: refs/heads/(%S+)") or string.sub(head, 1, 7)
				end
				local gitfile = mare.fs.read(dir .. "/.git")
				if gitfile then
					local gd = string.match(gitfile, "gitdir: (%S+)")
					local h = gd and mare.fs.read(mare.fs.resolve(gd) .. "/HEAD")
					if h then
						return string.match(h, "ref: refs/heads/(%S+)") or string.sub(h, 1, 7)
					end
				end
				-- the parent: Windows paths use `\` (and may mix in `/`), as in context/instructions.lua
				dir = string.match(dir, mare.os == "windows" and "^(.*)[/\\][^/\\]*$" or "^(.*)/[^/]*$")
			end
			return nil
		end
		local branch = git_branch()
		-- background git stats (SPEC §6.8 status bar): nil until the first refresh answers
		local changed = nil -- number of changed files
		local pr = nil -- { number, url } of the branch's pull request
		local pr_branch = nil -- the branch `pr` was looked up for

		local function fmt_k(n)
			if n >= 1e6 then
				return ("%.1fM"):format(n / 1e6)
			end
			if n >= 1000 then
				return ("%dk"):format(math.floor(n / 1000))
			end
			return tostring(n)
		end

		-- Yazi-style status bar (SPEC §6.3.1): left = permission mode capsule, workflow marker,
		-- background jobs; right = model + effort, context gauge, git branch
		-- permission preset (SPEC §5.9): from the permissions plugin; without one (disabled or not
		-- replaced) everything runs with full access, and the capsule says so
		local mode = ctx.permissions and ctx.permissions:preset() or "full-access"
		local workflow = false
		-- nothing is persisted: --no-session, or no `session` service (disabled, or a replacement
		-- that provides none) — the same badge either way
		local ephemeral = (mare.args and mare.args.no_session or not ctx.session) and true or false
		-- a read-only view of a session (locked elsewhere, or damaged): nothing is saved
		local readonly_view = false
		ctx:on("session/changed", function()
			local info = ctx.session and ctx.session:info() or {}
			readonly_view = info.readonly == true
		end)
		-- MCP servers still connecting (the mcp service may be off: then none). Redrawn on the
		-- plugin's own events, never polled.
		local function mcp_connecting()
			local mcp = ctx.mcp
			if not (mcp and mcp.status) then
				return 0
			end
			local ok, st = pcall(mcp.status, mcp)
			local n = 0
			for _, sv in ipairs(ok and st and st.servers or {}) do
				if sv.state == "connecting" then
					n = n + 1
				end
			end
			return n
		end
		for _, ev in ipairs({ "mcp/changed", "mcp/ready", "mcp/error", "mcp/loaded" }) do
			ctx:on(ev, function()
				ctx.ui:invalidate("left")
			end)
		end
		local partial = false
		if ctx.permissions and ctx.permissions._is_partial then
			local ok, current = pcall(function()
				return ctx.permissions:_is_partial()
			end)
			partial = ok and current == true
		end
		local jobs_running = {}
		local MODE_STYLE = {
			["read-only"] = "MareModeReadOnly",
			auto = "MareModeAuto",
			["full-access"] = "MareModeFull",
			custom = "MareModeCustom",
		}
		local MODE_TEXT = { ["read-only"] = "READ", auto = "AUTO", ["full-access"] = "FULL", custom = "CUSTOM" }

		ctx.ui:status("left", {
			align = "left",
			order = 0,
			render = function()
				local segs = {}
				if mode and shown("mode") then
					segs[#segs + 1] = partial
							-- a restriction the backend can't enforce was accepted (Windows default tier)
							and { text = "PARTIAL", style = "MareModeCustom" }
						or {
							-- no permissions plugin: a badge that can't be mistaken for a preset
							text = ctx.permissions and (MODE_TEXT[mode] or string.upper(mode)) or "PERMISSIONS OFF",
							style = MODE_STYLE[mode] or "MareModeCustom",
						}
				end
				-- --no-session or no session service (SPEC §5.1): nothing is persisted and a crash
				-- can't be recovered
				if ephemeral then
					segs[#segs + 1] = { text = "ephemeral", style = "MareWarning" }
				end
				if readonly_view then
					segs[#segs + 1] = { text = "read-only", style = "MareWarning" }
				end
				local connecting = mcp_connecting()
				if connecting > 0 then
					segs[#segs + 1] = { text = "MCP connecting " .. connecting, style = "MareStatus" }
				end
				-- plugins or config files that failed at startup (SPEC §3.3, §3.6): stays until a
				-- full /reload succeeds
				local failed = mare._plugin_failures and mare._plugin_failures() or {}
				if #failed > 0 then
					local text = #failed > 1 and (#failed .. " startup errors")
						or failed[1].kind == "config" and "config error"
						or ("plugin " .. failed[1].plugin .. " failed")
					segs[#segs + 1] = { text = text .. " · /reload", style = "MareWarning" }
				end
				if workflow then
					segs[#segs + 1] = { text = ui.icon("workflow") .. " workflow", style = "MareAccent" }
				end
				local n = 0
				for _ in pairs(jobs_running) do
					n = n + 1
				end
				if n > 0 then
					segs[#segs + 1] = { text = ui.icon("jobs") .. " " .. n, style = "MareStatus" }
				end
				if #segs == 0 then
					return nil
				end
				return ui.Line(ui.Segments(segs, "left"))
			end,
		})

		ctx.ui:status("right", {
			align = "right",
			order = 0,
			render = function()
				local segs = {}
				local m = ctx.llm:current()
				if not m then
					segs[#segs + 1] = { text = "no model · /login", style = "MareWarning" }
				else
					local e = shown("effort") and ctx.llm:effort() or nil
					local text = shown("model") and (m.name or m.id) or ""
					text = text .. ((m.reasoning and e) and ((text ~= "" and " " or "") .. e) or "")
					if text ~= "" then
						segs[#segs + 1] = { text = text, style = "MareMuted" }
					end
					local used = ctx.usage and ctx.usage:context_tokens() or 0
					if m.context_window and used > 0 and shown("context") then
						local frac = used / m.context_window
						local pct = math.floor(frac * 100 + 0.5)
						local color = pct >= 85 and "MareError" or (pct >= 65 and "MareWarning" or "MareStatusDim")
						local text = ("%s %s/%s %d%%"):format(
							ui.Gauge(frac, cfg.gauge_width),
							fmt_k(used),
							fmt_k(m.context_window),
							pct
						)
						-- within 10% of the auto-compaction threshold: say it is coming (SPEC §5.5.1)
						local limit = compact_threshold(ctx.compact, m)
						if limit and used > limit * 0.9 then
							text = text .. " · compacts soon"
							color = "MareWarning"
						end
						segs[#segs + 1] = { text = text, style = color }
					end
				end
				-- the working directory, by the rule shared with the welcome line (`…/uxlab/repo`)
				-- (only on wide terminals: the model, gauge and cost come first)
				if ui.width() >= cfg.cwd_min_terminal_width and shown("cwd") then
					segs[#segs + 1] = { text = ui.display_path(mare.cwd, cfg.cwd_width), style = "MareDim" }
				end
				if branch and shown("branch") then
					segs[#segs + 1] = { text = ui.icon("branch") .. " " .. branch, style = "MareDim" }
				end
				-- the pull request (an OSC 8 link where supported) and the changed-file count
				local extra = {}
				if pr and pr_branch == branch and shown("pr") then
					extra[#extra + 1] = ui.Span(ui.icon("pr") .. " #" .. tostring(pr.number)):hl("MareDim"):link(pr.url)
				end
				if changed and changed > 0 and shown("changes") then
					extra[#extra + 1] = ui.Span(ui.icon("changes") .. " " .. changed):hl("MareDim")
				end
				if #segs == 0 and #extra == 0 then
					return nil
				end
				local line = #segs > 0 and ui.Line(ui.Segments(segs, "right")) or ui.Line({})
				for i, sp in ipairs(extra) do
					if #segs > 0 or i > 1 then
						table.insert(line.spans, ui.Span(" · "):hl("MareSubtle"))
					end
					table.insert(line.spans, sp)
				end
				return line
			end,
		})
		ctx:on("permission/changed", function(ev)
			mode = type(ev) == "table" and (ev.preset or ev.mode) or ev
			partial = type(ev) == "table" and ev.partial == true
			local permissions = ctx:inject("permissions")
			if permissions and permissions._is_partial then
				local ok, current = pcall(function()
					return permissions:_is_partial()
				end)
				if ok then
					partial = current == true
				end
			end
			ctx.ui:invalidate("left")
		end)
		if not ctx.permissions then
			-- disabled or removed in init.lua: a prominent warning on every launch (SPEC §5.9), in the
			-- TUI and on stderr for headless / RPC runs
			ctx:on("app/ready", function()
				local policy = mare.proc.sandbox.current()
				local WARN = policy
						and ("Built-in permissions service is off: sandbox %s is active; built-in approvals are unavailable. Other policy hooks may apply."):format(
							tostring(policy.level or "custom")
						)
					or "Built-in permissions service is off: no session sandbox is set and built-in approvals are unavailable. Other policy hooks may apply."
				if ui.connected() then
					ui.notify(WARN, "error")
				else
					io.stderr:write("mare: warning: " .. WARN .. "\n")
				end
			end)
		end
		ctx:on("workflow/changed", function(ev)
			workflow = type(ev) == "table" and ev.enabled == true
			ctx.ui:invalidate("left")
		end)
		ctx:on("jobs/changed", function(ev)
			local j = ev and ev.job
			if j and j.id then
				jobs_running[j.id] = j.status == "running" and true or nil
				ctx.ui:invalidate("left")
			end
		end)

		-- peer methods explicitly opened with `mare.o.peer = { allow = {...} }` (SPEC §5.11): other
		-- sessions can call them, so they're always visible
		local function peer_allow()
			local p = (mare.o and mare.o.peer) or (mare.config and mare.config.peer) or nil
			local a = type(p) == "table" and p.allow or nil
			return type(a) == "table" and #a > 0 and a or nil
		end
		ctx.ui:status("peer-allow", {
			align = "right",
			order = 15,
			render = function()
				local a = peer_allow()
				if not a then
					return nil
				end
				return ui.Line({ ui.Span("peer: " .. table.concat(a, ",")):hl("MareWarning") })
			end,
		})
		ctx:on("option/changed", function(ev)
			if type(ev) == "table" and ev.name == "peer" then
				ctx.ui:invalidate("peer-allow")
			end
		end)

		ctx.ui:status("cost", {
			align = "right",
			order = 10,
			render = function()
				local t = ctx.usage and ctx.usage:totals()
				if not t or t.cost <= 0 or not shown("cost") then
					return nil
				end
				return ui.Line({ ui.Span(("$%.2f"):format(t.cost)):hl("MareDim") })
			end,
		})

		-- subscription quota (Codex rate_limits.rs headers): remaining % per window, the weekly one
		-- labelled "wk", the short one by its hours
		local limits
		local function window_label(w)
			local m = w.window_minutes
			if not m then
				return nil
			end
			if m >= 7 * 24 * 60 - 60 then
				return "wk"
			end
			if m >= 24 * 60 then
				return ("%dd"):format(math.floor(m / 1440 + 0.5))
			end
			return ("%dh"):format(math.max(1, math.floor(m / 60 + 0.5)))
		end
		-- "wk 40% · 5h 80% left", low? (nil when nothing is known)
		local function quota_text()
			if not limits then
				return nil
			end
			local parts = {}
			for _, key in ipairs({ "primary", "secondary" }) do
				local w = limits[key]
				if w and w.used_percent then
					local left = math.max(0, 100 - w.used_percent)
					local label = window_label(w)
					parts[#parts + 1] = ("%s%d%%"):format(label and (label .. " ") or "", math.floor(left + 0.5))
				end
			end
			if #parts == 0 then
				return nil
			end
			local low = false
			for _, key in ipairs({ "primary", "secondary" }) do
				local w = limits[key]
				if w and w.used_percent and w.used_percent >= 90 then
					low = true
				end
			end
			return table.concat(parts, " · ") .. " left", low
		end
		ctx.ui:status("quota", {
			align = "right",
			order = 5,
			render = function()
				local text, low = quota_text()
				if not text or not shown("quota") then
					return nil
				end
				return ui.Line({ ui.Span(text):hl(low and "MareWarning" or "MareDim") })
			end,
		})
		ctx:on("llm/rate-limits", function(ev)
			limits = ev and ev.limits
			ctx.ui:invalidate("quota")
			ctx.ui:invalidate("right")
		end)

		local external = nil -- last output line of the external command
		local running = false
		local function run_external()
			if not cfg.command or running then
				return
			end
			running = true
			ctx:spawn(function()
				local m = ctx.llm:current()
				local used = ctx.usage and ctx.usage:context_tokens() or 0
				local window = m and m.context_window or nil
				local info = ctx.session and ctx.session:info() or {}
				local totals = ctx.usage and ctx.usage:totals() or {}
				local payload = mare.json.encode({
					session_id = info.id,
					transcript_path = info.path,
					cwd = mare.cwd,
					width = mare.ui.width and mare.ui.width() or nil,
					model = m and { id = m.id, name = m.name, ref = m.ref } or nil,
					context = {
						used = used,
						window = window,
						percent = window and window > 0 and math.floor(used * 100 / window) or nil,
					},
					cost = totals.cost,
					git_branch = branch,
					-- the unified agent state (SPEC §5.10): state, message, session, seq
					status = ctx.status and ctx.status:get() or nil,
				})
				local cmd, args
				if type(cfg.command) == "table" then
					cmd, args = cfg.command[1], { table.unpack(cfg.command, 2) }
				else
					cmd, args = "sh", { "-c", cfg.command }
				end
				local ok, r = pcall(mare.proc.run, {
					cmd = cmd,
					args = args,
					input = payload,
					timeout_ms = cfg.command_timeout_ms,
					max_output = 4096,
				})
				running = false
				if ok and r and not r.timed_out and r.code == 0 then
					local line = string.match(r.stdout or "", "^([^\n]*)") or ""
					external = mare.text.sanitize(line)
					ctx.ui:invalidate("external")
				end
			end)
		end
		if cfg.command then
			ctx.ui:status("external", {
				align = "left",
				order = 100,
				render = function()
					if not external or external == "" then
						return nil
					end
					return ui.Line({ ui.Span(external):hl("MareStatus") })
				end,
			})
			if cfg.command_replaces then
				for _, id in ipairs({ "left", "right", "cost", "quota" }) do
					ctx.ui:status(id, { render = function() end })
				end
			end
			ctx:on("app/ready", run_external)
		end

		local function invalidate_all()
			for _, id in ipairs({ "left", "right", "cost", "quota" }) do
				ctx.ui:invalidate(id)
			end
		end
		if ctx.commands then
			ctx.commands:register("statusline", {
				description = "Choose the status bar's segments (saved)",
				run = function()
					ctx:spawn(function()
						local at = 1
						while true do
							local items = {}
							for i, sg in ipairs(SEGMENTS) do
								items[i] = { label = (shown(sg[1]) and "[x] " or "[ ] ") .. sg[1], detail = sg[2] }
							end
							local i = ui.select({
								title = "Status bar segments (Enter toggles, Esc closes)",
								items = items,
								selected = at,
							})
							if not i then
								break
							end
							at = i
							local n = SEGMENTS[i][1]
							hidden[n] = not hidden[n] or nil
							local list = {}
							for _, sg in ipairs(SEGMENTS) do
								if hidden[sg[1]] then
									list[#list + 1] = sg[1]
								end
							end
							require("mare_lib").save_state(ctx, "statusline_hidden", list, true)
							invalidate_all()
						end
					end)
				end,
			})
		end

		local function refresh()
			for _, id in ipairs({ "right", "cost" }) do
				ctx.ui:invalidate(id)
			end
			run_external()
		end
		ctx:on("llm/model-changed", refresh)
		ctx:on("llm/providers-changed", refresh)
		ctx:on("usage/changed", refresh)
		ctx:on("status/changed", run_external)
		-- git stats in the background (a coroutine awaiting the processes): one refresh at a
		-- time; the bar keeps the last result meanwhile
		local refreshing = false
		local function refresh_git()
			if refreshing or not branch or not ui.connected() then
				return
			end
			refreshing = true
			ctx:spawn(function()
				local dirty = false
				if cfg.changed_files then
					local ok, r = pcall(mare.proc.run, {
						cmd = "git",
						args = { "status", "--porcelain=v1", "--untracked-files=normal" },
						timeout_ms = cfg.git_timeout_ms,
						max_output = 1024 * 1024,
					})
					if ok and r and r.code == 0 and not r.timed_out then
						local n = 0
						for _ in string.gmatch(r.stdout or "", "[^\n]+") do
							n = n + 1
						end
						dirty = dirty or n ~= changed
						changed = n
					end
				end
				-- the pull request only when the branch changed (gh asks GitHub)
				if cfg.pr and pr_branch ~= branch and mare.proc.which and mare.proc.which("gh") then
					local looked = branch
					local ok, r = pcall(mare.proc.run, {
						cmd = "gh",
						args = { "pr", "view", "--json", "number,url" },
						timeout_ms = cfg.pr_timeout_ms,
						max_output = 64 * 1024,
					})
					local found = nil
					if ok and r and r.code == 0 and not r.timed_out then
						local okj, j = pcall(mare.json.decode, r.stdout or "")
						if okj and type(j) == "table" and j.number then
							found = { number = j.number, url = j.url }
						end
					end
					pr, pr_branch = found, looked
					dirty = true
				end
				refreshing = false
				if dirty then
					ctx.ui:invalidate("right")
				end
			end)
		end
		ctx:on("app/ready", refresh_git)
		ctx:on("agent/end", function()
			run_external()
			local b = git_branch()
			if b ~= branch then
				branch = b
				ctx.ui:invalidate("right")
			end
			refresh_git()
		end)

		-- a layout other than the classic bar (statusline.looks): the same state, read through
		-- this probe, drawn by statusline.layout
		local look = require("statusline.looks").resolve(cfg)
		if look then
			require("statusline.layout").install(ctx, cfg, {
				shown = shown,
				fmt_k = fmt_k,
				MODE_TEXT = MODE_TEXT,
				MODE_STYLE = MODE_STYLE,
				mode = function()
					return ctx.permissions and mode or "full-access", partial
				end,
				ephemeral = function()
					return ephemeral
				end,
				readonly = function()
					return readonly_view
				end,
				mcp_connecting = mcp_connecting,
				jobs = function()
					local n = 0
					for _ in pairs(jobs_running) do
						n = n + 1
					end
					return n
				end,
				branch = function()
					return branch
				end,
				changed = function()
					return changed
				end,
				pr = function()
					return pr_branch == branch and pr or nil
				end,
				quota = quota_text,
			}, look)
		end
	end,
}
