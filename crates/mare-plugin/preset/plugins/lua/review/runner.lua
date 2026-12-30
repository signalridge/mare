-- review.runner: /review target parsing, prompt resolution, and read-only reviewer session;
-- part of the `review` plugin (plugins/review.lua).
local T = mare.i18n.bind("review")
local git = require("review.git")

local M = {}

local function key_for(ctx, action)
	local key = (mare.keymap.hint(action, "editor") or {})[1]
	if not key then
		return nil
	end
	for _, binding in ipairs(ctx.ui:get_keymap("editor").bindings or {}) do
		if binding.key == key then
			return binding.key_label or key
		end
	end
	return key
end

-- Condensed review rubric (Markdown output)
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

-- Review target prompts
local UNCOMMITTED_PROMPT =
	"Review the current code changes (staged, unstaged, and untracked files) and provide prioritized findings."
local BASE_PROMPT = "Review the code changes against the base branch '%s'. The merge base commit for this "
	.. "comparison is %s. Run `git diff %s` to inspect the changes relative to %s. Provide prioritized, "
	.. "actionable findings."
local COMMIT_PROMPT = "Review the code changes introduced by commit %s%s. Provide prioritized, actionable findings."

local function cap(cfg, text)
	if #text <= cfg.prompt_diff_bytes then
		return text, false
	end
	return mare.text.cut(text, cfg.prompt_diff_bytes), true
end

local function list_dir_kinds(dir, cache)
	if cache[dir] == nil then
		local entries, lerr = mare.fs.list(dir, { no_follow = true, filter_denied = true })
		if entries == nil then
			cache[dir] = { err = tostring(lerr or "failed to list directory") }
		else
			local kinds = {}
			for _, e in ipairs(entries) do
				kinds[e.name] = e.kind
			end
			cache[dir] = { kinds = kinds }
		end
	end
	return cache[dir]
end

local function probe_symlink(p, root)
	if mare.os == "windows" then
		return "not_link", nil
	end
	local ok_run, r = pcall(mare.proc.run, {
		cmd = "readlink",
		args = { p },
		cwd = root,
		sandbox = "current",
		max_output = 64 * 1024,
		timeout_ms = 5000,
	})
	if not ok_run then
		return "err", tostring(r)
	end
	if r.timed_out then
		return "err", "readlink timed out"
	end
	if r.cancelled then
		return "err", "readlink cancelled"
	end
	if r.sandbox_failed then
		return "err", r.sandbox_marker or r.sandbox_failed
	end
	if r.sandbox_denied then
		return "err", r.sandbox_marker or ("readlink blocked by sandbox: " .. tostring(r.sandbox_denied))
	end
	if r.code == nil then
		return "err", (r.stderr ~= "" and r.stderr or ("readlink terminated by signal " .. tostring(r.signal)))
	end
	if r.code == 1 and r.stderr == "" then
		return "not_link", nil
	end
	if r.code ~= 0 then
		return "err", (r.stderr ~= "" and r.stderr or ("readlink exited with code " .. tostring(r.code)))
	end
	local target = r.stdout:gsub("\n$", "")
	if target == "" then
		return "err", "empty symlink target for " .. p
	end
	return "link", target
end

local function format_symlink_diff(p, target)
	return ("diff --git a/%s b/%s\nnew file mode 120000\n--- /dev/null\n+++ b/%s\n@@ -0,0 +1 @@\n+%s\n\\ No newline at end of file\n"):format(
		p,
		p,
		p,
		target
	)
end

--- staged + unstaged (against HEAD) plus every untracked file/symlink as an addition
local function uncommitted_diff(cfg)
	local root, root_err = git.repo_root()
	if not root then
		return nil, root_err
	end
	local run_opts = { cwd = root }
	local dropped_bytes = 0
	local function track_meta(meta)
		if type(meta) == "table" and type(meta.dropped) == "number" and meta.dropped > 0 then
			dropped_bytes = dropped_bytes + meta.dropped
		end
	end
	local d
	local head_rev, head_err = git.run(
		{ "rev-parse", "--verify", "--quiet", "HEAD^{commit}" },
		{ [1] = true },
		run_opts
	)
	if head_rev == nil then
		return nil, head_err
	end
	if head_rev:find("%x+") then
		local derr, dmeta
		d, derr, dmeta = git.run({ "diff", "--no-color", "HEAD" }, nil, run_opts)
		if not d then
			return nil, derr
		end
		track_meta(dmeta)
	else
		-- Confirm true unborn HEAD: symbolic-ref points to refs/... AND show-ref confirms that branch
		-- ref does not exist yet (missing = exit 1, empty output); existing broken refs fail loudly.
		local sym, sym_err = git.run({ "symbolic-ref", "-q", "HEAD" }, { [1] = true }, run_opts)
		if sym == nil then
			return nil, sym_err
		end
		local sym_ref = sym:gsub("[\r\n]+$", "")
		if not sym_ref:match("^refs/") then
			return nil, "HEAD does not point to a valid commit or unborn branch"
		end
		local has_ref, ref_err, ref_meta = git.run(
			{ "show-ref", "--verify", "--quiet", sym_ref },
			{ [1] = true },
			run_opts
		)
		if has_ref == nil then
			return nil, ref_err
		end
		-- `show-ref --verify --quiet` prints empty stdout on both code 0 (exists) and code 1 (missing).
		if not ref_meta or ref_meta.code ~= 1 then
			return nil, "HEAD ref `" .. sym_ref .. "` is invalid or unreadable"
		end
		local cached, cerr, cmeta = git.run({ "diff", "--no-color", "--cached" }, nil, run_opts)
		if not cached then
			return nil, cerr
		end
		track_meta(cmeta)
		local work, werr, wmeta = git.run({ "diff", "--no-color" }, nil, run_opts)
		if not work then
			return nil, werr
		end
		track_meta(wmeta)
		d = cached .. work
	end
	local list, lerr, lmeta = git.run({ "ls-files", "--others", "--exclude-standard", "-z" }, nil, run_opts)
	if not list then
		return nil, lerr
	end
	track_meta(lmeta)
	local root_prefix = root:gsub("[/\\]+$", "") .. "/"
	local dir_cache = {}
	local parts, n, skipped, failed = { d }, 0, {}, {}
	local ls_dropped = lmeta and type(lmeta.dropped) == "number" and lmeta.dropped > 0 and lmeta.dropped or 0
	if ls_dropped > 0 then
		-- Truncated NUL-delimited ls-files output contains a mid-stream omission marker and split
		-- path fragments; report incomplete enumeration explicitly without parsing cut fragments.
		failed[#failed + 1] = ("untracked file list truncated at capture limit (%d bytes dropped)"):format(ls_dropped)
	else
		for p in string.gmatch(list, "([^\0]+)") do
			-- Skip directory entries and nested Git repositories (git emits trailing `/` for
			-- untracked nested repos, and non-dereferencing `list` catches real directories without
			-- misclassifying symlinks).
			local is_dir = p:sub(-1) == "/"
			if not is_dir then
				local dir_part, base = p:match("^(.*)/([^/]+)$")
				local parent_abs = dir_part and (root_prefix .. dir_part) or root
				local dir_info = list_dir_kinds(parent_abs, dir_cache)
				if dir_info.err then
					failed[#failed + 1] = ("%s (%s)"):format(p, dir_info.err)
				else
					local kind = dir_info.kinds[base or p]
					if kind ~= "dir" then
						n = n + 1
						if kind == "file" then
							-- Safe to call `mare.fs.stat` only after `no_follow` list confirms a regular file.
							local ok_st, st = pcall(mare.fs.stat, root_prefix .. p)
							local oversize = ok_st and st and st.size and st.size > cfg.untracked_file_bytes
							if n > cfg.untracked_files or oversize then
								skipped[#skipped + 1] = p
							else
								-- exit code 1 = "there are differences" for --no-index
								local u, uerr, umeta = git.run(
									{ "diff", "--no-color", "--no-index", "--", "/dev/null", p },
									{ [1] = true },
									run_opts
								)
								track_meta(umeta)
								if u == nil then
									failed[#failed + 1] = ("%s (%s)"):format(p, tostring(uerr):gsub("%s+$", ""))
								elseif u ~= "" then
									parts[#parts + 1] = u
								end
							end
						elseif kind == "other" then
							-- On Unix, `other` covers symlinks and special files (probe `readlink` first);
							-- on Windows, symlinks/reparse points are classified as `other` and must never
							-- be silently dropped.
							local st_kind, val = probe_symlink(p, root)
							if st_kind == "err" then
								failed[#failed + 1] = ("%s (%s)"):format(p, val)
							elseif st_kind == "link" then
								if n > cfg.untracked_files or #val > cfg.untracked_file_bytes then
									skipped[#skipped + 1] = p
								else
									parts[#parts + 1] = format_symlink_diff(p, val)
								end
							elseif mare.os == "windows" then
								if n > cfg.untracked_files then
									skipped[#skipped + 1] = p
								else
									local u, uerr, umeta = git.run(
										{ "diff", "--no-color", "--no-index", "--", "/dev/null", p },
										{ [1] = true },
										run_opts
									)
									track_meta(umeta)
									if u == nil then
										failed[#failed + 1] = ("%s (%s)"):format(p, tostring(uerr):gsub("%s+$", ""))
									elseif u ~= "" then
										parts[#parts + 1] = u
									else
										failed[#failed + 1] = ("%s (unsupported non-regular/symlink entry)"):format(p)
									end
								end
							else
								failed[#failed + 1] = ("%s (cannot diff non-regular entry)"):format(p)
							end
						else
							-- `kind == nil` (omitted by `filter_denied`): probe symlink without calling `stat()`.
							local st_kind, val = probe_symlink(p, root)
							if st_kind == "err" then
								failed[#failed + 1] = ("%s (%s)"):format(p, val)
							elseif st_kind == "link" then
								if n > cfg.untracked_files or #val > cfg.untracked_file_bytes then
									skipped[#skipped + 1] = p
								else
									parts[#parts + 1] = format_symlink_diff(p, val)
								end
							elseif n > cfg.untracked_files then
								skipped[#skipped + 1] = p
							else
								local u, uerr, umeta = git.run(
									{ "diff", "--no-color", "--no-index", "--", "/dev/null", p },
									{ [1] = true },
									run_opts
								)
								track_meta(umeta)
								if u == nil then
									failed[#failed + 1] = ("%s (%s)"):format(p, tostring(uerr):gsub("%s+$", ""))
								elseif u ~= "" then
									parts[#parts + 1] = u
								end
							end
						end
					end
				end
			end
		end
	end
	local text = table.concat(parts, "")
	if #failed > 0 and not text:find("%S") then
		return nil, "failed to diff untracked files: " .. table.concat(failed, "; ")
	end
	return {
		text = text,
		root = root,
		skipped = skipped,
		failed = failed,
		dropped_bytes = dropped_bytes,
	}
end

--- target → {prompt, hint, cwd?, partial_error?} | nil, err
local function resolve(cfg, target)
	if target.kind == "uncommitted" then
		local res, derr = uncommitted_diff(cfg)
		if not res then
			return nil, derr
		end
		if not res.text:find("%S") then
			return nil, "no uncommitted changes to review"
		end
		local notes, partial_parts = {}, {}
		if res.dropped_bytes > 0 then
			local drop_msg = ("git output truncated at capture limit (%d bytes dropped)"):format(res.dropped_bytes)
			notes[#notes + 1] = "Warning: " .. drop_msg
			partial_parts[#partial_parts + 1] = drop_msg
		end
		if #res.failed > 0 then
			local fail_msg = "failed to diff untracked files: " .. table.concat(res.failed, "; ")
			notes[#notes + 1] = "Warning: " .. fail_msg
			partial_parts[#partial_parts + 1] = fail_msg
		end
		if #res.skipped > 0 then
			notes[#notes + 1] = "Note: untracked files not included (too many or too large): "
				.. table.concat(res.skipped, ", ")
		end
		local body, cut = cap(cfg, res.text)
		cut = cut or res.dropped_bytes > 0
		local note_block = #notes > 0 and ("\n\n" .. table.concat(notes, "\n")) or ""
		return {
			hint = "uncommitted changes",
			hint_ui = T("uncommitted changes"),
			cwd = res.root,
			partial_error = #partial_parts > 0 and table.concat(partial_parts, "; ") or nil,
			prompt = UNCOMMITTED_PROMPT
				.. note_block
				.. "\n\nThe diff (staged, unstaged and untracked files)"
				.. (cut and " — cut at the size limit; run git yourself for the rest" or "")
				.. ":\n\n```diff\n"
				.. body
				.. "\n```",
		}
	elseif target.kind == "commit" then
		local root, root_err = git.repo_root()
		if not root then
			return nil, root_err
		end
		local run_opts = { cwd = root }
		local sha_out, sha_err = git.run(
			{ "rev-parse", "--verify", "--quiet", target.sha .. "^{commit}" },
			{ [1] = true },
			run_opts
		)
		if sha_out == nil then
			return nil, sha_err
		end
		local sha = sha_out:match("%x+")
		if not sha then
			return nil, "no such commit: " .. target.sha
		end
		local title = (git.run({ "log", "-1", "--format=%s", sha }, nil, run_opts) or ""):gsub("%s+$", "")
		local d, derr, dmeta = git.run({ "show", "--no-color", "--format=", sha }, nil, run_opts)
		if not d then
			return nil, derr
		end
		local dropped = dmeta and dmeta.dropped or 0
		local body, cut = cap(cfg, d)
		cut = cut or dropped > 0
		local partial = dropped > 0 and ("git output truncated at capture limit (%d bytes dropped)"):format(dropped)
			or nil
		local short_sha = git.short(sha)
		return {
			hint = "commit " .. short_sha .. (title ~= "" and (": " .. title) or ""),
			hint_ui = title ~= "" and T("commit {sha}: {title}", { sha = short_sha, title = title })
				or T("commit {sha}", { sha = short_sha }),
			cwd = root,
			partial_error = partial,
			prompt = COMMIT_PROMPT:format(sha, title ~= "" and (' ("' .. title .. '")') or "")
				.. (partial and ("\n\nWarning: " .. partial) or "")
				.. "\n\nThe commit's diff"
				.. (cut and " (cut at the size limit; use `git show` for the rest)" or "")
				.. ":\n\n```diff\n"
				.. body
				.. "\n```",
		}
	elseif target.kind == "base" then
		local root, root_err = git.repo_root()
		if not root then
			return nil, root_err
		end
		local run_opts = { cwd = root }
		local mb_out, mb_err = git.run({ "merge-base", "HEAD", target.branch }, { [1] = true }, run_opts)
		if mb_out == nil then
			return nil, mb_err
		end
		local mb = mb_out:match("%x+")
		if not mb then
			return nil, "no merge base with " .. target.branch
		end
		local d, derr, dmeta = git.run({ "diff", "--no-color", mb }, nil, run_opts)
		if not d then
			return nil, derr
		end
		if not d:find("%S") then
			return nil, "no changes against " .. target.branch
		end
		local dropped = dmeta and dmeta.dropped or 0
		local body, cut = cap(cfg, d)
		cut = cut or dropped > 0
		local partial = dropped > 0 and ("git output truncated at capture limit (%d bytes dropped)"):format(dropped)
			or nil
		return {
			hint = "changes against '" .. target.branch .. "'",
			hint_ui = T("changes against '{branch}'", { branch = target.branch }),
			cwd = root,
			partial_error = partial,
			prompt = BASE_PROMPT:format(target.branch, mb, mb, target.branch)
				.. (partial and ("\n\nWarning: " .. partial) or "")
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

--- `/review` with no arguments: the target picker
function M.pick_target(ctx)
	local viewer_key = key_for(ctx, "review.viewer")
	---@type mare.SelectItem[]
	local items = {
		{ label = T("Uncommitted changes"), detail = T("staged, unstaged and untracked files") },
		{ label = T("A commit"), detail = T("pick from the recent commits") },
		{ label = T("Against a base branch"), detail = T("what merging this branch would bring") },
		{ label = T("Custom instructions"), detail = T("describe what to review") },
		{
			label = T("Browse changes"),
			detail = T("the change viewer") .. (viewer_key and (" (" .. viewer_key .. ")") or ""),
		},
	}
	local i = ui.select({ title = T("Review"), items = items })
	if i == 1 then
		return { kind = "uncommitted" }
	elseif i == 2 then
		local log = git.run({ "log", "-30", "--format=%H%x09%s" }) or ""
		local shas = {}
		---@type mare.SelectItem[]
		local its = {}
		for sha, subj in string.gmatch(log, "(%x+)\t([^\n]*)") do
			shas[#shas + 1] = sha
			its[#its + 1] = { label = git.short(sha), detail = subj }
		end
		if #its == 0 then
			ui.notify(T("No commits"), "info")
			return nil
		end
		local j = ui.select({ title = T("Review a commit"), items = its })
		return j and { kind = "commit", sha = shas[j] } or nil
	elseif i == 3 then
		local bs = git.branches()
		if #bs == 0 then
			ui.notify(T("No branches"), "info")
			return nil
		end
		local j = ui.select({ title = T("Base branch"), items = bs })
		return j and { kind = "base", branch = bs[j] } or nil
	elseif i == 4 then
		local text = ui.input({
			title = T("Review instructions"),
			placeholder = T("e.g. check error handling in src/net"),
		})
		return text and text ~= "" and { kind = "custom", text = text } or nil
	elseif i == 5 then
		return { kind = "viewer" }
	end
	return nil
end

--- `/review` arguments → target
function M.parse(args)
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
			b = (git.run({ "rev-parse", "--abbrev-ref", "origin/HEAD" }) or ""):match("^origin/(%S+)") or "main"
		end
		return { kind = "base", branch = b }
	elseif word == "changes" then
		return { kind = "viewer", only = rest ~= "" and rest or nil }
	elseif rest == "" and string.match(word, "^%x+$") and #word >= 7 and #word <= 40 then
		return { kind = "commit", sha = word }
	end
	return { kind = "custom", text = args }
end

function M.create(ctx, cfg, svc)
	local running = nil -- the reviewer's handle while it runs (one at a time)

	-- Esc / Ctrl+C stop a running review: a step of ui's ordered interrupt chain, ahead of ui's
	-- own handling
	ctx.ui:handler("interrupt", "review", { order = 10 }, function()
		if running then
			pcall(running.cancel, running)
			return true
		end
		return false
	end)

	--- run the reviewer → its findings (Markdown) | nil, err. Shown in the transcript; emits
	--- review/done {target, hint, text, error}
	return function(target)
		if running then
			return nil, "a review is already running"
		end
		local req, err = resolve(cfg, target)
		if not req then
			return nil, err
		end
		local llm = svc.llm()
		local m = llm and llm:current()
		if not m then
			return nil, "no model — /login, then /model"
		end
		local handle
		local ok, serr = pcall(function()
			handle = mare.subagent.start({
				prompt = req.prompt,
				-- the rubric is layered over the default prompt (cwd, environment, AGENTS.md, rules,
				-- skills); the default "make the change" guidance is blanked for a read-only review
				sections = {
					{ name = "review_rubric", order = 10, interpolate = false, text = RUBRIC },
					{ name = "approach", text = "" },
					{ name = "deliverables", text = "" },
				},
				cwd = req.cwd,
				model = m.ref,
				effort = llm:effort(),
				tools = cfg.tools,
				label = "review",
				permission = "read-only",
				permission_ceiling = "read-only",
				-- read-only preset, with the permissions plugin on even when it's off here
				config = { plugins = { permissions = { enabled = true, preset = "read-only" } } },
			})
		end)
		if not ok then
			return nil, "couldn't start the reviewer: " .. tostring(serr)
		end
		running = handle
		local shown_hint = req.hint_ui or req.hint
		if ui.connected() then
			-- The working renderer adds the current interrupt binding on every frame.
			mare.ui.working(T("Reviewing {hint}", { hint = shown_hint }), T("read-only session"))
		end
		local res = handle:wait()
		running = nil
		if ui.connected() then
			mare.ui.working(nil)
		end
		local text = res and res.text or ""
		local rerr = res and require("mare_lib").error_message(res.error) or (res == nil and "no result" or nil)
		local combined_err = rerr
		if req.partial_error then
			combined_err = combined_err and (combined_err .. "; " .. req.partial_error) or req.partial_error
		end
		ctx.bus:emit("review/completed", { target = target, hint = req.hint, text = text, error = combined_err })
		if rerr and not text:find("%S") then
			return nil, combined_err
		end
		if req.partial_error then
			text = T("Warning: {err}", { err = req.partial_error }) .. (text ~= "" and ("\n\n" .. text) or "")
		end
		if ui.connected() then
			local id = mare.ui.push("info", {
				node = ui.Lines({
					ui.Line({
						ui.Span("◆ "):hl("MareMark"),
						ui.Span(T("Review · {hint}", { hint = shown_hint })):hl("MareHeading"),
						ui.Span(T("  (read-only session; not added to the conversation)")):hl("MareDim"),
					}),
					ui.Markdown(text ~= "" and text or T("_The reviewer returned nothing._")),
				}),
			})
			mare.ui.finish(id)
		else
			print(text)
		end
		return text
	end
end

return M
