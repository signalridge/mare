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
		bash_max_timeout_ms = 600000,
		bash_read_bytes = 4 * 1024 * 1024, -- most output a finished command returns from its job buffer
		max_lines = MAX_LINES, -- tool output truncation (pi defaults)
		max_bytes = MAX_BYTES,
		max_line_chars = 500, -- search output: per-line cap (pi GREP_MAX_LINE_LENGTH)
		image_max_dim = 2000, -- images read by `read` are downscaled to fit
		ls_limit = 500, -- default `ls` entry limit
		live_tail_bytes = 4096, -- running-command output shown in the UI
		update_interval_ms = 150, -- UI update throttle for running commands
		cancel_grace_ms = 2000, -- after cancellation, how long a tool may take to stop by itself
		shell = nil, -- path of the shell; default: $SHELL (bash/zsh) or bash; Windows: Git Bash (SPEC §2.2)
		-- Windows: also offer a `powershell` tool (pwsh, else Windows PowerShell). "replace" swaps it
		-- in for the model-facing bash tool (`!cmd` keeps using bash)
		powershell = "auto", -- "auto" (on Windows) | true | false | "replace"
		prelude = nil, -- string or list run before every shell command (bash tool, `!cmd`), e.g. 'eval "$(mise env -s bash)"'
	},
	apply = function(ctx, cfg)
		MAX_LINES, MAX_BYTES = cfg.max_lines, cfg.max_bytes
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

		--- side effects (SPEC §3.6): side_effect = "read" | "write" (local files only) |
		--- "external" (anything beyond this machine's files: shell, network, git push…), plus
		--- `idempotent`. Undeclared tools are treated as external and non-idempotent; a
		--- `readonly = true` tool is "read". `unconfined = true` marks tools executed outside this
		--- process (MCP servers, RPC hosts): the local sandbox can't confine them.
		local function normalize(def)
			if def.side_effect == nil then
				def.side_effect = def.readonly == true and "read" or "external"
			end
			if def.readonly == nil then
				def.readonly = def.side_effect == "read"
			end
			if def.idempotent == nil then
				def.idempotent = def.side_effect == "read"
			end
			def.unconfined = def.unconfined == true
			-- `param_order = {...}`: the order the model sees parameters in (JSON keys are
			-- otherwise sorted); carried as a schema hint that the JSON encoder applies and drops
			if def.param_order and type(def.parameters) == "table" then
				def.parameters["x-mare-order"] = def.param_order
			end
		end

		function tools.register(_, caller, name, def)
			def.name = name
			normalize(def)
			local st = stacks[name]
			if not st then
				st = {}
				stacks[name] = st
				table.insert(order, name)
			end
			table.insert(st, def)
			def._running = {} -- cancel tokens of calls in flight (cancelled when the owner goes away)
			caller:on_dispose(function()
				-- hot reload / unload (SPEC §3.6): calls of this definition still running are
				-- cancelled, whoever started them
				for tok in pairs(def._running or {}) do
					tok:cancel()
				end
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
		--- concurrency_safe(call) -> bool: may this call overlap other safe calls (dsh
		--- isConcurrencySafe)? A tool may decide per call from its arguments with
		--- `concurrency_safe = function(args) -> bool` (or a boolean); the default is `readonly`.
		--- An error in the predicate counts as unsafe (the call runs alone).
		function tools.concurrency_safe(_, _, call)
			local d = registry[call.name]
			if not d then
				return false
			end
			local f = d.concurrency_safe
			if type(f) == "function" then
				local args = call.arguments
				if type(args) == "string" then
					args = mare.json.decode(args) or {}
				end
				local ok, v = pcall(f, args or {})
				return ok and v == true
			elseif type(f) == "boolean" then
				return f
			end
			return d.readonly == true
		end
		--- side_effect(name) -> side_effect, idempotent, unconfined
		function tools.side_effect(_, _, name)
			local d = registry[name]
			if not d then
				return "external", false, false
			end
			return d.side_effect, d.idempotent == true, d.unconfined == true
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
		local function truncate_text(text, max_lines, max_bytes, line_chars)
			local out, info = mare.text.truncate(text, {
				max_lines = max_lines,
				max_bytes = max_bytes,
				keep = "middle",
				max_line_chars = line_chars or 0,
			})
			if info.truncated then
				out = out .. ("\n[output truncated: %d of %d lines shown]"):format(info.shown_lines, info.total_lines)
			end
			return out, info.truncated
		end

		--- Every result goes through the same budget (SPEC §5.5–5.6): plain strings and
		--- structured content blocks alike; text blocks share one line/byte budget.
		local function truncate_result(res)
			if res.no_truncate then
				return res
			end
			if type(res.content) == "string" then
				local text, cut = truncate_text(res.content, MAX_LINES, MAX_BYTES, res.max_line_chars)
				res.content = text
				res.truncated = cut or nil
			elseif type(res.content) == "table" then
				local lines_left, bytes_left = MAX_LINES, MAX_BYTES
				for _, b in ipairs(res.content) do
					if type(b) == "table" and b.type == "text" and type(b.text) == "string" then
						if lines_left <= 0 or bytes_left <= 0 then
							b.text = "[output truncated]"
							res.truncated = true
						else
							local text, cut = truncate_text(b.text, lines_left, bytes_left, res.max_line_chars)
							b.text = text
							res.truncated = res.truncated or cut or nil
							local _, nl = string.gsub(text, "\n", "")
							lines_left = lines_left - nl - 1
							bytes_left = bytes_left - #text
						end
					end
				end
			end
			return res
		end

		--- execute(call, {cancel, on_update, sandbox}) -> result. The tool runs inside a core
		--- execution context (SPEC §3.6): every mare.fs / proc / http / net call it makes —
		--- including from tasks and coroutines it starts — is checked against the sandbox policy
		--- (`opts.sandbox` = a per-call policy decided before the call, else the session's).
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
			-- per-call token: cancelled by the caller (Esc) or by the tool's owner being disposed
			local tok = (opts and opts.cancel) and opts.cancel:child() or mare.task.token()
			local tctx = { cancel = tok, update = opts and opts.on_update, cwd = mare.cwd }
			local running = def._running
			if running then
				running[tok] = true
			end
			local timeout = def.timeout_ms or cfg.timeout_ms
			local ectx = {
				tool = call.name,
				call_id = call.id,
				cwd = mare.cwd,
				sandbox = opts and opts.sandbox,
				unconfined = def.unconfined,
			}
			-- dsh timeout-policy: on timeout the call's token is cancelled first, so cooperative tools
			-- (bash: kill the job, return the output so far) stop on their own within the grace
			-- period; a tool that ignores its token is cut off after that
			local timed_out = false
			local which, ok, res = mare.task.select(function()
				return mare.exec.run(ectx, function()
					return pcall(def.execute, args, tctx)
				end)
			end, function()
				if mare.task.sleep(timeout, tok) then
					timed_out = true
					tok:cancel()
				end
				mare.task.sleep(cfg.cancel_grace_ms)
			end)
			if running then
				running[tok] = nil
			end
			if which == 2 then
				if timed_out then
					return {
						content = ("Tool timed out after %d ms"):format(timeout),
						is_error = true,
						error_code = "tool_timeout",
					}
				end
				return { content = "Tool call cancelled", is_error = true, cancelled = true }
			end
			if not ok then
				res = { content = tostring(res), is_error = true }
			elseif type(res) == "string" then
				res = { content = res }
			end
			res = res or { content = "" }
			if timed_out then
				-- stopped by its own token after the timeout: still a timeout to the caller
				res.is_error = true
				res.error_code = "tool_timeout"
			end
			-- refusals recorded by the core policy layer: reliable evidence for targeted hints
			if ectx.denials then
				res.sandbox_denials = ectx.denials
			end
			return truncate_result(res)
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
			side_effect = "read",
			idempotent = true,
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
			side_effect = "write",
			idempotent = true, -- writing the same content twice leaves the same file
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
			side_effect = "write",
			idempotent = false,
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

		-- resolved lazily: a missing Git Bash on Windows only matters once a command runs
		local shell_cfg, shell_err
		local function shell_config()
			if not shell_cfg and not shell_err then
				shell_cfg, shell_err = mare.proc.shell({ shell_path = cfg.shell })
			end
			return shell_cfg, shell_err
		end

		--- shell() -> {path, args, transport, kind} | nil, err — the shell model commands run in
		function tools.shell(_, _)
			return shell_config()
		end

		--- shell_command(cmd) -> program, args, input? : applies the configured shell and prelude.
		--- `input` (stdin) is set for shells that take the script on stdin (legacy WSL launcher).
		function tools.shell_command(_, _, cmd)
			local pre = cfg.prelude
			if type(pre) == "table" then
				pre = table.concat(pre, "\n")
			end
			if pre and pre ~= "" then
				cmd = pre .. "\n" .. cmd
			end
			local sh, err = shell_config()
			if not sh then
				error(err, 0)
			end
			local args = {}
			for i, a in ipairs(sh.args) do
				args[i] = a
			end
			if sh.transport == "stdin" then
				return sh.path, args, cmd
			end
			args[#args + 1] = cmd
			return sh.path, args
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
		local function new_spill()
			return ("%s/spill/bash-%s-%s.log"):format(
				mare.paths.state,
				mare.date("%Y%m%d-%H%M%S"),
				mare.crypto.random_hex(3)
			)
		end

		--- result of a bash run. r = {out, dropped, code, notes={...}, failed}
		local function bash_result(a, r, spill)
			local out = r.out
			local parts = { out }
			-- pi: when the output will be truncated, point the model at the complete output file
			local _, nlines = string.gsub(out, "\n", "")
			if (r.dropped or 0) > 0 or #out > MAX_BYTES or nlines > MAX_LINES then
				parts[#parts + 1] = ("\n[full output (%d lines in memory%s): %s]"):format(
					nlines + 1,
					(r.dropped or 0) > 0 and (", first %d bytes only in the file"):format(r.dropped) or "",
					spill
				)
			elseif not r.keep_spill then
				pcall(mare.fs.remove, spill)
			end
			for _, n in ipairs(r.notes or {}) do
				parts[#parts + 1] = "\n" .. n
			end
			if r.code and r.code ~= 0 then
				parts[#parts + 1] = ("\n[exit code %d]"):format(r.code)
			end
			local text = table.concat(parts)
			if text == "" then
				text = "(no output)"
			end
			-- search output: cap each line (pi GREP_MAX_LINE_LENGTH)
			local first = string.match(a.command or "", "^%s*(%S+)")
			local search = first == "rg"
				or first == "grep"
				or first == "ag"
				or first == "fd"
				or first == "find"
				or first == "git"
			return {
				content = text,
				max_line_chars = search and cfg.max_line_chars or nil,
				is_error = (r.code ~= nil and r.code ~= 0) or r.failed == true,
				details = {
					code = r.code,
					output = out,
					job_id = r.job_id,
					-- reliable sandbox evidence (seatbelt/bwrap refusal, proxy-denied host) for the
					-- permissions layer's targeted hints; nil for ordinary failures
					sandbox_denials = r.denial and { r.denial } or nil,
					sandbox = r.sandbox,
				},
			}
		end

		--- bash without the jobs plugin: run to completion (or timeout) with mare.proc.run
		local function bash_direct(a, t, command_of)
			local tail = "" -- last few KB only, for the live view (full output comes from proc.run)
			local last = 0
			local prog, args, input = (command_of or function(c)
				return tools.shell_command(tools, ctx, c)
			end)(a.command)
			-- the complete output streams to a spill file while the command runs (the in-memory
			-- buffer keeps only the tail when output exceeds its cap)
			local spill = new_spill()
			local r = mare.proc.run({
				cmd = prog,
				args = args,
				input = input,
				stderr = "merge",
				spill = spill,
				timeout_ms = math.min(a.timeout_ms or cfg.bash_timeout_ms, cfg.bash_max_timeout_ms),
				cancel = t.cancel,
				env = tools.process_env(tools, ctx),
				on_output = function(chunk)
					tail = tail .. chunk
					if #tail > 2 * cfg.live_tail_bytes then
						tail = string.sub(tail, -cfg.live_tail_bytes)
					end
					local now = mare.task.clock()
					if t.update and now - last > cfg.update_interval_ms then
						last = now
						t.update({ output = tail })
					end
				end,
			})
			local notes = {}
			if r.timed_out then
				notes[#notes + 1] = "[command timed out]"
			end
			if r.cancelled then
				notes[#notes + 1] = "[command aborted]"
			end
			return bash_result(a, {
				out = mare.text.sanitize(r.stdout or ""),
				dropped = r.dropped,
				code = r.code,
				notes = notes,
				failed = r.timed_out or r.cancelled,
				denial = r.denial,
				sandbox = r.sandbox,
			}, spill)
		end

		--- bash through the jobs plugin (SPEC §5.7): every command is a job; run_in_background
		--- returns at once; a foreground command that outlives its timeout moves to the background
		--- instead of being killed.
		local function bash_job(J, a, t, command_of)
			local prog, args, input = (command_of or function(c)
				return tools.shell_command(tools, ctx, c)
			end)(a.command)
			local spill = new_spill()
			local desc = a.description
			if not desc or desc == "" then
				desc = mare.text.trunc_width((string.gsub(a.command or "", "%s+", " ")), 60)
			end
			local job, err = J.start(J, ctx, {
				kind = "bash",
				description = desc,
				cmd = prog,
				args = args,
				input = input,
				env = tools.process_env(tools, ctx),
				spill = spill,
				background = a.run_in_background == true,
			})
			if not job then
				return { content = "Could not start the command: " .. tostring(err), is_error = true }
			end
			if a.run_in_background then
				return {
					content = ("Started background job %s. You will be notified when it finishes; "):format(job.id)
						.. ("read its output any time with job_output(%q)."):format(job.id),
					details = { job_id = job.id },
				}
			end
			local h = job.handle
			local limit = math.min(a.timeout_ms or cfg.bash_timeout_ms, cfg.bash_max_timeout_ms)
			local t0 = mare.task.clock()
			local st
			while true do
				local left = limit - (mare.task.clock() - t0)
				if left <= 0 then
					break
				end
				st = h:wait({ timeout_ms = math.min(150, left), cancel = t.cancel })
				if t.update then
					t.update({ output = h:tail(cfg.live_tail_bytes) })
				end
				if st.state == "exited" or st.cancelled then
					break
				end
			end
			if st and st.cancelled and st.state ~= "exited" then
				-- the tool call itself was cancelled (Esc): the command goes with it
				J.kill(J, ctx, job.id, "cancelled")
				local r = h:read({ max_bytes = cfg.bash_read_bytes })
				return bash_result(a, {
					out = mare.text.sanitize(r.text or ""),
					dropped = r.dropped,
					notes = { "[command aborted]" },
					failed = true,
					job_id = job.id,
				}, spill)
			end
			if not st or st.state ~= "exited" then
				-- outlived the timeout: keep it running as a background job
				J.background(J, ctx, job.id)
				local r = h:read({ max_bytes = cfg.bash_read_bytes })
				local out = mare.text.sanitize(r.text or "")
				return {
					content = ("[still running after %dms; moved to background job %s]"):format(limit, job.id)
						.. (out ~= "" and ("\n" .. out) or ""),
					details = { output = out, job_id = job.id },
				}
			end
			local r = h:read({ max_bytes = cfg.bash_read_bytes })
			local denial, report
			if h.sandbox_denied then
				denial = h:sandbox_denied(r.text or "")
				report = h:sandbox()
			end
			local notes = {}
			if job.kill_reason then
				notes[#notes + 1] = ("[stopped: %s]"):format(job.kill_reason)
			end
			return bash_result(a, {
				out = mare.text.sanitize(r.text or ""),
				dropped = r.dropped,
				code = st.code,
				notes = notes,
				failed = job.kill_reason ~= nil or (st.code == nil and st.signal ~= nil),
				job_id = job.id,
				denial = denial,
				sandbox = report,
			}, spill)
		end

		-- PowerShell (SPEC §2.2): discovery and arguments after pi; jobs, background and timeout
		-- handling are the bash ones (dsh tool-pwsh)
		local want_ps = cfg.powershell == true
			or cfg.powershell == "replace"
			or (cfg.powershell == "auto" and mare.os == "windows")
		local ps_cfg, ps_err
		if want_ps then
			ps_cfg, ps_err = mare.proc.powershell()
			if not ps_cfg and cfg.powershell ~= "auto" then
				ctx:log("warn", "powershell tool unavailable: " .. tostring(ps_err))
			end
		end
		local function ps_command(cmd)
			local args = {}
			for k, v in ipairs(ps_cfg.args) do
				args[k] = v
			end
			args[#args + 1] = cmd
			return ps_cfg.path, args
		end
		if ps_cfg then
			tools.register(tools, ctx, "powershell", {
				-- SPEC §5.7: the short description comes before the command
				param_order = { "description", "command", "timeout_ms", "run_in_background" },
				side_effect = "external",
				idempotent = false,
				snippet = "Execute PowerShell commands (Get-ChildItem, Select-String, etc.)",
				guidelines = {
					"Use PowerShell syntax and cmdlets in the powershell tool.",
					"Use run_in_background for long-running commands; you are notified when they finish.",
				},
				description = "Execute a PowerShell command in the working directory ("
					.. ps_cfg.path
					.. "). Same output limits, timeout_ms and run_in_background behaviour as bash.",
				parameters = {
					type = "object",
					properties = {
						description = {
							type = "string",
							description = "What the command does, 5-10 words, verb first",
						},
						command = { type = "string", description = "PowerShell command to execute" },
						timeout_ms = { type = "integer", description = "Timeout in milliseconds" },
						run_in_background = {
							type = "boolean",
							description = "Start as a background job and return its id immediately",
						},
					},
					required = { "command" },
				},
				timeout_ms = 24 * 3600 * 1000,
				summary = function(a)
					return ("PowerShell(%s)"):format((string.gsub(a.command or "", "\n.*", " …")))
				end,
				execute = function(a, t)
					local J = ctx:service("jobs")
					if J then
						return bash_job(J, a, t, ps_command)
					end
					return bash_direct(a, t, ps_command)
				end,
			})
		end
		if cfg.powershell ~= "replace" or not ps_cfg then
			tools.register(tools, ctx, "bash", {
				-- SPEC §5.7: the short description comes before the command
				param_order = { "description", "command", "timeout_ms", "run_in_background" },
				side_effect = "external",
				idempotent = false,
				snippet = "Execute bash commands (ls, rg, fd, etc.)",
				guidelines = {
					"Use bash for file operations like ls, rg, fd.",
					"Use run_in_background for long-running commands (servers, watchers, long builds); you are notified when they finish.",
				},
				description = "Execute a bash command in the working directory. Returns stdout and stderr, truncated to "
					.. MAX_LINES
					.. " lines or 50KB (head and tail kept). Optional timeout_ms (default "
					.. cfg.bash_timeout_ms
					.. ", max "
					.. cfg.bash_max_timeout_ms
					.. "); a command still running then keeps running as a background job. "
					.. "run_in_background = true returns a job id at once (read output with job_output).",
				parameters = {
					type = "object",
					properties = {
						description = {
							type = "string",
							description = "What the command does, 5-10 words, verb first (e.g. 'Run the unit tests')",
						},
						command = { type = "string", description = "Shell command to execute" },
						timeout_ms = { type = "integer", description = "Timeout in milliseconds (default 120000)" },
						run_in_background = {
							type = "boolean",
							description = "Start as a background job and return its id immediately",
						},
					},
					required = { "command" },
				},
				timeout_ms = 24 * 3600 * 1000, -- bash enforces its own timeout
				summary = function(a)
					local c = string.gsub(a.command or "", "\n.*", " …")
					return ("Bash(%s)"):format(c)
				end,
				execute = function(a, t)
					local J = ctx:service("jobs")
					if J then
						return bash_job(J, a, t)
					end
					return bash_direct(a, t)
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
		end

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
				-- safe default: a command may have side effects unless it declares readonly = true
				readonly = def.readonly == true,
				side_effect = def.side_effect or (def.readonly == true and "read" or "external"),
				idempotent = def.idempotent,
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
						max_line_chars = cfg.max_line_chars,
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
