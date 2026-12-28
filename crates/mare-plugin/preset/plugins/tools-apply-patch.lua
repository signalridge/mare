-- tools-apply-patch: `apply_patch` format (default edit tool for GPT models).
local DESCRIPTION =
	[[Use the `apply_patch` tool to edit files. The patch language is a stripped-down, file-oriented diff format:

*** Begin Patch
[ one or more file sections ]
*** End Patch

Each file section starts with one of:
*** Add File: <path>      — every following line starts with `+` (the new file's content)
*** Delete File: <path>   — nothing follows
*** Update File: <path>   — optionally followed by `*** Move to: <new path>`, then one or more hunks

Each hunk starts with `@@` (optionally followed by a class/function header to locate the change),
then lines prefixed with ` ` (context), `-` (removed) or `+` (added). Show ~3 lines of context
around each change; do not use line numbers, and copy file lines without read's line-number prefix
and tab. Paths are relative to the working directory.

Example:
*** Begin Patch
*** Update File: src/app.py
@@ def greet():
-    print("Hi")
+    print("Hello, world!")
*** End Patch]]

-- Lark grammar for the freeform apply_patch tool (Apache-2.0)
local APPLY_PATCH_LARK = [==[
start: begin_patch hunk+ end_patch
begin_patch: "*** Begin Patch" LF
end_patch: "*** End Patch" LF?

hunk: add_hunk | delete_hunk | update_hunk
add_hunk: "*** Add File: " filename LF add_line+
delete_hunk: "*** Delete File: " filename LF
update_hunk: "*** Update File: " filename LF change_move? change?

filename: /(.+)/
add_line: "+" /(.*)/ LF -> line

change_move: "*** Move to: " filename LF
change: (change_context | change_line)+ eof_line?
change_context: ("@@" | "@@ " /(.+)/) LF
change_line: ("+" | "-" | " ") /(.*)/ LF
eof_line: "*** End of File" LF

%import common.LF
]==]

return {
	name = "tools-apply-patch",
	-- `bus` for fs/changes-inexact, a mare event with
	-- transition-layer listeners
	inject = { "tools", "bus" },
	apply = function(ctx)
		local root_ctx = ctx
		local tools = ctx.tools

		-- usage guide as a system-prompt section, only for models that use apply_patch (GPT family)
		-- registered while the optional `context` service is up (a child fiber on the cordis tree)
		ctx:inject({ "context" }, function(cctx)
			cctx.context:section({
				name = "apply_patch",
				order = 150,
				text = DESCRIPTION,
				---@param model mare.Model
				when = function(model)
					return tools:edit_mode(model) == "apply_patch"
				end,
			})
			-- GPT family: editing and verification rules scoped to GPT/Codex declarations via
			-- `gpt_rules` so non-GPT `apply_patch` models omit them
			cctx.context:section({
				name = "gpt_rules",
				order = 210,
				-- General and editing constraints; no plan-tool rules since mare has no update_plan
				-- tool.
				text = table.concat({
					"## General",
					"- When searching for text or files, prefer `rg` or `rg --files`; they are much faster than grep/find.",
					"",
					"## Editing constraints",
					"- Default to ASCII when editing or creating files unless the file already uses other characters.",
					"- Use apply_patch for single-file edits; not for generated changes (formatters, lockfiles) or bulk search-and-replace.",
					"- You may be in a dirty git worktree. Never revert changes you did not make unless the user asks; if they are in files you must touch, work with them.",
					"- If you notice unexpected changes you didn't make, stop and ask the user how to proceed.",
					"- Never use destructive commands like `git reset --hard` or `git checkout --` unless the user asks. Do not amend commits unless asked.",
					"",
					"## Final answer",
					"- Plain text; be concise. Use short headers or `-` bullets only when they help scanning; no nested bullets.",
					"- Wrap commands, paths and identifiers in backticks; reference files as `path:line`.",
					"- Don't dump large files you wrote; summarize what changed and suggest next steps (tests, build) when relevant.",
				}, "\n"),
				---@param model mare.Model?
				when = function(model)
					if not model then
						return false
					end
					local raw = model --[[@as table]]
					if raw.gpt_rules ~= nil then
						return raw.gpt_rules == true
					end
					local llm = root_ctx:get("llm")
					return llm ~= nil and llm:model_default(model, "gpt_rules") == true
				end,
			})
		end)
		-- Parent directory (lexical spelling, both separators) and last name of a path.
		local function parent_and_name(path)
			local ok, resolved = pcall(mare.fs.resolve_path, path)
			local abs = ok and type(resolved) == "table" and resolved.logical or path
			local dir, sep, name = abs:match("^(.*)([/\\])([^/\\]+)$")
			if not dir or not name then
				return nil, nil
			end
			if dir == "" then
				dir = sep
			elseif dir:match("^%a:$") then
				dir = dir .. sep
			end
			return dir, name
		end

		-- Is `name` an entry of `dir`, spelled exactly like that? true | false | nil (the
		-- directory could not be read, so the spelling cannot be confirmed)
		local function lists_name(dir, name)
			if not dir or not name then
				return nil
			end
			local listed, entries = pcall(mare.fs.list, dir, { strict = true })
			if not listed or type(entries) ~= "table" then
				return nil
			end
			for _, e in ipairs(entries) do
				if e.name == name then
					return true
				end
			end
			return false
		end

		-- A move whose two names resolve to one directory entry on a case-insensitive volume
		-- (macOS, Windows, casefold mounts). `identity` is the volume's own answer to "same file
		-- however the name is spelled" (a case-insensitive open of the destination reaches the
		-- source entry), and the listing gives the spelling the volume stores, so no case folding
		-- (ASCII or otherwise) happens here. Returns true (alias), false (not an alias) or
		-- nil, error when the two names reach one file but the entries cannot be told apart:
		-- falling back to write-and-remove could then delete the file. Updating in place and
		-- renaming handles case-only renames while keeping symlinks on the write-and-remove path.
		local function case_only_move(from, to)
			local a, b = mare.fs.resolve(from), mare.fs.resolve(to)
			if a == b then
				return false
			end
			local dir_a, name_a = parent_and_name(a)
			local dir_b, name_b = parent_and_name(b)
			if not dir_a or not dir_b or name_a == name_b then
				return false
			end
			-- the destination name must reach the source file; a file of its own, or no file at
			-- all (a case-sensitive volume), is not a case alias
			local id = mare.fs.identity(a)
			if not id or mare.fs.identity(b) ~= id or mare.fs.identity(dir_a) ~= mare.fs.identity(dir_b) then
				return false
			end
			-- the two names reach one file: only the directory entries tell an alias from two
			-- entries. Read the resolved parent (a project directory may itself be a symlink,
			-- which a no-follow open of the spelling would refuse).
			local real
			local okr, rerr = pcall(function()
				real = mare.fs.realpath(dir_a)
			end)
			local listed, entries, lerr = false, nil, nil
			if okr then
				listed, entries, lerr = pcall(mare.fs.list, real, { no_follow = true, strict = true })
			end
			if not listed or type(entries) ~= "table" then
				return nil,
					("apply_patch %s: cannot tell whether %s is the same directory entry (%s)"):format(
						from,
						to,
						tostring(rerr or lerr)
					)
			end
			local stored, dst_is_entry = nil, false
			for _, e in ipairs(entries) do
				if e.name == name_b then
					dst_is_entry = true
				elseif e.name == name_a then
					-- the source entry itself must be a regular file: a symlink is a different
					-- entry and must keep the write-and-remove path, or it would be renamed onto
					-- the file it points at
					if e.kind ~= "file" then
						return false
					end
					stored = e.name
				end
			end
			if not stored then
				-- the source was spelled in another case: find the entry the volume stores
				for _, e in ipairs(entries) do
					if mare.fs.identity(real .. "/" .. e.name) == id then
						if e.kind ~= "file" or (stored and stored ~= e.name) then
							return false
						end
						stored = e.name
					end
				end
			end
			if not stored then
				return nil, ("apply_patch %s: cannot find the entry that %s names"):format(from, to)
			end
			-- the destination spelling must not be an entry of its own (a separate file or a
			-- symlink that names the same file is not the source entry)
			return not dst_is_entry and stored ~= name_b
		end

		tools:register("apply_patch", {
			access = function(a)
				local paths, err = mare.text.patch_paths(a.input)
				if not paths then
					error(err or "invalid patch input", 0)
				end
				local out = {}
				local function add(path, op)
					out[#out + 1] = { kind = "file", op = op, path = path, recursive = false }
				end
				for _, item in ipairs(paths) do
					add(item.path, "read")
					if item.kind == "add" then
						add(item.path, "create")
					elseif item.kind == "delete" then
						add(item.path, "delete")
					elseif item.move_to then
						add(item.path, "delete")
						add(item.move_to, "write")
						add(item.move_to, "create")
					else
						add(item.path, "write")
					end
				end
				return out
			end,
			side_effect = "write",
			idempotent = false,
			enabled = function(_, mode)
				return mode == "apply_patch"
			end,
			snippet = "Edit files with patches (add, update, delete, move)",
			description = "Edit files with a patch (*** Begin Patch … *** End Patch). See the apply_patch section for the format.",
			-- Providers that support custom tools (OpenAI Responses) declare this as a freeform
			-- grammar tool; others fall back to the JSON schema below,
			-- with the patch text in `input`. The provider decides — nothing is hard-wired here.
			freeform = {
				description = "The `apply_patch` tool can be used to edit files. This is a FREEFORM tool, so do not wrap the patch in JSON.",
				syntax = "lark",
				definition = APPLY_PATCH_LARK,
			},
			parameters = {
				type = "object",
				additionalProperties = false,
				properties = {
					input = { type = "string", description = "The entire patch, from *** Begin Patch to *** End Patch" },
				},
				required = { "input" },
			},
			summary = function(a)
				local files = {}
				for kind, path in string.gmatch(a.input or "", "%*%*%* (%a+) File: ([^\r\n]-)%s*\r?\n") do
					files[#files + 1] = path
				end
				return ("Patch(%s)"):format(table.concat(files, ", "))
			end,
			preview = function(a)
				if type(a) ~= "table" or type(a.input) ~= "string" or a.input == "" then
					return nil
				end
				local project = mare.projection and mare.projection.project or function(s)
					return s
				end
				local policy = mare.proc
					and mare.proc.sandbox
					and mare.proc.sandbox.current
					and mare.proc.sandbox.current()
				local edit_max = tools.edit_max_bytes and tools:edit_max_bytes() or nil
				local ok, sim = pcall(mare.text.apply_patch, a.input, {
					max_bytes = edit_max,
					preview_policies = policy and { policy } or nil,
				})
				if ok and type(sim) == "table" and type(sim.changes) == "table" and #sim.changes > 0 then
					local out = {}
					for _, ch in ipairs(sim.changes) do
						local target = ch.move_to or ch.path
						local display_path = mare.fs.relative(target)
						if ch.kind == "delete" then
							out[#out + 1] = ui.Line({ ui.Span("Delete " .. display_path):hl("MareToolName") })
							out[#out + 1] = ui.Diff({
								old = project(ch.old or ""),
								new = "",
								path = display_path,
								full_path = target,
							})
						elseif ch.move_to and ch.move_to ~= ch.path then
							local src_display = mare.fs.relative(ch.path)
							out[#out + 1] = ui.Line({
								ui.Span("Move " .. src_display .. " → " .. display_path):hl("MareToolName"),
							})
							out[#out + 1] = ui.Diff({
								old = project(ch.old or ""),
								new = project(ch.new or ""),
								path = display_path,
								full_path = target,
							})
						elseif ch.kind == "add" then
							out[#out + 1] = ui.Line({ ui.Span("Add " .. display_path):hl("MareToolName") })
							out[#out + 1] = ui.Diff({
								old = project(ch.old or ""),
								new = project(ch.new or ""),
								path = display_path,
								full_path = target,
								is_new = ch.old == nil or nil,
							})
						else
							out[#out + 1] = ui.Line({ ui.Span("Update " .. display_path):hl("MareToolName") })
							out[#out + 1] = ui.Diff({
								old = project(ch.old or ""),
								new = project(ch.new or ""),
								path = display_path,
								full_path = target,
							})
						end
					end
					if #out > 0 then
						return ui.Lines(out)
					end
				end
				return ui.Code(project(a.input), "diff")
			end,
			execute = function(a)
				-- (1) preflight — simulate the whole patch in memory and collect every refusal; any
				-- refusal → nothing is written; (2) commit in order, stop at the first failure, no
				-- rollback; every file gets a status: completed / failed / unknown (the write
				-- errored and the file changed — re-read) / skipped (after the stop). Mutations of
				-- the same file are queued.
				local function rejected(err)
					local lib = require("mare_lib")
					return {
						content = "Patch rejected before any change: "
							.. lib.clean_error(err)
							.. "\nNo files were modified.",
						is_error = true,
					}
				end
				-- first parse only names the files to lock (resolved literally like apply_patch); check read access before probing any identity
				local parsed, perr = mare.text.patch_paths(a.input, { resolve = true })
				if not parsed then
					return rejected(perr)
				end
				local paths = {}
				for _, ch in ipairs(parsed) do
					mare.exec.check("read", ch.path)
					paths[#paths + 1] = ch.path
					if ch.move_to then
						mare.exec.check("read", ch.move_to)
						paths[#paths + 1] = ch.move_to
					end
				end
				return tools:with_file_lock(paths, function()
					local edit_max = tools.edit_max_bytes and tools:edit_max_bytes() or nil
					for _, p in ipairs(paths) do
						local st = mare.fs.stat(p)
						if st then
							if st.kind ~= "file" then
								return rejected(("%s: not a regular file"):format(p))
							end
							if edit_max and st.size and st.size > edit_max then
								return rejected(("%s: file is %d bytes (limit %d bytes)"):format(p, st.size, edit_max))
							end
						end
					end
					-- plan under the lock from what is on disk now, not from before another edit
					-- of these files finished
					local res, err = mare.text.apply_patch(a.input, { max_bytes = edit_max })
					if not res then
						return rejected(err)
					end
					local changes = res.changes
					local function key(path)
						local abs = mare.fs.resolve(path)
						local dir, name = parent_and_name(abs)
						if dir and name then
							local ok_rp, rp = pcall(mare.fs.resolve_path, dir)
							if ok_rp and type(rp) == "table" and type(rp.physical) == "string" then
								local pdir = mare.os == "windows" and rp.physical:gsub("\\", "/") or rp.physical
								if pdir:sub(-1) ~= "/" then
									pdir = pdir .. "/"
								end
								local entry = pdir .. name
								return rp.case_insensitive == true and entry:lower() or entry
							end
						end
						local ok_rp, rp = pcall(mare.fs.resolve_path, abs)
						local ci = ok_rp and type(rp) == "table" and rp.case_insensitive == true
						local resolved = (ok_rp and type(rp) == "table" and type(rp.physical) == "string")
								and rp.physical
							or abs
						if mare.os == "windows" then
							resolved = resolved:gsub("\\", "/")
						end
						return ci and resolved:lower() or resolved
					end
					local function verb(ch)
						return ch.kind == "add" and "write" or "edit"
					end
					-- (1) preflight: guard each touched file once under the lock; collect every
					-- refusal and no-op update before writing any file. Track virtual existence
					-- across chained sections of the same file so later sections get the right
					-- `cur.version` presence flag at commit without running a second guard pass.
					local plan, refusals, guarded, virtual_exists = {}, {}, {}, {}
					for i, ch in ipairs(changes) do
						local k = key(ch.path)
						local cur = guarded[k]
						if cur == nil then
							local gcur, gerr = tools:fs_guard(ch.path, verb(ch), "apply_patch")
							if not gcur then
								refusals[#refusals + 1] = gerr
								guarded[k] = false
							else
								cur = gcur
								guarded[k] = cur
								virtual_exists[k] = cur.version ~= nil
							end
						elseif cur == false then
							cur = nil
						else
							cur = { version = virtual_exists[k] and (cur.version or true) or nil }
						end
						local dest, dk
						if ch.move_to then
							dk = case_only_move(ch.path, ch.move_to) == true and k or key(ch.move_to)
							dest = guarded[dk]
							if dest == nil then
								local gdest, derr = tools:fs_guard(ch.move_to, "write", "apply_patch")
								if not gdest then
									refusals[#refusals + 1] = derr
									guarded[dk] = false
								else
									dest = gdest
									guarded[dk] = dest
									virtual_exists[dk] = dest.version ~= nil
								end
							elseif dest == false then
								dest = nil
							else
								dest = { version = virtual_exists[dk] and (dest.version or true) or nil }
							end
						end
						-- a change that changes nothing is a mistake, not a success
						if ch.kind == "update" and not ch.move_to and ch.old == ch.new then
							refusals[#refusals + 1] = ("apply_patch %s: the update changes nothing"):format(ch.path)
						end
						if ch.kind == "delete" then
							virtual_exists[k] = false
						elseif ch.kind == "add" then
							virtual_exists[k] = true
						elseif ch.move_to then
							if dk ~= k then
								virtual_exists[k] = false
							end
							virtual_exists[dk] = true
						else
							virtual_exists[k] = true
						end
						plan[i] = { cur = cur, dest = dest }
					end
					if #refusals > 0 then
						return {
							content = ("Patch rejected before any change (%d problem%s):\n- %s\nNo files were modified."):format(
								#refusals,
								#refusals == 1 and "" or "s",
								table.concat(refusals, "\n- ")
							),
							is_error = true,
							error_code = tools:result_codes().FS_GUARD,
						}
					end

					-- (2) commit in order, stop at the first failure.
					local outcomes = {}
					for i, ch in ipairs(changes) do
						outcomes[i] = { path = ch.move_to or ch.path, kind = ch.kind, status = "skipped" }
					end
					local function changed_since(path, before)
						local st = mare.fs.stat(path)
						if before == nil then
							return st ~= nil
						end
						return not st or st.size ~= before.size or st.mtime ~= before.mtime
					end
					local stop
					for i, ch in ipairs(changes) do
						local o = outcomes[i]
						local touched = { ch.path }
						if ch.move_to then
							touched[2] = ch.move_to
						end
						local before = {}
						for _, t in ipairs(touched) do
							before[t] = mare.fs.stat(t) or false
						end
						local ok, werr
						local cur, dest = plan[i].cur, plan[i].dest
						if ch.kind == "delete" then
							ok, werr = pcall(mare.fs.remove, ch.path)
							tools:observe(ch.path)
						elseif ch.move_to then
							-- the moved file keeps its mode (an executable script stays executable)
							local st = mare.fs.stat(ch.path)
							local alias, aerr = case_only_move(ch.path, ch.move_to)
							if alias == nil then
								-- the two names reach one file but not the entries: write-and-remove
								-- could delete it, so refuse rather than guess
								ok, werr = nil, aerr
							elseif alias then
								-- a case-only move on a case-insensitive volume names one directory
								-- entry: writing the destination would only rewrite that entry and
								-- keep its spelling. Write where it is, then rename the entry.
								ok, werr = tools:fs_commit(
									ch.path,
									ch.new or "",
									cur,
									"apply_patch",
									{ mode = st and st.mode or nil }
								)
								if ok then
									ok, werr = pcall(mare.fs.rename, ch.path, ch.move_to)
								end
								if ok then
									-- the volume must now show the requested spelling, and a
									-- directory that cannot be read cannot confirm it: neither
									-- reports a move
									local dir, name = parent_and_name(mare.fs.resolve(ch.move_to))
									local moved = lists_name(dir, name)
									if moved == nil then
										ok, werr =
											nil,
											("apply_patch %s: cannot verify the directory entry %s"):format(
												ch.path,
												tostring(name or ch.move_to)
											)
									elseif not moved then
										-- POSIX rename onto the same entry (an ext4 casefold
										-- directory) reports success and keeps the spelling: move
										-- through a free name in the same directory, and put the
										-- entry back under its old name when the second rename fails
										local tmp
										for _ = 1, 4 do
											tmp = dir and (dir .. "/.mare-case-" .. mare.crypto.random_hex(8))
											if tmp and not mare.fs.exists(tmp) then
												break
											end
											tmp = nil
										end
										ok, werr = tmp and pcall(mare.fs.rename, ch.path, tmp)
										if ok then
											ok, werr = pcall(mare.fs.rename, tmp, ch.move_to)
											if not ok then
												pcall(mare.fs.rename, tmp, ch.path)
											end
										else
											ok, werr = nil, werr or "no free temporary name"
										end
										if ok and lists_name(dir, name) ~= true then
											ok, werr =
												nil,
												("apply_patch %s: the directory entry is still not %s"):format(
													ch.path,
													tostring(name or ch.move_to)
												)
										end
									end
									if ok then
										tools:observe(ch.move_to)
									end
								end
							else
								ok, werr = tools:fs_commit(
									ch.move_to,
									ch.new or "",
									dest,
									"apply_patch",
									{ mode = st and st.mode or nil }
								)
								-- the source goes unless it names the destination's own directory
								-- entry (`a` → `./a`); a hard link to the destination is a different
								-- entry and does go
								if ok and mare.fs.realpath(ch.path) ~= mare.fs.realpath(ch.move_to) then
									ok, werr = pcall(mare.fs.remove, ch.path)
									tools:observe(ch.path)
								end
							end
						else
							ok, werr = tools:fs_commit(ch.path, ch.new or "", cur, "apply_patch")
						end
						if ok then
							o.status = "completed"
						else
							-- unknown: the write errored but the file is no longer what it was
							local uncertain = false
							for _, t in ipairs(touched) do
								if changed_since(t, before[t] or nil) then
									uncertain = true
								end
							end
							o.status = uncertain and "unknown" or "failed"
							o.error = tostring(werr)
								.. (uncertain and " — the file changed; read it again before retrying" or "")
							stop = i
							break
						end
					end

					local exact = true
					for _, o in ipairs(outcomes) do
						if o.status == "unknown" then
							exact = false
						end
					end
					if not exact then
						-- dependent state (change summaries, /diff) must not trust these files (`exact`
						-- false): listeners drop or recompute what they derived
						local unsure = {}
						for _, o in ipairs(outcomes) do
							if o.status == "unknown" then
								unsure[#unsure + 1] = o.path
							end
						end
						ctx.bus:emit("fs/changes-inexact", { tool = "apply_patch", paths = unsure })
					end
					-- the result keeps each written file's diff (`version = 2`), not its old and new
					-- text. Live consumers (e.g. ACP) also receive bounded projected full before/after
					-- snapshots via transient `changes`, which are not persisted.
					local LIVE_CHANGE_MAX_BYTES = 512 * 1024
					local project = mare.projection and mare.projection.project or function(s)
						return s
					end
					local stored, live_changes, live_bytes = {}, {}, 0
					for i, ch in ipairs(changes) do
						local s = { path = ch.path, move_to = ch.move_to, kind = ch.kind }
						local lc = {
							path = ch.path,
							move_to = ch.move_to,
							kind = ch.kind,
							status = outcomes[i].status,
						}
						if ch.kind ~= "delete" and outcomes[i].status == "completed" then
							local proj_old = ch.kind ~= "add" and project(ch.old or "") or nil
							local proj_new = project(ch.new or "")
							local diff, _, _, lines =
								mare.text.diff(proj_old or "", proj_new, { path = outcomes[i].path })
							s.diff, s.lines = diff, lines
							local sz = (proj_old and #proj_old or 0) + #proj_new
							if live_bytes + sz <= LIVE_CHANGE_MAX_BYTES then
								live_bytes = live_bytes + sz
								lc.old = proj_old
								lc.new = proj_new
							elseif diff and diff ~= "" then
								lc.diff = diff
							end
						end
						stored[i] = s
						live_changes[i] = lc
					end
					local details = { version = 2, changes = stored, outcomes = outcomes, exact = exact }
					if not stop then
						return {
							content = res.summary,
							details = details,
							changes = live_changes,
						}
					end
					local lines = {
						("Patch stopped at file %d of %d (%d completed, not rolled back)."):format(
							stop,
							#changes,
							stop - 1
						),
					}
					for _, o in ipairs(outcomes) do
						lines[#lines + 1] = ("%s %s%s"):format(o.status, o.path, o.error and (": " .. o.error) or "")
					end
					return {
						content = table.concat(lines, "\n"),
						is_error = true,
						details = details,
						changes = live_changes,
					}
				end)
			end,
			render = function(a, res)
				if not res.details or not res.details.changes then
					return nil
				end
				local changes = res.details.changes
				local outcomes = res.details.outcomes or {}
				local multi = #changes > 1
				local out = {}
				for i, ch in ipairs(changes) do
					local status = outcomes[i] and outcomes[i].status or "completed"
					local path = mare.fs.relative(ch.move_to or ch.path)
					if status ~= "completed" then
						-- a stopped patch: only what was actually written is shown as a diff
						out[#out + 1] = ui.Line({
							ui.Span(status .. " " .. path):hl(status == "skipped" and "MareDim" or "MareError"),
						})
					elseif ch.kind == "delete" then
						out[#out + 1] = ui.Line({ ui.Span("Deleted " .. path):hl("MareMuted") })
					else
						if multi then
							-- `ui.Diff` already renders `+A −D` on row 1, so only the path header is needed
							out[#out + 1] = ui.Line({ ui.Span(path):hl("MareToolName") })
						end
						out[#out + 1] = ui.Diff({ unified = ch.diff or "", path = path, lines = ch.lines })
					end
				end
				return ui.Lines(out)
			end,
		})
	end,
}
