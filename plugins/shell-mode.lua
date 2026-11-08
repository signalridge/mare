-- shell-mode: `!cmd` runs a shell command and puts command + output into the context (the model
-- sees it on the next turn); `!!cmd` runs it without adding anything to the context.
-- Uses the same shell, prelude and MARE_* environment as the bash tool.

local MAX_CONTEXT_LINES = 2000
local MAX_CONTEXT_BYTES = 50 * 1024

return {
	name = "shell-mode",
	inject = { "tools" },
	optional = { "agent" },
	config = { timeout_ms = 600000 },
	apply = function(ctx, cfg)
		local U = mare.ui

		local function show(cmd, out, code, private)
			if not U.connected() then
				io.stderr:write(out, "\n")
				return
			end
			local label = (private and "Shell!(" or "Shell(") .. (string.gsub(cmd, "\n.*", " …")) .. ")"
			local state = (code == 0) and "ok" or "error"
			local text = string.gsub(out, "%s+$", "")
			if text == "" then
				text = "(no output)"
			end
			local function node(expanded)
				local body = U.ToolCall:result_text(text, code ~= 0, expanded)
				return ui.Lines({ U.ToolCall:header(label, state), U.ToolCall:body(body) })
			end
			U.finish(U.push("tool", { node = node(false), expanded = node(true) }))
		end

		local function run(cmd)
			local prog, args = ctx.tools:shell_command(cmd)
			local r = mare.proc.run({
				cmd = prog,
				args = args,
				stderr = "merge",
				timeout_ms = cfg.timeout_ms,
				env = ctx.tools:process_env(),
			})
			local out = mare.text.sanitize(r.stdout or "")
			if r.timed_out then
				out = out .. "\n[command timed out]"
			end
			return out, r.code or -1
		end

		ctx:on("input/submit", function(ev)
			if ev.handled then
				return
			end
			local text = ev.text or ""
			local private, cmd = false, string.match(text, "^!!%s*(.+)$")
			if cmd then
				private = true
			else
				cmd = string.match(text, "^!%s*(.+)$")
			end
			if not cmd then
				return
			end
			ev.handled = true
			ctx:spawn(function()
				if U.connected() then
					U.working("Running " .. mare.text.trunc_width(cmd, 40))
				end
				local out, code = run(cmd)
				if U.connected() then
					U.working(nil)
				end
				show(cmd, out, code, private)
				if private or not ctx.agent then
					return
				end
				local body = mare.text.truncate(
					out,
					{ max_lines = MAX_CONTEXT_LINES, max_bytes = MAX_CONTEXT_BYTES, keep = "middle" }
				)
				local xml = ('<bash command="%s" exit_code="%d">\n%s\n</bash>'):format(
					(string.gsub(cmd, '"', "&quot;")),
					code,
					body
				)
				if ctx.agent:busy() then
					-- mid-run: deliver after the current tool results, like a steer message
					ctx.agent:steer(xml)
				else
					ctx.agent:append({ role = "user", shell = true, content = { { type = "text", text = xml } } })
				end
			end)
		end, { priority = 50 })
	end,
}
