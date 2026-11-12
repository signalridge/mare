-- tools.file_tools: the read / write / edit tools and `ls` (registered after the shell tools
-- through register_ls); part of the `tools` plugin (plugins/tools.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local MAX_LINES, MAX_BYTES = cfg.max_lines, cfg.max_bytes
	local tools = D.registry.tools
	local abs, rel, short = D.file_guard.abs, D.file_guard.rel, D.file_guard.short
	local record, version_of = D.file_guard.record, D.file_guard.version_of
	local guard, commit = D.file_guard.guard, D.file_guard.commit

	local function edit_result_display(path, old, new)
		return ui.Diff({ old = old or "", new = new, path = path })
	end

	local IMAGE_EXT =
		{ png = "image/png", jpg = "image/jpeg", jpeg = "image/jpeg", gif = "image/gif", webp = "image/webp" }

	tools.register(tools, ctx, "read", {
		readonly = true,
		side_effect = "read",
		idempotent = true,
		snippet = "Read file contents",
		guidelines = { "Use read to examine files instead of cat or sed." },
		description = function(_, mode)
			return "Read a file. Output is truncated to "
				.. MAX_LINES
				.. " lines or 50KB; use offset/limit for large files. Read a file before editing it."
		end,
		parameters = {
			type = "object",
			properties = {
				path = { type = "string", description = "Path to the file (relative or absolute)" },
				offset = { type = "integer", description = "Line to start from (1-indexed)" },
				limit = { type = "integer", description = "Maximum number of lines to read" },
			},
			required = { "path" },
		},
		summary = function(a)
			return ("Read(%s)"):format(short(a.path))
		end,
		execute = function(a, t)
			local path = abs(a.path)
			local st = mare.fs.stat(path)
			if not st then
				record(path, { kind = "absent" }) -- a later write may create it
				error("File not found: " .. a.path)
			end
			if st.kind == "dir" then
				local names = {}
				for _, e in ipairs(mare.fs.list(path)) do
					names[#names + 1] = e.name .. (e.kind == "dir" and "/" or "")
				end
				return { content = table.concat(names, "\n") }
			end
			local ext = string.lower(string.match(path, "%.(%w+)$") or "")
			if IMAGE_EXT[ext] and mare.image then
				tools.observe(tools, ctx, path)
				local img, err = mare.image.load(path, { max_dim = cfg.image_max_dim })
				if not img then
					return { content = "Cannot load image: " .. tostring(err), is_error = true }
				end
				return {
					content = {
						{
							type = "text",
							text = ("Image %s (%dx%d)"):format(rel(path), img.width or 0, img.height or 0),
						},
						{ type = "image", data = img.data, mime = img.mime },
					},
					details = { image = true, lines = 0 },
				}
			end
			-- binary files are refused with their type and size, before loading them (dsh)
			local sn = mare.fs.sniff(path)
			if sn.binary then
				return {
					content = ("Cannot read %s: it is a binary file (%s, %d bytes). Use a tool that understands this format."):format(
						a.path,
						sn.kind,
						sn.size
					),
					is_error = true,
					error_code = "binary_file",
				}
			end
			local offset = math.max(1, a.offset or 1)
			local limit = a.limit or MAX_LINES
			local not_text = {
				content = ("Cannot read %s: invalid UTF-8 text. read shows UTF-8 text files only; convert it (e.g. iconv) or inspect it with a tool that knows its encoding."):format(
					a.path
				),
				is_error = true,
				error_code = "not_text",
			}
			local sel, total
			if (st.size or 0) >= cfg.read_stream_min_bytes then
				-- large file: stream it, keep only the window (dsh tool-fs read)
				local w, werr = mare.fs.read_window(path, { offset = offset, limit = limit })
				if not w then
					if string.find(tostring(werr), "(not_text)", 1, true) then
						return not_text
					end
					error(werr, 0)
				end
				record(path, { kind = "present", size = w.size, mtime = st.mtime, hash = w.hash })
				sel, total = w.lines, w.total
			else
				local data = assert(mare.fs.read(path))
				if not utf8.len(data) then
					return not_text
				end
				record(path, (version_of(path, data)))
				local lines = mare.text.split_lines(data)
				total = #lines
				sel = {}
				for i = offset, math.min(total, offset + limit - 1) do
					sel[#sel + 1] = lines[i]
				end
			end
			local body = table.concat(sel, "\n")
			-- head truncation by bytes too (pi: read keeps the beginning, continue with offset)
			local cut, info = mare.text.truncate(body, { max_lines = limit, max_bytes = MAX_BYTES, keep = "head" })
			local last = math.min(total, offset + limit - 1)
			if info.truncated then
				body = string.gsub(cut, "\n%[… %d+ lines omitted …%]$", "")
				last = offset + info.shown_lines - 1
			end
			if last < total then
				body = body
					.. ("\n\n[lines %d-%d of %d; continue with offset=%d]"):format(offset, last, total, last + 1)
			end
			return {
				content = body,
				no_truncate = true,
				details = { lines = math.max(0, last - offset + 1), total = total },
			}
		end,
		render = function(a, res)
			local n = res.details and res.details.lines or 0
			return ui.Line({ ui.Span(("Read %d line%s"):format(n, n == 1 and "" or "s")):hl("MareMuted") })
		end,
	})

	tools.register(tools, ctx, "write", {
		side_effect = "write",
		idempotent = true, -- writing the same content twice leaves the same file
		snippet = "Create or overwrite files",
		guidelines = { "Use write only for new files or complete rewrites." },
		-- the second sentence: the glm A/B cell T (prompt design §2.2), against truncated writes
		description = "Write content to a file, creating parent directories. To overwrite an existing file, read it first."
			.. " `content` is written exactly as given — always the complete file, never a placeholder or an excerpt.",
		parameters = {
			type = "object",
			properties = {
				path = { type = "string", description = "File path" },
				content = { type = "string", description = "The complete file content." },
			},
			required = { "path", "content" },
		},
		summary = function(a)
			return ("Write(%s)"):format(short(a.path))
		end,
		execute = function(a)
			local path = abs(a.path)
			return tools.with_file_lock(tools, ctx, { path }, function()
				local cur, gerr = guard(path, "write", "write")
				if not cur then
					return { content = gerr, is_error = true, error_code = "fs_guard" }
				end
				local old = cur.data
				local ok, werr = commit(path, a.content, cur, "write")
				if not ok then
					return { content = werr, is_error = true, error_code = "fs_guard" }
				end
				local lines = #mare.text.split_lines(a.content)
				return {
					content = (old and "Updated " or "Created ")
						.. rel(path)
						.. (" (%d line%s)"):format(lines, lines == 1 and "" or "s"),
					details = { path = path, old = old, new = a.content },
					display = old and edit_result_display(rel(path), old, a.content) or nil,
				}
			end)
		end,
		-- the approval dialog's diff: the file as it is against the new content
		preview = function(a)
			local path = abs(a.path)
			return edit_result_display(rel(path), mare.fs.read(path) or "", a.content or "")
		end,
		render = function(a, res, expanded)
			if res.is_error then
				return nil
			end
			local d = res.details or {}
			if d.old then
				return edit_result_display(rel(d.path), d.old, d.new)
			end
			local n = #mare.text.split_lines(d.new or "")
			if expanded then
				return ui.Code(d.new or "", string.match(d.path or "", "%.(%w+)$") or "")
			end
			return ui.Line({ ui.Span(("Wrote %d line%s"):format(n, n == 1 and "" or "s")):hl("MareMuted") })
		end,
	})

	local replace_params = {
		type = "object",
		properties = {
			path = { type = "string" },
			old_string = {
				type = "string",
				description = "Exact text to replace (must be unique unless replace_all)",
			},
			new_string = { type = "string" },
			replace_all = { type = "boolean" },
		},
		required = { "path", "old_string", "new_string" },
	}

	tools.register(tools, ctx, "edit", {
		side_effect = "write",
		idempotent = false,
		enabled = function(_, mode)
			return mode == "replace"
		end,
		snippet = "Make precise file edits",
		guidelines = { "Read a file before editing it; prefer edit over write for changes to existing files." },
		description = "Replace exact text in a file you have read. old_string must match exactly once unless replace_all.",
		parameters = replace_params,
		summary = function(a)
			return ("Edit(%s)"):format(short(a.path))
		end,
		execute = function(a)
			local path = abs(a.path)
			if not mare.fs.exists(path) then
				return { content = "File not found: " .. a.path, is_error = true }
			end
			return tools.with_file_lock(tools, ctx, { path }, function()
				local cur, gerr = guard(path, "edit", "edit")
				if not cur then
					return { content = gerr, is_error = true, error_code = "fs_guard" }
				end
				local old = cur.data
				local new, e = mare.text.replace(old, a.old_string or "", a.new_string or "", a.replace_all)
				if not new then
					local msg = tostring(e)
					return {
						content = msg,
						is_error = true,
						-- dsh FS_AMBIGUOUS_EDIT: callers can tell "several matches" from "not found"
						error_code = string.find(msg, "^ambiguous_edit") and "ambiguous_edit" or "edit_not_found",
					}
				end
				-- an edit that leaves the bytes unchanged is a mistake, not a success (oh-my-pi)
				if new == old then
					return {
						content = ("edit %s: the replacement leaves the file unchanged"):format(rel(path)),
						is_error = true,
					}
				end
				local ok, werr = commit(path, new, cur, "edit")
				if not ok then
					return { content = werr, is_error = true, error_code = "fs_guard" }
				end
				local add, del = mare.text.diff_stats(old, new)
				local out = ("Edited %s (+%d -%d)"):format(rel(path), add, del)
				return { content = out, details = { path = path, old = old, new = new } }
			end)
		end,
		-- the approval dialog's diff: the replacement applied in memory (nothing when it
		-- wouldn't apply — the call then fails with its own error)
		preview = function(a)
			local path = abs(a.path)
			local old = mare.fs.read(path)
			local new = old and mare.text.replace(old, a.old_string or "", a.new_string or "", a.replace_all)
			return new and edit_result_display(rel(path), old, new) or nil
		end,
		render = function(a, res)
			if res.is_error then
				return nil
			end
			local d = res.details or {}
			return edit_result_display(rel(d.path or a.path), d.old, d.new)
		end,
	})

	local function register_ls()
		tools.register(tools, ctx, "ls", {
			readonly = true,
			snippet = "List directory contents",
			description = "List a directory (dirs end with /). Includes dotfiles; up to "
				.. cfg.ls_limit
				.. " entries by default.",
			parameters = {
				type = "object",
				properties = {
					path = { type = "string", description = "Directory (default: cwd)" },
					limit = { type = "integer", description = "Maximum entries (default " .. cfg.ls_limit .. ")" },
				},
			},
			summary = function(a)
				return ("List(%s)"):format(short(a.path or "."))
			end,
			execute = function(a)
				local dir = abs(a.path or ".")
				local st = mare.fs.stat(dir)
				if not st then
					return { content = "Not found: " .. (a.path or "."), is_error = true }
				end
				if st.kind ~= "dir" then
					return { content = "Not a directory: " .. (a.path or "."), is_error = true }
				end
				local limit = a.limit or cfg.ls_limit
				local out, n = {}, 0
				for _, e in ipairs(mare.fs.list(dir)) do
					n = n + 1
					if n <= limit then
						out[#out + 1] = e.name .. (e.kind == "dir" and "/" or "")
					end
				end
				if n > limit then
					out[#out + 1] = ("[… %d more entr%s]"):format(n - limit, n - limit == 1 and "y" or "ies")
				end
				if n == 0 then
					out[1] = "(empty directory)"
				end
				return { content = table.concat(out, "\n"), details = { count = n } }
			end,
			render = function(_, res)
				local count = res.details and res.details.count or 0
				return ui.Line({
					ui.Span(("Listed %d entr%s"):format(count, count == 1 and "y" or "ies")):hl("MareMuted"),
				})
			end,
		})
	end

	return { register_ls = register_ls }
end
