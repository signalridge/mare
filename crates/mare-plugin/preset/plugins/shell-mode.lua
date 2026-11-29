-- shell-mode: `!cmd` runs a shell command and puts command + output into the context (the model
-- sees it on the next turn); `!!cmd` runs it without adding anything to the context.
-- Uses the same shell, prelude and MARE_* environment as the bash tool.

return {
	name = "shell-mode",
	inject = { "tools", "task" },
	config_schema = {
		timeout_ms = { type = "integer", default = 600000, desc = "Timeout of a `!cmd` command." },
		-- what the model sees of the output (middle-truncated beyond this)
		context_max_lines = {
			type = "integer",
			default = 2000,
			desc = "Lines of output the model sees (middle-truncated beyond this).",
		},
		context_max_bytes = {
			type = "integer",
			default = 50 * 1024,
			desc = "Bytes of output the model sees (middle-truncated beyond this).",
		},
		-- collapsed transcript preview; the expanded view (Ctrl+O) shows retained output
		preview_lines = {
			type = "integer",
			default = 5,
			desc = "Lines of the collapsed transcript preview; Ctrl+O expands retained output.",
		},
		expanded_max_bytes = {
			type = "integer",
			default = 64 * 1024,
			desc = "Maximum inline bytes kept per expanded shell-mode block before spilling full output to disk.",
		},
		retained_blocks = {
			type = "integer",
			default = 20,
			desc = "Recent large shell-mode blocks kept inline-expandable in memory before spilling older blocks.",
		},
	},
	apply = function(ctx, cfg)
		-- the optional services, read on each call
		local svc = require("mare_lib").followers(ctx, { "agent", "session" })
		local U = mare.ui

		local session_identity = require("mare_lib").session_identity

		-- `!` / `!!` on an empty input enter shell mode only while this plugin says so; the look
		-- is ours too (the core just draws it)
		U.editor_config({
			shell = {
				placeholder = "Shell command… (Esc to leave shell mode)",
				private_placeholder = "Shell command, output kept out of the context… (Esc to leave)",
				border = "MareAccent",
			},
		})
		-- the running `!cmd`s: Esc / Ctrl+C abort them — SIGINT to
		-- the process group, then SIGTERM, then SIGKILL; a second Ctrl+C forces the kill
		local running = {}
		local retained = {}
		local release_retained
		local function each_shell_spill(fn)
			local state_dir = mare.paths and mare.paths.state
			if type(state_dir) ~= "string" or state_dir == "" then
				return
			end
			local dir = state_dir .. "/spill"
			local ok, entries = pcall(mare.fs.list, dir)
			if not ok or type(entries) ~= "table" then
				return
			end
			for _, e in ipairs(entries) do
				local name = type(e) == "table" and e.name or e
				if type(name) == "string" and name:sub(-4) == ".log" then
					local pid_s, start_s = string.match(name, "^shell%-(%d+)%-s(%d+)%-")
					local pid = tonumber(pid_s) or tonumber(string.match(name, "^shell%-(%d+)%-"))
					if pid then
						fn(dir .. "/" .. name, pid, tonumber(start_s))
					end
				end
			end
		end
		local function cleanup_spills()
			local own_pid = tonumber(mare.pid)
			local own_start = mare.proc and mare.proc.start_time and mare.proc.start_time()
			each_shell_spill(function(path, pid, start)
				if pid == own_pid and (not start or not own_start or start == own_start) then
					pcall(mare.proc.spill_remove, "shell", path)
				end
			end)
		end
		ctx:effect(function()
			return function()
				if release_retained then
					pcall(release_retained)
				end
				U.editor_config({ shell = false })
			end
		end, "shell-mode editor")
		-- Remove dead-PID shell spill files in the background (matching `tools.lua`'s bash spill sweep).
		ctx:spawn(function()
			local own_start = mare.proc and mare.proc.start_time and mare.proc.start_time()
			each_shell_spill(function(path, pid, start)
				local is_self = pid == mare.pid and (not start or not own_start or start == own_start)
				if not is_self and not mare.proc.alive(pid, start) then
					pcall(mare.proc.spill_remove, "shell", path)
				end
			end)
		end)
		ctx:on("session/changed", function()
			for tok in pairs(running) do
				tok:cancel()
			end
			for i = #retained, 1, -1 do
				retained[i] = nil
			end
			cleanup_spills()
		end)
		-- when the last command ended: the interrupt that stopped it can reach this handler after
		-- the process is already gone (another path signalled it first), and must still be consumed
		local last_end = -math.huge
		local submit
		-- steps of ui's ordered interrupt and submit chains, registered while the ui service is up
		ctx:inject({ "ui" }, function(sub)
			sub.ui:handler("interrupt", "shell-mode", { order = 10 }, function()
				local any = mare.task.clock() - last_end < 500
				for tok in pairs(running) do
					tok:cancel()
					any = true
				end
				-- taken: not an agent interrupt too
				return any
			end)
			sub.ui:handler("submit", "shell-mode", { order = 30 }, function(ev)
				return submit(ev)
			end)
		end)

		submit = function(ev)
			local text = ev.text or ""
			local private, cmd = false, string.match(text, "^!!%s*(.+)$")
			if cmd then
				private = true
			else
				cmd = string.match(text, "^!%s*(.+)$")
			end
			if not cmd then
				return false
			end
			local tok = mare.task.token()
			local start_sid, start_epoch = session_identity(svc.session)
			running[tok] = true
			ctx:spawn(function()
				local run, show, release = require("shell-mode.execute")(ctx, cfg, running, function()
					last_end = mare.task.clock()
				end, retained)
				release_retained = release
				local agent = svc.agent
				if U.connected() and not (agent and agent:activity().busy) then
					U.working("Running " .. mare.text.trunc_width(cmd, 40))
				end
				local out, code = run(cmd, tok)
				agent = svc.agent
				if U.connected() and next(running) == nil and not (agent and agent:activity().busy) then
					U.working(nil)
				end
				local cur_sid, cur_epoch = session_identity(svc.session)
				if start_sid ~= cur_sid or start_epoch ~= cur_epoch then
					return
				end
				show(cmd, out, code, private)
				if private or not agent then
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
				if agent:activity().busy then
					-- mid-run: deliver after the current tool results, like a steer message
					agent:steer(xml)
				else
					agent:append({ role = "user", shell = true, content = { { type = "text", text = xml } } })
				end
			end)
			return true
		end
	end,
}
