-- Shell execution and transcript rendering, loaded only when a shell command is submitted.
local T = mare.i18n.bind("shell-mode")
return function(ctx, cfg, running, mark_end, retained)
	local U = mare.ui
	local preview_lines = math.max(1, tonumber(cfg.preview_lines) or 5)
	local function node(head, body, expanded, footer, omitted)
		if not expanded then
			body = ui.Clip(body, preview_lines, false, omitted)
		end
		if footer then
			body = ui.Lines({ body, ui.Line({ ui.Span(footer):hl("MareDim") }) })
		end
		return ui.Lines({ head, U.ToolCall:body(body) })
	end

	-- Cut at a UTF-8 byte boundary first, so even a single oversized line retains its beginning.
	-- The text truncator then supplies the line budget; its marker is rendered by Clip instead.
	local function bounded_head(text, bytes, lines)
		local prefix = mare.text.cut(text, bytes)
		local preview, info = mare.text.truncate(prefix, {
			max_lines = lines,
			max_bytes = bytes * 2 + 2,
			keep = "head",
		})
		if info.omitted_lines > 0 then
			preview = preview:match("^(.*)\n[^\n]*$") or ""
		end
		return preview, info.shown_lines
	end

	local function shared_body(text, code)
		return { type = "shared", child = U.ToolCall:result_text(text, code ~= 0, true) }
	end

	local function save_output(owner, text)
		if type(owner) ~= "string" or owner == "" then
			return nil
		end
		local ok, ref = pcall(function()
			local spill = ctx:get("spill")
			if not spill then
				return nil
			end
			return spill:save_owned(owner, text, { suggested_name = "shell" })
		end)
		return ok and type(ref) == "table" and ref or nil
	end

	local function output_footer(ref, total_lines, total_bytes, env_id)
		local locator = type(ref) == "table" and (ref.path or ref.retrieval_hint)
		if type(locator) == "string" and locator ~= "" then
			local values = { lines = total_lines, bytes = total_bytes, path = locator }
			if env_id then
				return T("[full output ({lines} lines, {bytes} bytes, saved locally): {path}]", values)
			end
			return T("[full output ({lines} lines, {bytes} bytes): {path}]", values)
		end
		return T("[output truncated ({lines} lines, {bytes} bytes)]", { lines = total_lines, bytes = total_bytes })
	end

	local function evict_retained(max_blocks)
		if type(retained) ~= "table" then
			return
		end
		while #retained > max_blocks do
			local old = table.remove(retained, 1)
			local ref = old.spill or (old.text and save_output(old.owner, old.text))
			old.text = nil
			local body = shared_body(old.preview, old.code)
			pcall(U.update, old.id, {
				node = node(old.head, body, false, nil, old.omitted),
				expanded = node(old.head, body, true, output_footer(ref, old.total_lines, old.total_bytes, old.env_id)),
			})
		end
	end

	local function show(cmd, out, code, private, owner, is_current, env_id)
		if not U.connected() then
			io.stderr:write(out, "\n")
			return true
		end
		-- Shell mode: the command shows as "! cmd" (or "! [env] cmd" remotely), output hangs below it
		local prefix = env_id and ((private and "!! [%s] " or "! [%s] "):format(env_id)) or (private and "!! " or "! ")
		local text = string.gsub(out, "%s+$", "")
		local empty_fail = text == "" and code ~= nil and code ~= 0
		if text == "" then
			text = empty_fail and T("[exit {code}]", { code = code }) or T("(no output)")
		elseif text == "[command aborted]" then
			text = T("[command aborted]")
		elseif text == "[command timed out]" then
			text = T("[command timed out]")
		else
			text = text:gsub("\n%[command timed out%]$", function()
				return "\n" .. T("[command timed out]")
			end):gsub("\n%[command aborted%]$", function()
				return "\n" .. T("[command aborted]")
			end)
		end
		local head = ui.Paragraph(
			ui.Line({
				ui.Span(prefix):hl(code == 0 and "MareAccent" or "MareError"),
				ui.Span(cmd):hl("MareToolName"),
				ui.Span((not empty_fail and code ~= nil and code > 0) and T(" (exit {code})", { code = code }) or "")
					:hl("MareError"),
				ui.Span(private and T("  (not added to context)") or ""):hl("MareDim"),
			}),
			{ ui.Span("  ") }
		)
		local _, preview_info = mare.text.truncate(text, {
			max_lines = preview_lines,
			max_bytes = 4096,
			keep = "head",
		})
		local preview, preview_shown = bounded_head(text, 4096, preview_lines)
		local max_inline = math.max(4096, tonumber(cfg.expanded_max_bytes) or (64 * 1024))
		local max_blocks = math.max(1, tonumber(cfg.retained_blocks) or 20)
		local inline = #text <= max_inline
		local body, omitted, spill_ref
		if inline then
			body = shared_body(text, code)
			omitted = 0
		else
			local head_text, shown = bounded_head(text, max_inline, 2000)
			spill_ref = save_output(owner, text)
			if is_current and not is_current() then
				return false
			end
			body = shared_body(head_text, code)
			omitted = math.max(0, preview_info.total_lines - shown)
		end
		local collapsed = node(head, body, false, nil, omitted)
		local expanded = node(
			head,
			body,
			true,
			not inline and output_footer(spill_ref, preview_info.total_lines, #text, env_id) or nil
		)
		if is_current and not is_current() then
			return false
		end
		local id = U.push("tool", { node = collapsed, expanded = expanded })
		U.finish(id)
		if (preview ~= text or not inline) and type(retained) == "table" then
			retained[#retained + 1] = {
				id = id,
				head = head,
				preview = preview,
				omitted = math.max(0, preview_info.total_lines - preview_shown),
				code = code,
				owner = owner,
				total_lines = preview_info.total_lines,
				total_bytes = #text,
				text = inline and text or nil,
				spill = spill_ref,
				env_id = env_id,
			}
			evict_retained(max_blocks)
		end
		return true
	end

	local format_env_error = require("mare_lib.env_error")
	local function format_remote_err(id, err, code)
		return format_env_error(id, err, code, { audience = "user", translate = true })
	end

	-- `tok` is registered by the caller before "Running …" is shown: an Esc as soon as that
	-- line appears must find the command abortable (and be consumed, not half a double-Esc)
	---@param cmd string
	---@param tok mare.Token
	local function run(cmd, tok, env_svc, env_binding)
		if env_binding then
			local id = env_binding.env_id
			local function finish(msg, code)
				running[tok] = nil
				mark_end()
				return msg, code
			end
			if tok:is_cancelled() then
				return finish("[command aborted]", -1)
			end
			if not (env_svc and env_svc.resolve) then
				return finish(format_remote_err(id, nil, "ENV_NOT_DECLARED"), -1)
			end
			local target, rerr, rcode = env_svc:resolve(nil, tok)
			if not target then
				if rcode == "CANCELLED" or tok:is_cancelled() then
					return finish("[command aborted]", -1)
				end
				return finish(format_remote_err(id, rerr, rcode), -1)
			end
			local sh, serr, scode = target.proc.shell({ login = true })
			if not sh then
				if type(scode) == "string" and scode:sub(1, 4) == "ENV_" then
					return finish(format_remote_err(id, serr, scode), -1)
				end
				return finish(
					T("No shell available on {id}: {err}", { id = id, err = tostring(serr or T("unknown error")) }),
					-1
				)
			end
			local args = {}
			for i, v in ipairs(sh.args or {}) do
				args[i] = v
			end
			args[#args + 1] = "--"
			args[#args + 1] = cmd
			local remote_env = {
				TERM = "dumb",
				PAGER = "cat",
				GIT_PAGER = "cat",
				GH_PAGER = "cat",
				NO_COLOR = "1",
				MARE_CWD = env_binding.cwd,
			}
			local okr, r, err, code = pcall(target.proc.run, {
				cmd = sh.path,
				args = args,
				cwd = env_binding.cwd,
				stderr = "merge",
				timeout_ms = cfg.timeout_ms,
				env = remote_env,
				cancel = tok,
			})
			running[tok] = nil
			mark_end()
			if not okr then
				return tostring(r), -1
			end
			if not r then
				if type(code) == "string" and code:sub(1, 4) == "ENV_" then
					return format_remote_err(id, err, code), -1
				end
				return T("Could not run command on {id}: {err}", { id = id, err = tostring(err or T("unknown error")) }),
					-1
			end
			local out = mare.text.sanitize(r.stdout or "")
			if r.timed_out then
				out = out .. "\n[command timed out]"
			elseif r.cancelled then
				out = out .. "\n[command aborted]"
			elseif r.code == nil and r.signal ~= nil then
				out = out .. ("\n[command killed by signal %d]"):format(r.signal)
			end
			if r.stop_unconfirmed then
				out = out .. "\n[stop_unconfirmed: the remote process tree could not be confirmed stopped]"
			end
			return out, r.code or -1
		end
		local ok, prog, args, input, senv = pcall(ctx.tools.shell_command, ctx.tools, cmd)
		if not ok then
			running[tok] = nil
			return tostring(prog), -1
		end
		if tok:is_cancelled() then
			running[tok] = nil
			return "[command aborted]", -1
		end
		local pol = ctx.tools.env_policy and ctx.tools:env_policy() or {}
		local cwd = ctx.tools.cwd and ctx.tools:cwd() or nil
		local env = ctx.tools:process_env()
		if senv then
			for k, v in pairs(senv) do
				env[k] = v
			end
		end
		local okr, r = pcall(mare.proc.run, {
			cmd = prog,
			args = args,
			cwd = cwd,
			input = input,
			stderr = "merge",
			timeout_ms = cfg.timeout_ms,
			env = env,
			env_include = pol.env_include,
			env_exclude = pol.env_exclude,
			cancel = tok,
		})
		running[tok] = nil
		mark_end()
		if not okr then
			return tostring(r), -1
		end
		local out = mare.text.sanitize(r.stdout or "")
		if r.timed_out then
			out = out .. "\n[command timed out]"
		elseif r.cancelled then
			out = out .. "\n[command aborted]"
		end
		return out, r.code or -1
	end

	return run, show
end
