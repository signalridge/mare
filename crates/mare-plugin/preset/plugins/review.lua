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

-- Codex templates/review/rubric.md, condensed; Markdown output instead of Codex's JSON schema
local RUBRIC = [[# Review guidelines

You are acting as a reviewer for a proposed code change made by another engineer. You are in a
read-only session: inspect files and run read-only commands (git diff, git show, grep, tests that
don't write) but never modify anything.

Flag an issue only when:
1. It meaningfully impacts the accuracy, performance, security, or maintainability of the code.
2. It is discrete and actionable (not a general issue with the codebase).
3. Fixing it doesn't demand more rigor than the rest of the codebase has.
4. It was introduced by the change (pre-existing bugs are not flagged).
5. The author would likely fix it if made aware of it.
6. It doesn't rely on unstated assumptions about the codebase or the author's intent.
7. You can point at the parts of the code that are provably affected (no speculation).
8. It is clearly not an intentional change by the author.

For each finding write a short comment: why it is a bug, how severe it is and in which scenarios
or inputs it shows; one paragraph, matter-of-fact, no code chunks longer than 3 lines, no
flattery. Ignore trivial style unless it obscures meaning or violates documented standards.
Project instruction files (AGENTS.md and the like) that apply to the changed files take
precedence over these general guidelines; cite the rule when a finding relies on one.

Output all findings the author would fix; if there are none, say so — don't invent findings.

## Output format (Markdown)

For each finding, most severe first:

### [P0|P1|P2|P3] <imperative title, at most 80 characters>
`<file>:<line or range>` — <one-paragraph explanation>

P0: drop everything (universal, blocking). P1: urgent. P2: normal. P3: nice to have.

End with one line: **Overall: correct** or **Overall: incorrect** (whether existing code and tests
keep working and the change is free of blocking bugs; ignore non-blocking nits).
]]

-- Codex review_request.rs target prompts
local UNCOMMITTED_PROMPT =
	"Review the current code changes (staged, unstaged, and untracked files) and provide prioritized findings."
local BASE_PROMPT = "Review the code changes against the base branch '%s'. The merge base commit for this "
	.. "comparison is %s. Run `git diff %s` to inspect the changes relative to %s. Provide prioritized, "
	.. "actionable findings."
local COMMIT_PROMPT = "Review the code changes introduced by commit %s%s. Provide prioritized, actionable findings."

return {
	name = "review",
	provide = { "review" },
	inject = { "ui" },
	optional = { "session", "commands", "changes", "llm" },
	config = {
		key = "<C-r>",
		-- diffs longer than this many lines start collapsed
		collapse_lines = 400,
		scopes = { "turns", "unstaged", "staged", "committed" },
		-- /review: the diff included in the reviewer's prompt is cut at this many bytes (the
		-- reviewer can still run git itself)
		prompt_diff_bytes = 120 * 1024,
		-- untracked files: at most this many, each at most `untracked_file_bytes`
		untracked_files = 50,
		untracked_file_bytes = 256 * 1024,
		-- the reviewer's tools (read-only; bash runs under the read-only preset's sandbox)
		tools = { "read", "ls", "bash" },
	},
	apply = function(ctx, cfg)
		-- diffs in the one format split_files reads, whatever the user's git config says
		-- (an external diff tool, mnemonic or no prefixes, color)
		local DIFF_OPTS = { "--no-color", "--no-ext-diff", "--src-prefix=a/", "--dst-prefix=b/" }
		local function git(args, ok_codes)
			if args[1] == "diff" or args[1] == "show" then
				local a2 = { args[1] }
				for _, o in ipairs(DIFF_OPTS) do
					a2[#a2 + 1] = o
				end
				for i = 2, #args do
					if args[i] ~= "--no-color" then
						a2[#a2 + 1] = args[i]
					end
				end
				args = a2
			end
			local r = mare.proc.run({ cmd = "git", args = args, max_output = 8 * 1024 * 1024, timeout_ms = 10000 })
			if r.code ~= 0 and not (ok_codes and ok_codes[r.code]) then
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
			if f.missing then
				return ui.Lines({
					head,
					ui.Line({ ui.Span("  (no backup: too large, a link, or trimmed)"):hl("MareDim") }),
				})
			end
			if collapsed(f, only) then
				return ui.Lines({
					head,
					ui.Line({ ui.Span("  (collapsed — /review changes " .. f.path .. " to show)"):hl("MareDim") }),
				})
			end
			local body = f.unified and ui.Diff({ unified = f.text })
				or ui.Diff({ old = f.old or "", new = f.new or "", path = f.path })
			return ui.Lines({ head, body, ui.Gap and ui.Gap(1) or ui.Line({}) })
		end

		local function relpath(p)
			if string.sub(p, 1, #mare.cwd + 1) == mare.cwd .. "/" then
				return string.sub(p, #mare.cwd + 2)
			end
			return p
		end

		--- the journal's turns, each file's own change in that turn (changes:diffs())
		local function journal_turns()
			local ch = ctx.changes
			if not ch then
				return nil, "the changes plugin is off"
			end
			local list = ch:diffs()
			for _, t in ipairs(list) do
				for _, f in ipairs(t.files) do
					f.path = relpath(f.path)
					f.adds, f.dels = f.adds or 0, f.dels or 0
				end
			end
			return list
		end

		local function gather(scope)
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

		local function show_files(title_scope, files, only, notes)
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
				ui.notify(("No changes (%s)"):format(title_scope))
				return
			end
			local nodes, ta, td = {}, 0, 0
			for _, n in ipairs(notes or {}) do
				nodes[#nodes + 1] = n
			end
			for _, f in ipairs(files) do
				ta, td = ta + f.adds, td + f.dels
				nodes[#nodes + 1] = file_node(f, only)
			end
			local title = ("Changes · %s · %d file%s +%d −%d"):format(
				title_scope,
				#files,
				#files == 1 and "" or "s",
				ta,
				td
			)
			mare.ui.overlay(title, ui.Lines(nodes))
		end

		local function show_turn(t, only)
			local notes = {}
			if t.shell then
				notes[1] = ui.Line({
					ui.Span("Shell commands ran in this turn: other changes may not be recorded"):hl("MareWarning"),
				})
			end
			show_files("turn “" .. t.label .. "”", t.files, only, notes)
		end

		--- every turn, newest first, each file's change within its turn
		local function show_all_turns(list, only)
			local files, notes = {}, {}
			for i = #list, 1, -1 do
				for _, f in ipairs(list[i].files) do
					local f2 = table.copy(f)
					f2.path = f.path .. "  (" .. list[i].label .. ")"
					files[#files + 1] = f2
				end
			end
			show_files("this session, per turn", files, only, notes)
		end

		--- pick a turn or a git scope, then show it (the picker remembers the last choice)
		local last = nil
		local DETAIL = { unstaged = "git diff", staged = "git diff --cached", committed = "last commit (HEAD)" }
		local function viewer(only)
			local items, acts = {}, {}
			local list = {}
			if table.find(cfg.scopes, "turns") or table.find(cfg.scopes, "session") then
				list = journal_turns() or {}
				if #list > 0 then
					items[#items + 1] = { label = "mare's edits, per turn", header = true }
					for i = #list, 1, -1 do
						local t = list[i]
						items[#items + 1] = {
							label = "Turn: " .. t.label,
							detail = ("%d file%s%s"):format(
								#t.files,
								#t.files == 1 and "" or "s",
								t.shell and " · ran shell commands" or ""
							),
						}
						acts[#items] = { turn = t, key = "turn:" .. t.turn }
					end
					if #list > 1 then
						items[#items + 1] = { label = "All turns", detail = #list .. " turns, newest first" }
						acts[#items] = { all = true, key = "all" }
					end
				end
			end
			local git_header = false
			for _, s in ipairs(cfg.scopes) do
				if DETAIL[s] then
					if not git_header then
						items[#items + 1] = { label = "git", header = true }
						git_header = true
					end
					items[#items + 1] = { label = s, detail = DETAIL[s] }
					acts[#items] = { scope = s, key = s }
				end
			end
			local sel
			for i, a in pairs(acts) do
				if a.key == last then
					sel = i
				end
			end
			if not sel then
				for i = 1, #items do
					if acts[i] then
						sel = i
						break
					end
				end
			end
			local i = ui.select({ title = "Review changes", items = items, selected = sel })
			local a = i and acts[i]
			if not a then
				return
			end
			last = a.key
			if a.turn then
				show_turn(a.turn, only)
			elseif a.all then
				show_all_turns(list, only)
			else
				local files, err = gather(a.scope)
				if not files then
					ui.notify("review: " .. tostring(err), "warning")
					return
				end
				show_files(a.scope, files, only)
			end
		end

		---------------------------------------------------------------------------------------
		-- /review: the reviewer session
		---------------------------------------------------------------------------------------

		local function cap(text)
			if #text <= cfg.prompt_diff_bytes then
				return text, false
			end
			return mare.text.cut(text, cfg.prompt_diff_bytes), true
		end

		--- staged + unstaged (against HEAD) plus every untracked file as an addition
		local function uncommitted_diff()
			local d = git({ "diff", "--no-color", "HEAD" })
			if not d then
				-- no commit yet: the index and the work tree
				d = (git({ "diff", "--no-color", "--cached" }) or "") .. (git({ "diff", "--no-color" }) or "")
			end
			local list = git({ "ls-files", "--others", "--exclude-standard", "-z" }) or ""
			local parts, n, skipped = { d }, 0, {}
			for p in string.gmatch(list, "([^\0]+)") do
				n = n + 1
				local st = mare.fs.stat(p)
				if n > cfg.untracked_files or (st and st.size and st.size > cfg.untracked_file_bytes) then
					skipped[#skipped + 1] = p
				else
					-- exit code 1 = "there are differences" for --no-index
					local u = git({ "diff", "--no-color", "--no-index", "--", "/dev/null", p }, { [1] = true })
					if u and u ~= "" then
						parts[#parts + 1] = u
					end
				end
			end
			local text = table.concat(parts, "")
			if #skipped > 0 then
				text = text
					.. ("\n# untracked files not included (too many or too large): %s\n"):format(
						table.concat(skipped, ", ")
					)
			end
			return text
		end

		local function short(sha)
			return string.sub(sha, 1, 7)
		end

		--- target → {prompt, hint} | nil, err
		local function resolve(target)
			if target.kind == "uncommitted" then
				local d = uncommitted_diff()
				if not d:find("%S") then
					return nil, "no uncommitted changes to review"
				end
				local body, cut = cap(d)
				return {
					hint = "uncommitted changes",
					prompt = UNCOMMITTED_PROMPT
						.. "\n\nThe diff (staged, unstaged and untracked files)"
						.. (cut and " — cut at the size limit; run git yourself for the rest" or "")
						.. ":\n\n```diff\n"
						.. body
						.. "\n```",
				}
			elseif target.kind == "commit" then
				local sha = git({ "rev-parse", "--verify", "--quiet", target.sha .. "^{commit}" })
				sha = sha and sha:match("%x+")
				if not sha then
					return nil, "no such commit: " .. target.sha
				end
				local title = (git({ "log", "-1", "--format=%s", sha }) or ""):gsub("%s+$", "")
				local d = git({ "show", "--no-color", "--format=", sha }) or ""
				local body, cut = cap(d)
				return {
					hint = "commit " .. short(sha) .. (title ~= "" and (": " .. title) or ""),
					prompt = COMMIT_PROMPT:format(sha, title ~= "" and (' ("' .. title .. '")') or "")
						.. "\n\nThe commit's diff"
						.. (cut and " (cut at the size limit; use `git show` for the rest)" or "")
						.. ":\n\n```diff\n"
						.. body
						.. "\n```",
				}
			elseif target.kind == "base" then
				local mb = git({ "merge-base", "HEAD", target.branch })
				mb = mb and mb:match("%x+")
				if not mb then
					return nil, "no merge base with " .. target.branch
				end
				local d = git({ "diff", "--no-color", mb }) or ""
				if not d:find("%S") then
					return nil, "no changes against " .. target.branch
				end
				local body, cut = cap(d)
				return {
					hint = "changes against '" .. target.branch .. "'",
					prompt = BASE_PROMPT:format(target.branch, mb, mb, target.branch)
						.. "\n\nThe diff"
						.. (cut and " (cut at the size limit)" or "")
						.. ":\n\n```diff\n"
						.. body
						.. "\n```",
				}
			elseif target.kind == "custom" then
				local text = string.match(target.text or "", "^%s*(.-)%s*$")
				if text == "" then
					return nil, "review instructions can't be empty"
				end
				return { hint = mare.text.trunc_width(text, 60), prompt = text }
			end
			return nil, "unknown review target"
		end

		local running = nil -- the reviewer's handle while it runs (one at a time)

		--- run the reviewer → its findings (Markdown) | nil, err. Shown in the transcript; emits
		--- review/done {target, hint, text, error}
		local function run_review(target)
			if running then
				return nil, "a review is already running"
			end
			local req, err = resolve(target)
			if not req then
				return nil, err
			end
			local m = ctx.llm and ctx.llm:current()
			if not m then
				return nil, "no model — /login, then /model"
			end
			local handle
			local ok, serr = pcall(function()
				handle = mare.agent.spawn({
					prompt = req.prompt,
					system = RUBRIC,
					model = m.ref,
					effort = ctx.llm:effort(),
					tools = cfg.tools,
					label = "review",
					-- read-only preset, with the permissions plugin on even when it's off here
					config = { permission = "read-only", plugins = { permissions = { enabled = true } } },
				})
			end)
			if not ok then
				return nil, "couldn't start the reviewer: " .. tostring(serr)
			end
			running = handle
			if ui.connected() then
				mare.ui.working("Reviewing " .. req.hint, "read-only session · Esc stops it")
			end
			local res = handle:wait()
			running = nil
			if ui.connected() then
				mare.ui.working(nil)
			end
			local text = res and res.text or ""
			local rerr = res and res.error or (res == nil and "no result" or nil)
			ctx:emit("review/done", { target = target, hint = req.hint, text = text, error = rerr })
			if rerr and not text:find("%S") then
				return nil, rerr
			end
			if ui.connected() then
				local id = mare.ui.push("info", {
					node = ui.Lines({
						ui.Line({
							ui.Span("◆ "):hl("MareMark"),
							ui.Span("Review · " .. req.hint):hl("MareHeading"),
							ui.Span("  (read-only session; not added to the conversation)"):hl("MareDim"),
						}),
						ui.Markdown(text ~= "" and text or "_The reviewer returned nothing._"),
					}),
				})
				mare.ui.finish(id)
			else
				print(text)
			end
			return text
		end

		-- Esc / Ctrl+C stop a running review (before the ui plugin's interrupt handling)
		ctx:on("key/interrupt", function(ev)
			if running then
				pcall(running.cancel, running)
				if type(ev) == "table" then
					ev.handled = true
				end
			end
		end, { priority = 20 })

		local function branches()
			local out = {}
			for l in string.gmatch(git({ "branch", "--format=%(refname:short)" }) or "", "[^\n]+") do
				out[#out + 1] = l
			end
			return out
		end

		--- `/review` with no arguments: the target picker (Codex review presets)
		local function pick_target()
			local items = {
				{ label = "Uncommitted changes", detail = "staged, unstaged and untracked files" },
				{ label = "A commit", detail = "pick from the recent commits" },
				{ label = "Against a base branch", detail = "what merging this branch would bring" },
				{ label = "Custom instructions", detail = "describe what to review" },
				{ label = "Browse changes", detail = "the change viewer (Ctrl+R)" },
			}
			local i = ui.select({ title = "Review", items = items })
			if i == 1 then
				return { kind = "uncommitted" }
			elseif i == 2 then
				local log = git({ "log", "-30", "--format=%H%x09%s" }) or ""
				local shas, its = {}, {}
				for sha, subj in string.gmatch(log, "(%x+)\t([^\n]*)") do
					shas[#shas + 1] = sha
					its[#its + 1] = { label = short(sha), detail = subj }
				end
				if #its == 0 then
					ui.notify("No commits", "info")
					return nil
				end
				local j = ui.select({ title = "Review a commit", items = its })
				return j and { kind = "commit", sha = shas[j] } or nil
			elseif i == 3 then
				local bs = branches()
				if #bs == 0 then
					ui.notify("No branches", "info")
					return nil
				end
				local j = ui.select({ title = "Base branch", items = bs })
				return j and { kind = "base", branch = bs[j] } or nil
			elseif i == 4 then
				local text =
					ui.input({ title = "Review instructions", placeholder = "e.g. check error handling in src/net" })
				return text and text ~= "" and { kind = "custom", text = text } or nil
			elseif i == 5 then
				return { kind = "viewer" }
			end
			return nil
		end

		--- `/review` arguments → target
		local function parse(args)
			if args == "" then
				return nil
			end
			local word, rest = string.match(args, "^(%S+)%s*(.-)$")
			if word == "uncommitted" and rest == "" then
				return { kind = "uncommitted" }
			elseif word == "commit" then
				return { kind = "commit", sha = rest ~= "" and rest or "HEAD" }
			elseif word == "base" then
				local b = rest
				if b == "" then
					b = (git({ "rev-parse", "--abbrev-ref", "origin/HEAD" }) or ""):match("^origin/(%S+)") or "main"
				end
				return { kind = "base", branch = b }
			elseif word == "changes" then
				return { kind = "viewer", only = rest ~= "" and rest or nil }
			elseif rest == "" and string.match(word, "^%x+$") and #word >= 7 and #word <= 40 then
				return { kind = "commit", sha = word }
			end
			return { kind = "custom", text = args }
		end

		local review = {}
		--- run(target) -> findings | nil, err. target: {kind = "uncommitted"} | {kind = "commit",
		--- sha} | {kind = "base", branch} | {kind = "custom", text}
		function review.run(_, _, target)
			return run_review(target)
		end
		function review.viewer(_, _, only)
			return viewer(only)
		end
		ctx:provide("review", review)

		if cfg.key and cfg.key ~= "" then
			ctx.ui:key(cfg.key, function()
				ctx:spawn(viewer)
			end, "review changes: mare's edits per turn, or git unstaged / staged / last commit")
		end
		if ctx.commands then
			ctx.commands:register("review", {
				description = "Review code in a read-only session (/review [sha|base <branch>|<instructions>])",
				args = "[sha|commit|base|changes|instructions]",
				auto_execute = true,
				availability = "idle",
				run = function(args)
					ctx:spawn(function()
						local target = parse(args) or pick_target()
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
		end
	end,
}
