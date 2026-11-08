-- review: change-review page (Cursor Ctrl+R). Scope: this session's edits, unstaged, staged or
-- the last commit. Word-level diffs come from the core diff renderer; lockfiles and huge diffs
-- start collapsed (`/review <path>` shows one file in full).

local LOCKFILES = {
	["Cargo.lock"] = true,
	["package-lock.json"] = true,
	["yarn.lock"] = true,
	["pnpm-lock.yaml"] = true,
	["bun.lockb"] = true,
	["go.sum"] = true,
	["uv.lock"] = true,
	["poetry.lock"] = true,
	["Pipfile.lock"] = true,
	["flake.lock"] = true,
	["Gemfile.lock"] = true,
	["composer.lock"] = true,
}

return {
	name = "review",
	inject = { "ui" },
	optional = { "session", "commands" },
	config = {
		key = "<C-r>",
		-- diffs longer than this many lines start collapsed
		collapse_lines = 400,
		scopes = { "session", "unstaged", "staged", "committed" },
	},
	apply = function(ctx, cfg)
		local function git(args)
			local r = mare.proc.run({ cmd = "git", args = args, max_output = 8 * 1024 * 1024, timeout_ms = 10000 })
			if r.code ~= 0 then
				return nil, (r.stderr ~= "" and r.stderr or r.stdout)
			end
			return r.stdout
		end

		--- split `git diff` output per file: { {path, text, adds, dels} }
		local function split_files(diff)
			local files, cur = {}, nil
			for line in string.gmatch(diff .. "\n", "(.-)\n") do
				local p = string.match(line, "^diff %-%-git a/.- b/(.+)$")
				if p then
					cur = { path = p, lines = { line }, adds = 0, dels = 0 }
					files[#files + 1] = cur
				elseif cur then
					cur.lines[#cur.lines + 1] = line
					if string.find(line, "^%+") and not string.find(line, "^%+%+%+") then
						cur.adds = cur.adds + 1
					elseif string.find(line, "^%-") and not string.find(line, "^%-%-%-") then
						cur.dels = cur.dels + 1
					end
				end
			end
			for _, f in ipairs(files) do
				f.text = table.concat(f.lines, "\n")
				f.lines = nil
			end
			return files
		end

		local function collapsed(f, only)
			if only then
				return false
			end
			local base = string.match(f.path, "([^/]+)$") or f.path
			return LOCKFILES[base] or (f.adds + f.dels) > cfg.collapse_lines
		end

		local function file_node(f, only)
			local head = ui.Line({
				ui.Span(f.path):hl("MareHeading"),
				ui.Span(("  +%d"):format(f.adds)):hl("MareDiffAddText"),
				ui.Span((" −%d"):format(f.dels)):hl("MareDiffDeleteText"),
			})
			if collapsed(f, only) then
				return ui.Lines({
					head,
					ui.Line({ ui.Span("  (collapsed — /review " .. f.path .. " to show)"):hl("MareDim") }),
				})
			end
			local body = f.unified and ui.Diff({ unified = f.text })
				or ui.Diff({ old = f.old or "", new = f.new or "", path = f.path })
			return ui.Lines({ head, body, ui.Gap and ui.Gap(1) or ui.Line({}) })
		end

		local function gather(scope)
			if scope == "session" then
				if not ctx.session or not ctx.session.file_changes then
					return nil, "no session"
				end
				local out = {}
				for _, c in ipairs(ctx.session:file_changes()) do
					local rel = c.path
					if string.sub(rel, 1, #mare.cwd + 1) == mare.cwd .. "/" then
						rel = string.sub(rel, #mare.cwd + 2)
					end
					local f = { path = rel, old = c.old or "", new = c.new or "", adds = 0, dels = 0 }
					f.adds, f.dels = mare.text.diff_stats(f.old, f.new)
					out[#out + 1] = f
				end
				return out
			end
			local args = ({
				unstaged = { "diff", "--no-color" },
				staged = { "diff", "--no-color", "--cached" },
				committed = { "show", "--no-color", "--format=", "HEAD" },
			})[scope]
			local d, err = git(args)
			if not d then
				return nil, err
			end
			local files = split_files(d)
			for _, f in ipairs(files) do
				f.unified = true
			end
			return files
		end

		local function show(scope, only)
			local files, err = gather(scope)
			if not files then
				ui.notify("review: " .. tostring(err), "warning")
				return
			end
			if only then
				local keep = {}
				for _, f in ipairs(files) do
					if f.path == only or string.find(f.path, only, 1, true) then
						keep[#keep + 1] = f
					end
				end
				files = keep
			end
			if #files == 0 then
				ui.notify(("No changes (%s)"):format(scope))
				return
			end
			local nodes, ta, td = {}, 0, 0
			for _, f in ipairs(files) do
				ta, td = ta + f.adds, td + f.dels
				nodes[#nodes + 1] = file_node(f, only)
			end
			local title = ("Changes · %s · %d file%s +%d −%d"):format(
				scope,
				#files,
				#files == 1 and "" or "s",
				ta,
				td
			)
			mare.ui.overlay(title, ui.Lines(nodes))
		end

		--- pick a scope, then show it (the picker remembers the last scope as default)
		local last = 1
		local function review(only)
			local items = {}
			for i, s in ipairs(cfg.scopes) do
				items[i] = {
					label = s,
					detail = ({
						session = "edits made by mare in this session",
						unstaged = "git diff",
						staged = "git diff --cached",
						committed = "last commit (HEAD)",
					})[s],
				}
			end
			local i = ui.select({ title = "Review changes — scope", items = items, selected = last })
			if not i then
				return
			end
			last = i
			show(cfg.scopes[i], only)
		end

		if cfg.key and cfg.key ~= "" then
			ctx.ui:key(cfg.key, function()
				ctx:spawn(review)
			end, "review changes (session / unstaged / staged / committed)")
		end
		if ctx.commands then
			ctx.commands:register("review", {
				description = "Review changes (/review [path])",
				args = "[path]",
				auto_execute = true,
				run = function(args)
					ctx:spawn(function()
						review(args ~= "" and args or nil)
					end)
				end,
			})
		end
	end,
}
