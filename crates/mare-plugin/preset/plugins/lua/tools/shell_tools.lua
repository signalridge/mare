-- tools.shell_tools: the model's default shell (tools.shell), PowerShell discovery and the
-- powershell / bash tools; part of the `tools` plugin (plugins/tools.lua), loaded at the start of its apply.
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local MAX_LINES = cfg.max_lines
	local tools = D.registry.tools
	local function shell_config(...)
		return D.shell_env.shell_config(...)
	end
	local function bash_direct(...)
		return D.bash_run.bash_direct(...)
	end
	local function bash_job(...)
		return D.bash_run.bash_job(...)
	end
	local function bash_with_cwd(...)
		return D.bash_run.bash_with_cwd(...)
	end
	local function with_workdir(...)
		return D.bash_run.with_workdir(...)
	end
	local function resolve_workdir(...)
		return D.bash_run.resolve_workdir(...)
	end
	local function visible_control(s)
		return (s:gsub("[%z\1-\8\10-\31\127]", function(ch)
			return ("\\x%02x"):format(string.byte(ch))
		end))
	end
	local function env_binding()
		local envs = D.svc and D.svc.environments
		return envs and envs.child_binding and envs:child_binding() or nil
	end
	local function shell_preview(a, call_cwd)
		local cmd = type(a) == "table" and type(a.command) == "string" and a.command or ""
		local b = env_binding()
		local cwd = (type(call_cwd) == "string" and call_cwd ~= "") and call_cwd or resolve_workdir(a)
		local display_cwd = (b and type(cwd) == "string" and cwd ~= "") and (b.env_id .. ":" .. cwd) or cwd
		local items = {}
		if type(display_cwd) == "string" and display_cwd ~= "" then
			items[#items + 1] = ui.Paragraph(
				ui.Line({
					ui.Span("cwd: "):hl("MareMuted"),
					ui.Span(visible_control(display_cwd)):hl("MareTitle"),
				}),
				{ hard_wrap = true }
			)
		end
		for _, line in ipairs(mare.text.split_lines(cmd)) do
			items[#items + 1] =
				ui.Paragraph(ui.Line({ ui.Span(visible_control(line)):hl("MareText") }), { hard_wrap = true })
		end
		if #items == 0 then
			return nil
		end
		local node = ui.Lines(items)
		if type(display_cwd) == "string" and display_cwd ~= "" then
			node.includes_cwd = true
		end
		return node
	end
	local function shell_parameters(desc_hint, cmd_desc, has_jobs)
		local props = {
			description = { type = "string", description = desc_hint },
			command = { type = "string", description = cmd_desc },
			workdir = {
				type = "string",
				description = "Run in this directory instead of the current one (does not change it)",
			},
			timeout_ms = {
				type = "integer",
				description = ("Timeout in milliseconds (default %d, max %d)"):format(
					cfg.bash_timeout_ms,
					cfg.bash_max_timeout_ms
				),
			},
		}
		if has_jobs then
			props.run_in_background = {
				type = "boolean",
				description = "Start as a background job and return its id immediately",
			}
			props.tty = {
				type = "boolean",
				description = "Allocate a pseudo-terminal (PTY) for this command instead of plain pipes (default false; implies writable stdin)",
			}
			props.stdin = {
				type = "boolean",
				description = "Keep stdin open for job_write instead of connecting it to /dev/null (default false; always true when tty = true)",
			}
		end
		return {
			type = "object",
			additionalProperties = false,
			properties = props,
			required = { "command" },
		}
	end

	-- the powershell tool's configuration (Windows; resolved below, where the tool registers)
	local ps_cfg, ps_err

	--- shell() -> {path, args, transport, kind} | nil, err — the shell model commands default
	--- to: PowerShell when it replaces bash, or inside the Windows default-tier sandbox where
	--- Git Bash can't start;
	--- otherwise the bash tool's shell
	function tools.shell(_, _)
		-- `powershell = false` keeps the original semantics: no PowerShell tool, no PowerShell
		-- recommendation (the user's choice, not a discovery failure)
		if mare.os == "windows" and cfg.powershell ~= false then
			local confined, err
			if not cfg.shell then
				confined, err = mare.proc.shell({ model = true, powershell = true })
			end
			if confined then
				if not ps_cfg then
					-- discovery failed: the powershell tool is not registered, so don't advertise it
					return nil, ps_err or "no PowerShell found"
				end
				return {
					path = confined.path,
					args = confined.args,
					transport = confined.transport,
					kind = confined.kind,
					msys_blocked = true,
				}
			end
			if err ~= nil then
				return nil, err
			end
			if cfg.powershell == "replace" and ps_cfg then
				return ps_cfg
			end
		end
		return shell_config()
	end
	-- PowerShell: discovery and arguments; jobs, background and timeout
	-- handling are the bash ones
	local want_ps = cfg.powershell == true
		or cfg.powershell == "replace"
		or (cfg.powershell == "auto" and mare.os == "windows")
	if want_ps then
		ps_cfg, ps_err = mare.proc.powershell()
		if not ps_cfg and cfg.powershell ~= "auto" then
			mare.log("warn", "powershell tool unavailable: " .. tostring(ps_err))
		end
	end
	-- the PowerShell to run for this call: the confined selection under the default tier (an
	-- unpackaged build; nil when the call is not confined), else the configured ps_cfg. It does
	-- not depend on Bash discovery.
	local function ps_program()
		local confined, err = mare.proc.shell({ model = true, powershell = true })
		if confined then
			return confined
		end
		if err ~= nil then
			return nil, err
		end
		return ps_cfg
	end
	local function ps_command(ps, cmd)
		return D.shell_env.script_command(ps, cmd)
	end
	-- Assume `jobs` is active during initial registration so normal boot preserves canonical tool
	-- ordering (avoiding re-registration churn before `jobs` finishes loading); sync down at
	-- `app/ready` if `jobs` never came up, and track `jobs` dynamically afterward via `ctx:inject`.
	local jobs_active = true
	local sync_ps, sync_bash
	if ps_cfg then
		local function ps_def(has_jobs)
			return {
				-- the short description comes before the command
				param_order = { "description", "command", "workdir", "timeout_ms", "run_in_background", "tty", "stdin" },
				side_effect = "external",
				idempotent = false,
				command_tool = true,
				command = { shell = "powershell", arg = "command" },
				snippet = "Execute PowerShell commands (Get-ChildItem, Select-String, etc.)",
				guidelines = function()
					local g = { "Use PowerShell syntax and cmdlets in the powershell tool." }
					if jobs_active then
						g[#g + 1] =
							"Use run_in_background for long-running commands; you are notified when they finish."
					end
					return g
				end,
				description = function()
					local ps = ps_program() or ps_cfg
					local base = "Execute a PowerShell command ("
						.. ps.path
						.. "). Each call runs in a new PowerShell"
						.. " process starting in the current working directory; Set-Location does not carry over."
						.. " Returns stdout and stderr, truncated to "
						.. MAX_LINES
						.. " lines or 50KB (head and tail kept). Optional timeout_ms (default "
						.. cfg.bash_timeout_ms
						.. ", max "
						.. cfg.bash_max_timeout_ms
						.. "); "
					if jobs_active then
						return base
							.. "a command still running then keeps running as a background job. "
							.. "run_in_background = true returns a job id at once (read output with job_output, write input with job_write)."
					end
					return base .. "a command still running then is terminated."
				end,
				parameters = shell_parameters(
					"What the command does, 5-10 words, verb first",
					"PowerShell command to execute",
					has_jobs
				),
				timeout_ms = 24 * 3600 * 1000,
				resolve_cwd = resolve_workdir,
				preview = shell_preview,
				summary = function(a)
					return ("PowerShell(%s)"):format((string.gsub(a.command or "", "\n.*", " …")))
				end,
				execute = function(a, t)
					local a2 = with_workdir(a, t and t.cwd)
					local ps, perr = ps_program()
					if not ps then
						return { content = tostring(perr), is_error = true }
					end
					local J = D.svc.jobs
					local command_of = function(cmd)
						return ps_command(ps, cmd)
					end
					if J then
						return bash_job(J, a2, t, command_of)
					end
					return bash_direct(a2, t, command_of)
				end,
			}
		end
		local ps_has_jobs = jobs_active
		local remove_ps = tools.register(tools, ctx, "powershell", ps_def(ps_has_jobs))
		sync_ps = function(has_jobs)
			if has_jobs == ps_has_jobs then
				return
			end
			if require("mare_lib").callable(remove_ps) then
				pcall(remove_ps)
			end
			ps_has_jobs = has_jobs
			remove_ps = tools.register(tools, ctx, "powershell", ps_def(has_jobs))
		end
	end
	if cfg.powershell ~= "replace" or not ps_cfg then
		local function bash_def(has_jobs)
			return {
				-- the short description comes before the command
				param_order = { "description", "command", "workdir", "timeout_ms", "run_in_background", "tty", "stdin" },
				side_effect = "external",
				idempotent = false,
				target = { "proc" },
				command_tool = true,
				command = { shell = "bash", arg = "command" },
				snippet = "Execute shell commands (rg, fd, builds, tests, git, etc.)",
				guidelines = function()
					local b = env_binding()
					local g = {
						"Use bash for running builds, tests, or git, and for searching files with rg or fd unless a"
							.. " dedicated file-search tool (such as grep or find) is listed; use read and ls instead"
							.. " of cat, sed, or raw ls. If you already know a file path, call read directly.",
					}
					if jobs_active and not b then
						g[#g + 1] = "Use run_in_background for long-running commands (servers, watchers, long builds);"
							.. " you are notified when they finish. Do not busy-wait with shell sleep to poll background"
							.. " jobs; use job_output with wait = true or until when blocked."
					end
					return g
				end,
				description = function()
					local b = env_binding()
					if b then
						local head = ("Execute a bash command on remote environment %s (not sandboxed yet). "):format(
							b.env_id
						)
						return head
							.. "Each call starts a new shell in the environment's working directory; cd and variables do not carry over — use workdir."
							.. " Before destructive commands (rm, mv, overwrite), verify the concrete target path and guard variables (e.g. ${VAR:?})."
							.. " Returns stdout and stderr, truncated to "
							.. MAX_LINES
							.. " lines or 50KB (head and tail kept). Optional timeout_ms (default "
							.. cfg.bash_timeout_ms
							.. ", max "
							.. cfg.bash_max_timeout_ms
							.. "); a command still running then is terminated."
							.. " run_in_background, stdin, tty, timeout-to-background and persistent shell are not available on a remote environment yet."
					end
					local state = "Each call starts a new shell in the session's starting directory; cd and"
						.. " variables do not carry over — use workdir."
					if cfg.shell_session == "persistent" then
						state = "Commands run in one persistent shell: the working directory (cd), exported"
							.. " variables, functions and shell options carry over to later calls until the shell is"
							.. " reset (the result says when). Calls with "
							.. (jobs_active and "workdir, run_in_background, tty or stdin" or "workdir")
							.. ", or with escalated sandbox permissions, run in a temporary shell and change nothing."
					end
					local head = "Execute a bash command. "
						.. state
						.. " Before destructive commands (rm, mv,"
						.. " overwrite), verify the concrete target path and guard variables (e.g. ${VAR:?})."
						.. " Returns stdout and stderr, truncated to "
						.. MAX_LINES
						.. " lines or 50KB (head and tail kept). Optional timeout_ms (default "
						.. cfg.bash_timeout_ms
						.. ", max "
						.. cfg.bash_max_timeout_ms
						.. "); "
					if jobs_active then
						return head
							.. "a command still running then keeps running as a background job. "
							.. "run_in_background = true returns a job id at once (read output with job_output, write input with job_write). "
							.. "Do not end commands with `&`; use run_in_background = true for servers and watchers (a command"
							.. " line that backgrounds with `&` runs in a separate shell, and what it leaves running becomes a"
							.. " background job). "
							.. "tty = true allocates a per-call PTY; stdin = true keeps stdin open for job_write."
					end
					return head .. "a command still running then is terminated."
				end,
				parameters = shell_parameters(
					"What the command does, 5-10 words, verb first (e.g. 'Run the unit tests')",
					"Shell command to execute",
					has_jobs
				),
				timeout_ms = 24 * 3600 * 1000, -- bash enforces its own timeout
				uses_shell_cwd = true, -- the snapshot / permission checks use the carried-over directory
				resolve_cwd = resolve_workdir,
				preview = shell_preview,
				summary = function(a)
					local c = string.gsub(a.command or "", "\n.*", " …")
					return ("Bash(%s)"):format(c)
				end,
				execute = function(a, t)
					if t and t.target and not t.target:is_local() then
						return D.bash_run.bash_remote(with_workdir(a, t.cwd), t)
					end
					return bash_with_cwd(a, t, function(a2, t2)
						local J = D.svc.jobs
						if J then
							return bash_job(J, a2, t2)
						end
						return bash_direct(a2, t2)
					end)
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
			}
		end
		local bash_has_jobs = jobs_active
		local remove_bash = tools.register(tools, ctx, "bash", bash_def(bash_has_jobs))
		sync_bash = function(has_jobs)
			if has_jobs == bash_has_jobs then
				return
			end
			if require("mare_lib").callable(remove_bash) then
				pcall(remove_bash)
			end
			bash_has_jobs = has_jobs
			remove_bash = tools.register(tools, ctx, "bash", bash_def(has_jobs))
		end
	end
	ctx:on("app/ready", function()
		if D.svc.jobs == nil then
			jobs_active = false
			if sync_ps then
				sync_ps(false)
			end
			if sync_bash then
				sync_bash(false)
			end
		end
	end)
	ctx:inject({ "jobs" }, function()
		jobs_active = true
		if sync_ps then
			sync_ps(true)
		end
		if sync_bash then
			sync_bash(true)
		end
		return function()
			jobs_active = false
			if sync_ps then
				sync_ps(false)
			end
			if sync_bash then
				sync_bash(false)
			end
		end
	end)
end
