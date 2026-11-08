-- tools: registry (validation, execution, timeout, result truncation) + read/write/edit/bash.
-- Edit tool per model (SPEC §5.4): edit_mode = "auto" | "hashline" | "apply_patch" | "replace".
--
-- Tool definition:
--   { description=, parameters=<JSON schema>, execute=function(args, tctx) -> result,
--     summary=function(args) -> "Read(src/main.rs)" , render=function(args, result, expanded) -> node,
--     enabled=function(model, mode) -> bool }
-- result = { content=string|blocks, is_error=bool, details=table, display=node }

local MAX_LINES = 2000
local MAX_BYTES = 50 * 1024

return {
	name = "tools",
	-- config functions this plugin offers to init.lua (installed by the core before init.lua runs)
	config_api = {
		--- mare.tool.command { name, description, command = {..., "{param}"}, params, anchors }
		["tool.command"] = function(C, def)
			C.tool_commands = C.tool_commands or {}
			table.insert(C.tool_commands, def)
		end,
		--- mare.tools.disable { "ls", ... }
		["tools.disable"] = function(C, names)
			C.tools_disabled = C.tools_disabled or {}
			for _, n in ipairs(names) do
				table.insert(C.tools_disabled, n)
			end
		end,
	},
	provide = { "tools" },
	optional = { "llm" },
	config = {
		edit_mode = "auto",
		timeout_ms = 600000, -- generic per-tool timeout
		bash_timeout_ms = 120000,
		shell = nil, -- defaults to $SHELL or bash
		prelude = nil, -- string or list run before every shell command (bash tool, `!cmd`), e.g. 'eval "$(mise env -s bash)"'
	},
	apply = function(ctx, cfg)
		-- name -> stack of definitions: a later registration shadows an earlier one and, when
		-- its owner is disposed, the previous definition comes back (Cordis-style).
		local stacks = {}
		local registry = setmetatable({}, {
			__index = function(_, name)
				local st = stacks[name]
				return st and st[#st] or nil
			end,
		})
		local order = {}

		local tools = {}

		function tools.register(_, caller, name, def)
			def.name = name
			local st = stacks[name]
			if not st then
				st = {}
				stacks[name] = st
				table.insert(order, name)
			end
			table.insert(st, def)
			caller:on_dispose(function()
				local i = table.find(st, def)
				if i then
					table.remove(st, i)
				end
				if #st == 0 then
					stacks[name] = nil
					local j = table.find(order, name)
					if j then
						table.remove(order, j)
					end
				end
			end)
		end

		function tools.get(_, _, name)
			return registry[name]
		end
		--- readonly(name) -> true when the tool declares it has no side effects (may run in parallel)
		function tools.readonly(_, _, name)
			local d = registry[name]
			return d ~= nil and d.readonly == true
		end
		function tools.list(_, _)
			local out = {}
			for _, n in ipairs(order) do
				out[#out + 1] = registry[n]
			end
			return out
		end

		local function edit_mode(model)
			local mode = cfg.edit_mode
			if mode == "auto" then
				if model and model.edit_tool then
					return model.edit_tool
				end
				local id = model and string.lower(model.id or "") or ""
				if
					(model and model.provider == "openai")
					or string.find(id, "gpt", 1, true)
					or string.find(id, "codex", 1, true)
				then
					return "apply_patch"
				end
				return "hashline"
			end
			return mode
		end
		function tools.edit_mode(_, _, model)
			return edit_mode(model)
		end

		--- one-line snippets for the system prompt (pi: "- read: Read file contents")
		function tools.snippets(_, _, model)
			local mode = edit_mode(model)
			local out = {}
			for _, n in ipairs(order) do
				local d = registry[n]
				if
					d.snippet
					and (not d.enabled or d.enabled(model, mode))
					and not (tools.is_disabled and tools.is_disabled(tools, ctx, n))
				then
					out[#out + 1] = { name = n, snippet = d.snippet, guidelines = d.guidelines }
				end
			end
			return out
		end

		--- definitions(model, names?) -> request tool list
		function tools.definitions(_, _, model, names)
			local mode = edit_mode(model)
			local out = {}
			for _, n in ipairs(order) do
				local d = registry[n]
				local ok = not (tools.is_disabled and tools.is_disabled(tools, ctx, n))
				if names and not table.find(names, n) then
					ok = false
				end
				local only = mare.config.tools_enabled -- `--tools a,b,c`
				if only and #only > 0 and not table.find(only, n) then
					ok = false
				end
				if ok and d.enabled then
					ok = d.enabled(model, mode)
				end
				if ok then
					local desc = d.description
					if type(desc) == "function" then
						desc = desc(model, mode)
					end
					local params = d.parameters
					if type(params) == "function" then
						params = params(model, mode)
					end
					out[#out + 1] = { name = n, description = desc, parameters = params }
				end
			end
			return out
		end

		local function validate(def, args)
			local schema = type(def.parameters) == "table" and def.parameters or nil
			if not schema then
				return nil
			end
			for _, req in ipairs(schema.required or {}) do
				if args[req] == nil then
					return ("missing required parameter `%s`"):format(req)
				end
			end
			for k, v in pairs(args) do
				local p = schema.properties and schema.properties[k]
				if p and p.type then
					local t = type(v)
					local want = p.type
					local okt = (want == "string" and t == "string")
						or (want == "number" and t == "number")
						or (want == "integer" and t == "number")
						or (want == "boolean" and t == "boolean")
						or ((want == "array" or want == "object") and t == "table")
					if not okt then
						return ("parameter `%s` must be %s"):format(k, want)
					end
				end
			end
			return nil
		end

		--- SPEC §5.5 / pi truncate.ts: 2000 lines or 50KB, keep head and tail, mark the omission.
		local function truncate_result(res)
			if type(res.content) ~= "string" or res.no_truncate then
				return res
			end
			local text, info = mare.text.truncate(res.content, {
				max_lines = MAX_LINES,
				max_bytes = MAX_BYTES,
				keep = "middle",
				max_line_chars = res.max_line_chars or 0,
			})
			if info.truncated then
				res.content = text
					.. ("\n[output truncated: %d of %d lines shown]"):format(info.shown_lines, info.total_lines)
				res.truncated = true
			end
			return res
		end

		--- execute(call, {cancel, on_update}) -> result
		function tools.execute(_, _, call, opts)
			local def = registry[call.name]
			if not def or (tools.is_disabled and tools.is_disabled(tools, ctx, call.name)) then
				return { content = "Unknown tool: " .. tostring(call.name), is_error = true }
			end
			local args = call.arguments or {}
			if type(args) == "string" then
				args = mare.json.decode(args) or {}
			end
			local verr = validate(def, args)
			if verr then
				return { content = "Invalid arguments: " .. verr, is_error = true }
			end
			local tctx = { cancel = opts and opts.cancel, update = opts and opts.on_update, cwd = mare.cwd }
			local timeout = def.timeout_ms or cfg.timeout_ms
			local done, ok, res = mare.task.timeout(timeout, function()
				return pcall(def.execute, args, tctx)
			end)
			if not done then
				return { content = ("Tool timed out after %d ms"):format(timeout), is_error = true }
			end
			if not ok then
				return { content = tostring(res), is_error = true }
			end
			if type(res) == "string" then
				res = { content = res }
			end
			return truncate_result(res or { content = "" })
		end

		---------------------------------------------------------------------------
		-- built-in tools
		---------------------------------------------------------------------------

		local function abs(p)
			return mare.fs.resolve(p)
		end
		local function rel(p)
			local cwd = mare.cwd .. "/"
			if string.sub(p, 1, #cwd) == cwd then
				return string.sub(p, #cwd + 1)
			end
			return p
		end
		local function short(p)
			return rel(abs(p or ""))
		end

		-- no read-before-edit guard (pi / Codex behaviour); hashline anchors already detect
		-- edits against stale reads
		tools.note_read = function() end

		local function edit_result_display(path, old, new)
			return ui.Diff({ old = old or "", new = new, path = path })
		end

		local IMAGE_EXT =
			{ png = "image/png", jpg = "image/jpeg", jpeg = "image/jpeg", gif = "image/gif", webp = "image/webp" }

		tools.register(tools, ctx, "read", {
			readonly = true,
			snippet = "Read file contents",
			guidelines = { "Use read to examine files instead of cat or sed." },
			description = function(_, mode)
				local d = "Read a file. Output is truncated to "
					.. MAX_LINES
					.. " lines or 50KB; use offset/limit for large files."
				if mode == "hashline" then
					d = d .. " Lines are prefixed `LINE:HASH|` anchors for the edit tool."
				end
				return d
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
					local img, err = mare.image.load(path, { max_dim = 2000 })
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
				local data = assert(mare.fs.read(path))
				if string.find(string.sub(data, 1, 8000), "\0", 1, true) then
					return { content = ("Binary file (%d bytes): %s"):format(st.size, a.path) }
				end
				local offset = math.max(1, a.offset or 1)
				local mode = edit_mode(ctx.llm and ctx.llm:current() or nil)
				local limit = a.limit or MAX_LINES
				local body
				local lines = mare.text.split_lines(data)
				local total = #lines
				if mode == "hashline" then
					body = mare.text.hashline_render(data, offset, limit)
				else
					local sel = {}
					for i = offset, math.min(total, offset + limit - 1) do
						sel[#sel + 1] = lines[i]
					end
					body = table.concat(sel, "\n")
				end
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
				return ui.Line({ ui.Span(("Read %d lines"):format(n)):hl("MareMuted") })
			end,
		})

		tools.register(tools, ctx, "write", {
			snippet = "Create or overwrite files",
			guidelines = { "Use write only for new files or complete rewrites." },
			description = "Write content to a file, creating parent directories. Overwrites existing files (read them first).",
			parameters = {
				type = "object",
				properties = {
					path = { type = "string", description = "File path" },
					content = { type = "string", description = "Full file content" },
				},
				required = { "path", "content" },
			},
			summary = function(a)
				return ("Write(%s)"):format(short(a.path))
			end,
			execute = function(a)
				local path = abs(a.path)
				local old = mare.fs.read(path)
				assert(mare.fs.write(path, a.content))
				local lines = #mare.text.split_lines(a.content)
				return {
					content = (old and "Updated " or "Created ") .. rel(path) .. (" (%d lines)"):format(lines),
					details = { path = path, old = old, new = a.content },
					display = old and edit_result_display(rel(path), old, a.content) or nil,
				}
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
				return ui.Line({ ui.Span(("Wrote %d lines"):format(n)):hl("MareMuted") })
			end,
		})

		local hashline_params = {
			type = "object",
			properties = {
				path = { type = "string" },
				edits = {
					type = "array",
					description = "Edits referencing anchors from the latest read. Ops: replace {start, end?, lines}, insert_after {anchor, lines}, insert_before {anchor, lines}, delete {start, end?}. Anchors look like `12:a3`.",
					items = {
						type = "object",
						properties = {
							op = { type = "string", enum = { "replace", "insert_after", "insert_before", "delete" } },
							start = { type = "string" },
							["end"] = { type = "string" },
							anchor = { type = "string" },
							lines = { type = "array", items = { type = "string" } },
						},
						required = { "op" },
					},
				},
			},
			required = { "path", "edits" },
		}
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
			enabled = function(_, mode)
				return mode == "hashline" or mode == "replace"
			end,
			snippet = "Make precise file edits",
			guidelines = { "Read a file before editing it; prefer edit over write for changes to existing files." },
			description = function(_, mode)
				if mode == "hashline" then
					return "Edit a file by `LINE:HASH` anchors from your latest read; don't repeat old text. Stale anchors are rejected — re-read then."
				end
				return "Replace exact text in a file. old_string must match exactly once unless replace_all."
			end,
			parameters = function(_, mode)
				return mode == "hashline" and hashline_params or replace_params
			end,
			summary = function(a)
				return ("Edit(%s)"):format(short(a.path))
			end,
			execute = function(a)
				local path = abs(a.path)
				local old = mare.fs.read(path)
				if not old then
					return { content = "File not found: " .. a.path, is_error = true }
				end
				local new, e
				if a.edits then
					new, e = mare.text.hashline_apply(old, a.edits)
				else
					new, e = mare.text.replace(old, a.old_string or "", a.new_string or "", a.replace_all)
				end
				if not new then
					return { content = tostring(e), is_error = true }
				end
				assert(mare.fs.write(path, new))
				local add, del = mare.text.diff_stats(old, new)
				local out = ("Edited %s (+%d -%d)"):format(rel(path), add, del)
				if a.edits then
					-- give fresh anchors around the change so follow-up edits don't need a re-read
					out = out .. "\n" .. mare.text.diff(old, new, { context = 2 })
				end
				return { content = out, details = { path = path, old = old, new = new } }
			end,
			render = function(a, res)
				if res.is_error then
					return nil
				end
				local d = res.details or {}
				return edit_result_display(rel(d.path or a.path), d.old, d.new)
			end,
		})

		local shell = cfg.shell or mare.env("SHELL") or "bash"
		if not string.find(shell, "bash") and not string.find(shell, "zsh") then
			shell = "bash"
		end

		--- shell_command(cmd) -> program, args : applies the configured shell and prelude
		function tools.shell_command(_, _, cmd)
			local pre = cfg.prelude
			if type(pre) == "table" then
				pre = table.concat(pre, "\n")
			end
			if pre and pre ~= "" then
				cmd = pre .. "\n" .. cmd
			end
			return shell, { "-lc", cmd }
		end

		--- process_env(extra?) -> env for spawned commands (MARE_* + non-interactive defaults)
		function tools.process_env(_, _, extra)
			local env = { TERM = "dumb", PAGER = "cat", GIT_PAGER = "cat", NO_COLOR = "1", MARE_CWD = mare.cwd }
			local m = ctx.llm and ctx.llm:current()
			if m then
				env.MARE_MODEL = m.ref
				env.MARE_EFFORT = ctx.llm:effort() or ""
			end
			local ok, st = pcall(function()
				return ctx.agent and ctx.agent:state()
			end)
			if ok and st and st.session_id then
				env.MARE_SESSION_ID = st.session_id
			end
			for k, v in pairs(extra or {}) do
				env[k] = v
			end
			return env
		end
		tools.register(tools, ctx, "bash", {
			snippet = "Execute bash commands (ls, rg, fd, etc.)",
			guidelines = { "Use bash for file operations like ls, rg, fd." },
			description = "Execute a bash command in the working directory. Returns stdout and stderr, truncated to "
				.. MAX_LINES
				.. " lines or 50KB (head and tail kept). Optional timeout_ms.",
			parameters = {
				type = "object",
				properties = {
					command = { type = "string", description = "Shell command to execute" },
					timeout_ms = { type = "integer", description = "Timeout in milliseconds (default 120000)" },
				},
				required = { "command" },
			},
			timeout_ms = 24 * 3600 * 1000, -- bash enforces its own timeout
			summary = function(a)
				local c = string.gsub(a.command or "", "\n.*", " …")
				return ("Bash(%s)"):format(c)
			end,
			execute = function(a, t)
				local tail = "" -- last few KB only, for the live view (full output comes from proc.run)
				local last = 0
				local prog, args = tools.shell_command(tools, ctx, a.command)
				local r = mare.proc.run({
					cmd = prog,
					args = args,
					stderr = "merge",
					timeout_ms = a.timeout_ms or cfg.bash_timeout_ms,
					cancel = t.cancel,
					env = tools.process_env(tools, ctx),
					on_output = function(chunk)
						tail = tail .. chunk
						if #tail > 8192 then
							tail = string.sub(tail, -4096)
						end
						local now = mare.task.clock()
						if t.update and now - last > 150 then
							last = now
							t.update({ output = tail })
						end
					end,
				})
				local out = mare.text.sanitize(r.stdout or "")
				local parts = { out }
				-- pi: when the output will be truncated, keep the full text in a file the model can read
				local _, nlines = string.gsub(out, "\n", "")
				if #out > MAX_BYTES or nlines > MAX_LINES then
					local spill = ("%s/spill/bash-%s-%s.log"):format(
						mare.paths.state,
						mare.date("%Y%m%d-%H%M%S"),
						mare.crypto.random_hex(3)
					)
					if mare.fs.write(spill, out) then
						parts[#parts + 1] = ("\n[full output: %s]"):format(spill)
					end
				end
				if r.timed_out then
					parts[#parts + 1] = "\n[command timed out]"
				end
				if r.cancelled then
					parts[#parts + 1] = "\n[command aborted]"
				end
				if r.code and r.code ~= 0 then
					parts[#parts + 1] = ("\n[exit code %d]"):format(r.code)
				end
				local text = table.concat(parts)
				if text == "" then
					text = "(no output)"
				end
				-- search output: cap each line at 500 chars (pi GREP_MAX_LINE_LENGTH)
				local first = string.match(a.command or "", "^%s*(%S+)")
				local search = first == "rg"
					or first == "grep"
					or first == "ag"
					or first == "fd"
					or first == "find"
					or first == "git"
				return {
					content = text,
					max_line_chars = search and 500 or nil,
					is_error = (r.code ~= 0) or r.timed_out or r.cancelled,
					details = { code = r.code, output = out },
				}
			end,
			render = function(a, res, expanded)
				local out = (res.details and res.details.output)
					or (type(res.content) == "string" and res.content)
					or ""
				out = string.gsub(out, "%s+$", "")
				if out == "" then
					return ui.Line({ ui.Span("(no output)"):hl("MareDim") })
				end
				local body = ui.Paragraph(ui.Line({ ui.Span(out):hl("MareMuted") }))
				if expanded then
					return body
				end
				return ui.Clip(body, 5, false)
			end,
		})

		tools.register(tools, ctx, "ls", {
			readonly = true,
			snippet = "List directory contents",
			description = "List a directory (dirs end with /). Includes dotfiles; up to 500 entries by default.",
			parameters = {
				type = "object",
				properties = {
					path = { type = "string", description = "Directory (default: cwd)" },
					limit = { type = "integer", description = "Maximum entries (default 500)" },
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
				local limit = a.limit or 500
				local out, n = {}, 0
				for _, e in ipairs(mare.fs.list(dir)) do
					n = n + 1
					if n <= limit then
						out[#out + 1] = e.name .. (e.kind == "dir" and "/" or "")
					end
				end
				if n > limit then
					out[#out + 1] = ("[… %d more entries]"):format(n - limit)
				end
				if n == 0 then
					out[1] = "(empty directory)"
				end
				return { content = table.concat(out, "\n"), details = { count = n } }
			end,
			render = function(_, res)
				return ui.Line({
					ui.Span(("Listed %d entries"):format(res.details and res.details.count or 0)):hl("MareMuted"),
				})
			end,
		})

		---------------------------------------------------------------------------
		-- user-defined command tools (SPEC §5.6): mare.tool.command { name, command = {...}, params, anchors }
		---------------------------------------------------------------------------
		local function anchorize(text)
			local cache = {}
			local function line_hash(path, n)
				local lines = cache[path]
				if lines == nil then
					local data = mare.fs.read(path)
					lines = data and mare.text.split_lines(data) or false
					cache[path] = lines
				end
				local l = lines and lines[n]
				return l and mare.text.hashline_hash(l)
			end
			local out = {}
			for line in string.gmatch(text, "[^\n]+") do
				local path, n, rest = string.match(line, "^(.-):(%d+):(.*)$")
				local h = path and line_hash(path, tonumber(n))
				out[#out + 1] = h and ("%s:%s:%s|%s"):format(path, n, h, rest) or line
			end
			return table.concat(out, "\n")
		end

		function tools.command(self, caller, def)
			local props, required = {}, {}
			for pname, p in pairs(def.params or {}) do
				props[pname] = { type = p.type or "string", description = p.description }
				if p.required then
					required[#required + 1] = pname
				end
			end
			table.sort(required)
			local first = def.command[1]
			self.register(self, caller, def.name, {
				snippet = def.snippet or def.description,
				readonly = def.readonly ~= false,
				description = def.description
					.. (def.anchors and " Result lines carry `LINE:HASH` anchors usable with edit." or ""),
				parameters = { type = "object", properties = props, required = mare.json.array(required) },
				timeout_ms = def.timeout_ms,
				summary = function(a)
					local parts = {}
					for _, pn in ipairs(required) do
						parts[#parts + 1] = tostring(a[pn])
					end
					return ("%s(%s)"):format(def.name, table.concat(parts, ", "))
				end,
				execute = function(a, t)
					local argv = {}
					for i, item in ipairs(def.command) do
						if i > 1 then
							local only = string.match(item, "^{([%w_]+)}$")
							if only then
								local v = a[only]
								if v == nil and def.params[only] then
									v = def.params[only].default
								end
								if v ~= nil then
									argv[#argv + 1] = tostring(v)
								end
							else
								argv[#argv + 1] = (
									string.gsub(item, "{([%w_]+)}", function(k)
										local v = a[k]
										if v == nil and def.params[k] then
											v = def.params[k].default
										end
										return v ~= nil and tostring(v) or ""
									end)
								)
							end
						end
					end
					local r = mare.proc.run({
						cmd = first,
						args = argv,
						stderr = "merge",
						cancel = t.cancel,
						env = tools.process_env(tools, ctx),
						timeout_ms = def.timeout_ms or cfg.bash_timeout_ms,
					})
					local out = mare.text.sanitize(r.stdout or "")
					if def.anchors then
						out = anchorize(out)
					end
					if out == "" then
						out = (r.code == 1) and "No results." or "(no output)"
					end
					return {
						content = out,
						is_error = r.code ~= 0 and r.code ~= 1,
						max_line_chars = 500,
						details = { output = out },
					}
				end,
				render = function(_, res, expanded)
					local text = string.gsub((res.details and res.details.output) or "", "%s+$", "")
					local n = select(2, string.gsub(text, "\n", "")) + (text ~= "" and 1 or 0)
					if not expanded then
						return ui.Line({ ui.Span(("%d lines"):format(n)):hl("MareMuted") })
					end
					return ui.Paragraph(ui.Line({ ui.Span(text):hl("MareMuted") }))
				end,
			})
		end

		for _, def in ipairs(mare.config.tool_commands or {}) do
			local ok, err = pcall(tools.command, tools, ctx, def)
			if not ok then
				ctx:log("warn", "tool.command " .. tostring(def.name) .. ": " .. tostring(err))
			end
		end

		-- mare.tools.disable { ... }: hidden from requests and refused at execution
		local disabled = {}
		for _, n in ipairs(mare.config.tools_disabled or {}) do
			disabled[n] = true
		end
		function tools.disable(_, _, name)
			disabled[name] = true
		end
		function tools.enable(_, _, name)
			disabled[name] = nil
		end
		tools.is_disabled = function(_, _, name)
			return disabled[name] == true
		end

		ctx:provide("tools", tools)
	end,
}
