-- tools.file_tools: the read / write / edit tools and `ls` (registered after the shell tools
-- through register_ls); part of the `tools` plugin (plugins/tools.lua), loaded at the start of its apply.
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local MAX_LINES, MAX_BYTES = cfg.max_lines, cfg.max_bytes
	local IMAGE_MAX_DIM = 2000
	local READ_MAX_LINE_BYTES = 2000
	local LS_LIMIT = 500
	local lib = require("mare_lib")
	local tools = D.registry.tools
	local function result_codes()
		return require("tools.result_codes")
	end
	local function abs(...)
		return D.file_guard.abs(...)
	end
	local function rel(p)
		return D.file_guard.rel(p)
	end
	local function short(...)
		return D.file_guard.short(...)
	end
	local function record(...)
		return D.file_guard.record(...)
	end
	local function version_of(...)
		return D.file_guard.version_of(...)
	end
	local function guard(...)
		return D.file_guard.guard(...)
	end
	local function commit(...)
		return D.file_guard.commit(...)
	end
	local function env_binding()
		local envs = D.svc and D.svc.environments
		return envs and envs.child_binding and envs:child_binding() or nil
	end
	local function tool_summary(label, raw_path)
		local b = env_binding()
		if b then
			if label == "Read" then
				local sess = D.svc and D.svc.session
				local sid = sess and sess.info and sess:info().session_id or nil
				if require("mare_lib.local_spill").is_local_spill_path(raw_path, sid) then
					return ("Read(local:%s)"):format(tostring(raw_path or ""))
				end
			end
			return ("%s(%s:%s)"):format(label, b.env_id, tostring(raw_path or ""))
		end
		return ("%s(%s)"):format(label, short(raw_path))
	end
	local function env_error_result(id, err, code)
		return {
			content = require("tools.target").format_env_error(id, err, code),
			is_error = true,
			error_code = code,
		}
	end
	local function is_env_err(tag)
		return type(tag) == "string" and tag:sub(1, 4) == "ENV_"
	end
	local function list_dir_checked(dir_path, display_path, target)
		if target and not target:is_local() then
			local entries, err, kind = target.fs.list(dir_path, { strict = true })
			if not entries then
				if is_env_err(kind) then
					return nil, env_error_result(target:id(), err, kind)
				end
				return nil,
					{
						content = ("Cannot list directory %s: %s"):format(
							display_path,
							tostring(err or "unknown error")
						),
						is_error = true,
					}
			end
			return entries, nil
		end
		local ok, entries, err = pcall(mare.fs.list, dir_path, {
			strict = true,
			filter_denied = true,
		})
		if not ok or not entries then
			local reason = ok and err or entries or "unknown error"
			return nil,
				{
					content = ("Cannot list directory %s: %s"):format(display_path, tostring(reason)),
					is_error = true,
				}
		end
		return entries, nil
	end

	local function preview_read(path, target)
		local cap = cfg.edit_max_bytes or cfg.max_bytes
		if target and not target:is_local() then
			local st, _, skind = target.fs.stat(path)
			if is_env_err(skind) or not st or st.kind ~= "file" then
				return nil, st ~= nil
			end
			if st.size and st.size > cap then
				return nil, true
			end
			local data = target.fs.read(path, { max_bytes = cap })
			return data, data ~= nil
		end
		local policy = mare.proc and mare.proc.sandbox and mare.proc.sandbox.current and mare.proc.sandbox.current()
		local policies = policy and { policy } or nil
		local st = mare.fs.stat(path, { policies = policies })
		if not st or st.kind ~= "file" then
			return nil, st ~= nil
		end
		if st.size and st.size > cap then
			return nil, true
		end
		return mare.fs.read(path, { policies = policies, max_bytes = cap }), true
	end

	local function resolve_preview_path(raw_path, call_cwd, target)
		if type(raw_path) ~= "string" or raw_path == "" then
			return nil
		end
		if target and not target:is_local() then
			return target.fs.resolve(raw_path, call_cwd)
		end
		if type(call_cwd) == "string" and call_cwd ~= "" and mare.fs.resolve_path then
			local ok, resolved = pcall(mare.fs.resolve_path, raw_path, call_cwd)
			if ok and type(resolved) == "table" and type(resolved.logical) == "string" and resolved.logical ~= "" then
				return resolved.logical
			end
		end
		return abs(raw_path)
	end

	local function display_rel(path, target, base_cwd)
		if target and not target:is_local() then
			return short(path, target, base_cwd)
		end
		return rel(path)
	end

	local function edit_result_display(path, old, new, extra)
		---@type mare.UiDiffOpts
		local node = { old = mare.projection.project(old or ""), new = mare.projection.project(new), path = path }
		if type(extra) == "table" then
			if extra.full_path ~= nil then
				node.full_path = extra.full_path
			end
			if extra.is_new == true then
				node.is_new = true
			end
		end
		return ui.Diff(node)
	end

	local LIVE_CHANGE_MAX_BYTES = 512 * 1024

	local function live_file_change(path, old, new, diff)
		local project = mare.projection and mare.projection.project or function(s)
			return s
		end
		local proj_new = project(new)
		local proj_old = old and mare.text.is_utf8(old) and project(old) or nil
		local kind = old and "update" or "add"
		local change = { path = path, kind = kind }
		if old then
			if proj_old and (#proj_old + #proj_new) <= LIVE_CHANGE_MAX_BYTES then
				change.old = proj_old
				change.new = proj_new
			elseif diff and diff ~= "" then
				change.diff = diff
			end
		elseif #proj_new <= LIVE_CHANGE_MAX_BYTES then
			change.new = proj_new
		end
		return { change }
	end

	-- edit / write results store the change, not both texts (one 8 MB edit wrote
	-- 17 MB into the session). `details.version = 2`: `diff` = mare.text.diff of the old and new
	-- text (3 lines of context — what the diff view shows), `lines` = the longer side's line
	-- count (the gutter width).
	-- Returns the details, added and removed line counts (one diff for all three).
	local function stored_change(path, old, new, target, base_cwd)
		local dpath = display_rel(path, target, base_cwd)
		local diff, add, del, lines =
			mare.text.diff(mare.projection.project(old), mare.projection.project(new), { path = dpath })
		return { version = 2, path = path, diff = diff, lines = lines, env = target and target:id() or nil }, add, del
	end
	--- the diff view of a stored result
	local function stored_display(path, d)
		return ui.Diff({ unified = d.diff or "", path = path, lines = d.lines })
	end

	local IMAGE_EXT =
		{ png = "image/png", jpg = "image/jpeg", jpeg = "image/jpeg", gif = "image/gif", webp = "image/webp" }
	-- Keep in sync with tools/file_media.lua (and crates/mare-protocol/src/content.rs).
	-- Checked before lazy-loading `tools.file_media` so non-media reads never require a module
	-- inside a `restrict_read` sandbox.
	local MEDIA_EXT = {
		mp4 = true,
		mov = true,
		webm = true,
		mkv = true,
		avi = true,
		m4v = true,
		mpeg = true,
		mpg = true,
		wav = true,
		mp3 = true,
		ogg = true,
		opus = true,
		flac = true,
		m4a = true,
		aac = true,
		pcm = true,
	}
	local ensure_file_media = lib.lazy(function()
		return require("tools.file_media")(D, tools, rel)
	end)
	ctx:on("app/ready", function()
		ensure_file_media()
	end)

	tools.register(tools, ctx, "read", {
		access = function(a)
			return { { kind = "file", op = "read", path = a.path, recursive = false } }
		end,
		target = { "fs" },
		side_effect = "read",
		idempotent = true,
		snippet = "Read file contents",
		guidelines = { "Use read to examine files instead of cat or sed." },
		description = function(model, mode)
			return "Read a file. Text comes back as `<line number><TAB><content>` per line; the line number and"
				.. " tab are not part of the file. Output is truncated to "
				.. MAX_LINES
				.. " lines or 50KB; use offset/limit for large files. "
				.. (mare.image and "PNG, JPEG, GIF and WebP files come back as an image. " or "")
				.. ensure_file_media().description_note(model)
				.. "Read a file before editing it. "
				.. "After a successful edit or write, do not re-read the file solely to confirm the change landed."
		end,
		parameters = {
			type = "object",
			additionalProperties = false,
			properties = {
				path = { type = "string", description = "Path to the file (relative or absolute)" },
				offset = { type = "integer", description = "Line to start from (1-indexed)" },
				limit = { type = "integer", description = "Maximum number of lines to read" },
			},
			required = { "path" },
		},
		summary = function(a)
			return tool_summary("Read", a.path)
		end,
		execute = function(a, t)
			local verr = lib.validate_positive_int("read", "offset", a.offset)
				or lib.validate_positive_int("read", "limit", a.limit)
			if verr then
				return verr
			end
			---@type mare.Target?
			local target = nil
			if t and t.target and not t.target:is_local() then
				target = t.target
			end
			local fs = target and target.fs or mare.fs
			local path = target and target.fs.resolve(a.path, t.cwd) or abs(a.path)
			local st, serr, skind = fs.stat(path)
			if target and is_env_err(skind) then
				return env_error_result(target:id(), serr, skind)
			end
			if not st then
				record(path, { kind = "absent" }, target, t and t.cwd or nil) -- a later write may create it
				error("File not found: " .. a.path, 0)
			end
			if st.kind == "dir" then
				local entries, err_res = list_dir_checked(path, a.path, target)
				if not entries then
					return err_res
				end
				local names = {}
				for _, e in ipairs(entries) do
					names[#names + 1] = e.name .. (e.kind == "dir" and "/" or "")
				end
				return { content = table.concat(names, "\n") }
			end
			if st.kind ~= "file" then
				return { content = ("Cannot read %s: not a regular file"):format(a.path), is_error = true }
			end
			local ext = string.lower(string.match(path, "%.(%w+)$") or "")
			if IMAGE_EXT[ext] and mare.image then
				-- the calling agent's model; refused only when it declares no image input (unknown loads)
				local model = t and t.model
				if model == nil then
					local ok, cur = pcall(function()
						return D.svc.llm and D.svc.llm:current()
					end)
					model = ok and cur or nil
				end
				if lib.model_images(model) == false then
					local ref = model.ref or ((model.provider or "?") .. "/" .. (model.id or "?"))
					return {
						content = ("Cannot view %s: the current model (%s) does not accept image input; switch to a model that accepts images to view it"):format(
							a.path,
							ref
						),
						is_error = true,
					}
				end
				local img, err
				if target then
					local raw, rerr, rkind = target.fs.read(path)
					if not raw then
						if is_env_err(rkind) then
							return env_error_result(target:id(), rerr, rkind)
						end
						return { content = "Cannot load image: " .. tostring(rerr), is_error = true }
					end
					record(
						path,
						version_of(path, raw, nil, target, t.cwd)
							or { kind = "present", size = #raw, mtime = st.mtime, hash = mare.crypto.sha256(raw) },
						target,
						t.cwd
					)
					img, err = mare.image.to_png(mare.crypto.base64_encode(raw))
				else
					tools.observe(tools, ctx, path)
					img, err = mare.image.load(path, { max_dim = IMAGE_MAX_DIM })
				end
				if not img then
					return { content = "Cannot load image: " .. tostring(err), is_error = true }
				end
				local display_path = target and (target:id() .. ":" .. a.path) or rel(path)
				local img_text = (img.width and img.height)
						and ("Image %s (%dx%d)"):format(display_path, img.width, img.height)
					or ("Image %s"):format(display_path)
				return {
					content = {
						{
							type = "text",
							text = img_text,
						},
						{ type = "image", data = img.data, mime = img.mime, path = a.path },
					},
					details = { image = true, lines = 0 },
				}
			end
			if MEDIA_EXT[string.lower(string.match(path, "%.(%w+)$") or "")] then
				local media_result = ensure_file_media().try_read(a, t, path, st)
				if media_result then
					return media_result
				end
			end
			-- binary files are refused with their type and size, before loading them
			local sn, snerr, snkind = fs.sniff(path)
			if target and not sn then
				if is_env_err(snkind) then
					return env_error_result(target:id(), snerr, snkind)
				end
				error(snerr or ("Cannot inspect " .. a.path), 0)
			end
			if sn.binary then
				return {
					content = ("Cannot read %s: it is a binary file (%s, %d bytes). Use a tool that understands this format."):format(
						a.path,
						sn.kind,
						sn.size
					),
					is_error = true,
					error_code = result_codes().BINARY_FILE,
				}
			end
			local offset = math.tointeger(a.offset) or 1
			local limit = math.min(math.tointeger(a.limit) or MAX_LINES, MAX_LINES)
			local window_end = (limit - 1 > math.maxinteger - offset) and math.maxinteger or (offset + (limit - 1))
			local not_text = {
				content = ("Cannot read %s: invalid UTF-8 text. read shows UTF-8 text files only; convert it (e.g. iconv) or inspect it with a tool that knows its encoding."):format(
					a.path
				),
				is_error = true,
				error_code = result_codes().NOT_TEXT,
			}
			local truncated_line_set = {}
			local line_cap = math.min(READ_MAX_LINE_BYTES, MAX_BYTES)
			-- stream the file and keep only the bounded window
			local w, werr, wkind = fs.read_window(path, {
				offset = offset,
				limit = limit,
				max_line_bytes = line_cap,
				max_output_bytes = MAX_BYTES,
			})
			if not w then
				if target and is_env_err(wkind) then
					return env_error_result(target:id(), werr, wkind)
				end
				if wkind == "not_text" then
					return not_text
				end
				error(werr, 0)
			end
			record(
				path,
				{ kind = "present", size = w.size, mtime = st.mtime, hash = w.hash },
				target,
				t and t.cwd or nil
			)
			local sel, total = w.lines, w.total
			local streamed_truncated = w.truncated == true
			if type(w.truncated_lines) == "table" then
				for _, idx in ipairs(w.truncated_lines) do
					truncated_line_set[idx] = true
				end
			end
			for i = 1, #sel do
				local line = sel[i]
				if truncated_line_set[i] or #line > line_cap then
					line = mare.text.cut(line, line_cap) .. " ... [line truncated at " .. line_cap .. " bytes]"
				end
				-- the absolute line number, before the byte budget below so it counts the prefixes
				sel[i] = tostring(offset + i - 1) .. "\t" .. line
			end
			local body = table.concat(sel, "\n")
			-- head truncation by bytes too
			local cut, info = mare.text.truncate(body, { max_lines = limit, max_bytes = MAX_BYTES, keep = "head" })
			local last = math.min(total, window_end)
			if info.truncated then
				if info.shown_lines > 0 then
					body = string.gsub(cut, "\n%[… %d+ lines omitted …%]$", "")
					last = offset + info.shown_lines - 1
				else
					body = ("[line %d omitted: exceeds %d-byte budget]"):format(offset, MAX_BYTES)
					last = math.min(total, offset)
				end
			elseif streamed_truncated then
				if #sel > 0 then
					last = offset + #sel - 1
				else
					body = ("[line %d omitted: exceeds %d-byte budget]"):format(offset, MAX_BYTES)
					last = math.min(total, offset)
				end
			end
			if offset > total and (total > 0 or offset > 1) then
				body = ("[offset %d is past end of file (%d %s)]"):format(
					offset,
					total,
					total == 1 and "line" or "lines"
				)
				last = total
			elseif last < total then
				body = body
					.. ("\n\n[lines %d-%d of %d; continue with offset=%d]"):format(offset, last, total, last + 1)
			end
			return {
				content = body,
				no_truncate = true,
				details = { lines = (last >= offset) and (last - offset + 1) or 0, total = total },
			}
		end,
		render = function(a, res)
			local n = res.details and res.details.lines or 0
			return ui.Line({ ui.Span(("Read %d line%s"):format(n, n == 1 and "" or "s")):hl("MareMuted") })
		end,
	})

	tools.register(tools, ctx, "write", {
		access = function(a)
			return {
				{ kind = "file", op = "read", path = a.path, recursive = false },
				{ kind = "file", op = "write", path = a.path, recursive = false },
				{ kind = "file", op = "create", path = a.path, recursive = false },
			}
		end,
		target = { "fs" },
		sensitive_inputs = { "content" },
		side_effect = "write",
		idempotent = true, -- writing the same content twice leaves the same file
		snippet = "Create or overwrite files",
		guidelines = { "Use write only for new files or complete rewrites." },
		-- the second sentence prevents truncated writes
		description = "Write content to a file, creating parent directories. To overwrite an existing file, read it first."
			.. " `content` is written exactly as given — always the complete file, never a placeholder or an excerpt.",
		parameters = {
			type = "object",
			additionalProperties = false,
			properties = {
				path = { type = "string", description = "File path" },
				content = { type = "string", description = "The complete file content." },
			},
			required = { "path", "content" },
		},
		summary = function(a)
			return tool_summary("Write", a.path)
		end,
		execute = function(a, t)
			---@type mare.Target?
			local target = (t and t.target and not t.target:is_local()) and t.target or nil
			local base_cwd = t and t.cwd or nil
			local path = abs(a.path, target, base_cwd)
			local gopts = target
					and {
						target = target,
						cwd = base_cwd,
						preview_hashes = t.preview_hashes,
						realpaths = t.remote_realpaths,
					}
				or (t and t.preview_hashes and { preview_hashes = t.preview_hashes } or nil)
			return tools.with_file_lock(tools, ctx, { path }, function()
				local cur, gerr, gcode = guard(path, "write", "write", gopts)
				if not cur then
					return {
						content = gerr,
						is_error = true,
						error_code = is_env_err(gcode) and gcode or result_codes().FS_GUARD,
					}
				end
				local old = cur.data
				local ok, werr, wcode = commit(path, a.content, cur, "write", gopts)
				if not ok then
					return {
						content = werr,
						is_error = true,
						error_code = is_env_err(wcode) and wcode or result_codes().FS_GUARD,
					}
				end
				local lines = #mare.text.split_lines(a.content)
				local dpath = display_rel(path, target, base_cwd)
				-- a new file: its content is the call's own `content` argument, stored once; old
				-- bytes that aren't UTF-8 have no text diff (`replaced`: the view shows the result text)
				local details =
					{ version = 2, path = path, replaced = old and true or nil, env = target and target:id() or nil }
				if old and mare.text.is_utf8(old) then
					details = stored_change(path, old, a.content, target, base_cwd)
					details.replaced = true
				end
				return {
					content = (old and "Updated " or "Created ")
						.. dpath
						.. (" (%d line%s)"):format(lines, lines == 1 and "" or "s"),
					details = details,
					display = details.diff and stored_display(dpath, details) or nil,
					changes = live_file_change(path, old, a.content, details.diff),
				}
			end, gopts)
		end,
		-- the approval dialog's diff: the file as it is against the new content
		preview = function(a, call_cwd, target, preview_pins)
			local is_rem = target ~= nil and not target:is_local()
			local path = resolve_preview_path(a.path, call_cwd, target)
			if not path then
				return nil
			end
			local old, existed = preview_read(path, target)
			local is_new = false
			if old == nil then
				if existed then
					return nil
				end
				if is_rem then
					local ex, _, ekind = target.fs.exists(path)
					if is_env_err(ekind) or ex then
						return nil
					end
				elseif mare.fs.exists(path) then
					return nil
				end
				old = ""
				is_new = true
			end
			if type(preview_pins) == "table" then
				if is_new then
					preview_pins[path] = false
				else
					preview_pins[path] = mare.crypto.sha256(old)
				end
			end
			local dpath = display_rel(path, target, call_cwd)
			local full_path = is_rem and (target:id() .. ":" .. path) or path
			return edit_result_display(dpath, old, a.content or "", { full_path = full_path, is_new = is_new })
		end,
		render = function(a, res, expanded)
			if res.is_error then
				return nil
			end
			local d = res.details or {}
			local dpath = d.env and (d.env .. ":" .. tostring(d.path or a.path or "")) or rel(d.path)
			if d.diff then
				return stored_display(dpath, d)
			elseif d.replaced then
				return nil
			end
			-- a created file: version 2 keeps no copy of the content (it is the call's argument)
			local new = a.content or ""
			local n = #mare.text.split_lines(new)
			if expanded then
				return ui.Code(new, string.match(d.path or "", "%.(%w+)$") or "")
			end
			return ui.Line({ ui.Span(("Wrote %d line%s"):format(n, n == 1 and "" or "s")):hl("MareMuted") })
		end,
	})

	local replace_params = {
		type = "object",
		additionalProperties = false,
		properties = {
			path = { type = "string", description = "Path to the file to edit" },
			old_string = {
				type = "string",
				description = "Exact text to replace, copied without read's line-number prefix and tab (must be unique"
					.. " unless replace_all)",
			},
			new_string = { type = "string", description = "Replacement text" },
			replace_all = {
				type = "boolean",
				description = "Replace every occurrence instead of requiring a single match",
			},
		},
		required = { "path", "old_string", "new_string" },
	}

	tools.register(tools, ctx, "edit", {
		access = function(a)
			return {
				{ kind = "file", op = "read", path = a.path, recursive = false },
				{ kind = "file", op = "write", path = a.path, recursive = false },
			}
		end,
		target = { "fs" },
		sensitive_inputs = { "old_string", "new_string" },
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
			return tool_summary("Edit", a.path)
		end,
		execute = function(a, t)
			---@type mare.Target?
			local target = (t and t.target and not t.target:is_local()) and t.target or nil
			local base_cwd = t and t.cwd or nil
			local path = abs(a.path, target, base_cwd)
			local gopts = target
					and {
						target = target,
						cwd = base_cwd,
						preview_hashes = t.preview_hashes,
						realpaths = t.remote_realpaths,
					}
				or (t and t.preview_hashes and { preview_hashes = t.preview_hashes } or nil)
			if not target and not mare.fs.exists(path) then
				return { content = "File not found: " .. a.path, is_error = true }
			end
			return tools.with_file_lock(tools, ctx, { path }, function()
				local cur, gerr, gcode = guard(path, "edit", "edit", gopts)
				if not cur then
					return {
						content = gerr,
						is_error = true,
						error_code = is_env_err(gcode) and gcode or result_codes().FS_GUARD,
					}
				end
				local old = cur.data
				local new, e, ecode = mare.text.replace(old, a.old_string or "", a.new_string or "", a.replace_all)
				if not new then
					local codes = result_codes()
					local replace_codes = {
						ambiguous = codes.AMBIGUOUS_EDIT,
						not_found = codes.EDIT_NOT_FOUND,
						whitespace_only = codes.EDIT_WHITESPACE_ONLY,
						empty_old = codes.EDIT_EMPTY_OLD,
						no_change = codes.EDIT_NO_CHANGE,
					}
					return {
						content = tostring(e),
						is_error = true,
						error_code = replace_codes[ecode] or codes.EDIT_NOT_FOUND,
					}
				end
				local ok, werr, wcode = commit(path, new, cur, "edit", gopts)
				if not ok then
					return {
						content = werr,
						is_error = true,
						error_code = is_env_err(wcode) and wcode or result_codes().FS_GUARD,
					}
				end
				local details, add, del = stored_change(path, old, new, target, base_cwd)
				local out = ("Edited %s (+%d -%d)"):format(display_rel(path, target, base_cwd), add, del)
				return {
					content = out,
					details = details,
					changes = live_file_change(path, old, new, details.diff),
				}
			end, gopts)
		end,
		-- the approval dialog's diff: the replacement applied in memory (nothing when it
		-- wouldn't apply — the call then fails with its own error)
		preview = function(a, call_cwd, target, preview_pins)
			local path = resolve_preview_path(a.path, call_cwd, target)
			if not path then
				return nil
			end
			local old = preview_read(path, target)
			if not old then
				return nil
			end
			local new = mare.text.replace(old, a.old_string or "", a.new_string or "", a.replace_all)
			if not new then
				return nil
			end
			if type(preview_pins) == "table" then
				preview_pins[path] = mare.crypto.sha256(old)
			end
			local is_rem = target ~= nil and not target:is_local()
			local dpath = display_rel(path, target, call_cwd)
			local full_path = is_rem and (target:id() .. ":" .. path) or path
			return edit_result_display(dpath, old, new, { full_path = full_path })
		end,
		render = function(a, res)
			if res.is_error then
				return nil
			end
			local d = res.details or {}
			local dpath = d.env and (d.env .. ":" .. tostring(d.path or a.path or "")) or rel(d.path or a.path or "")
			return stored_display(dpath, d)
		end,
	})

	local function register_ls()
		tools.register(tools, ctx, "ls", {
			access = function(a)
				return { { kind = "file", op = "read", path = a.path or ".", recursive = false } }
			end,
			target = { "fs" },
			side_effect = "read",
			snippet = "List directory contents",
			description = "List a directory (dirs end with /). Includes dotfiles; up to "
				.. LS_LIMIT
				.. " entries by default.",
			parameters = {
				type = "object",
				additionalProperties = false,
				properties = {
					path = { type = "string", description = "Directory (default: cwd)" },
					limit = { type = "integer", description = "Maximum entries (default " .. LS_LIMIT .. ")" },
				},
			},
			summary = function(a)
				return tool_summary("List", a.path or ".")
			end,
			execute = function(a, t)
				local verr = lib.validate_positive_int("ls", "limit", a.limit)
				if verr then
					return verr
				end
				---@type mare.Target?
				local target = nil
				if t and t.target and not t.target:is_local() then
					target = t.target
				end
				local fs = target and target.fs or mare.fs
				local dir = target and target.fs.resolve(a.path or ".", t.cwd) or abs(a.path or ".")
				local st, serr, skind = fs.stat(dir)
				if target and is_env_err(skind) then
					return env_error_result(target:id(), serr, skind)
				end
				if not st then
					return { content = "Not found: " .. (a.path or "."), is_error = true }
				end
				if st.kind ~= "dir" then
					return { content = "Not a directory: " .. (a.path or "."), is_error = true }
				end
				local entries, err_res = list_dir_checked(dir, a.path or ".", target)
				if not entries then
					return err_res
				end
				local limit = a.limit or LS_LIMIT
				local out, n = {}, 0
				for _, e in ipairs(entries) do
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
