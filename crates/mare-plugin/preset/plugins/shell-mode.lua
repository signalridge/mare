-- shell-mode: `!cmd` runs a shell command and puts command + output into the context (the model
-- sees it on the next turn); `!!cmd` runs it without adding anything to the context.
-- Uses the same shell, prelude and MARE_* environment as the bash tool.

return {
	name = "shell-mode",
	inject = { "tools" },
	optional = { "agent" },
	config = {
		timeout_ms = 600000,
		-- what the model sees of the output (middle-truncated beyond this)
		context_max_lines = 2000,
		context_max_bytes = 50 * 1024,
		-- collapsed transcript preview; the expanded view (Ctrl+O) always shows everything
		preview_lines = 5,
	},
	apply = function(ctx, cfg)
		local U = mare.ui

		local function show(cmd, out, code, private)
			if not U.connected() then
				io.stderr:write(out, "\n")
				return
			end
			-- Claude Code bash mode: the command shows as "! cmd", output hangs below it
			local head = ui.Paragraph(
				ui.Line({
					ui.Span(private and "!! " or "! "):hl(code == 0 and "MareAccent" or "MareError"),
					ui.Span(cmd):hl("MareToolName"),
					ui.Span(private and "  (not added to context)" or ""):hl("MareDim"),
				}),
				{ ui.Span("  ") }
			)
			local text = string.gsub(out, "%s+$", "")
			if text == "" then
				text = "(no output)"
			end
			local function node(expanded)
				local body = U.ToolCall:result_text(text, code ~= 0, true)
				if not expanded then
					body = ui.Clip(body, cfg.preview_lines)
				end
				return ui.Lines({ head, U.ToolCall:body(body) })
			end
			U.finish(U.push("tool", { node = node(false), expanded = node(true) }))
		end

		local function run(cmd)
			local ok, prog, args, input = pcall(ctx.tools.shell_command, ctx.tools, cmd)
			if not ok then
				return tostring(prog), -1
			end
			local r = mare.proc.run({
				cmd = prog,
				args = args,
				input = input,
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
					{ max_lines = cfg.context_max_lines, max_bytes = cfg.context_max_bytes, keep = "middle" }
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
