-- tools.bash_run: running bash commands (direct, as jobs, in the persistent shell), the
-- carried-over working directory and Ctrl+B detaching; part of the `tools` plugin (plugins/tools.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local MAX_LINES, MAX_BYTES = cfg.max_lines, cfg.max_bytes
	local tools = D.registry.tools
	local policy_version = D.approval.policy_version
	local shell_config = D.shell_env.shell_config
	local new_spill, clean_output, bash_result =
		D.bash_output.new_spill, D.bash_output.clean_output, D.bash_output.bash_result
	local input_prompt_hint, new_output_acc, partial_note =
		D.bash_output.input_prompt_hint, D.bash_output.new_output_acc, D.bash_output.partial_note
	local function sandbox_report(handle)
		if not handle or not handle.sandbox then
			return nil
		end
		local ok, report = pcall(handle.sandbox, handle)
		return ok and report or nil
	end

	-- the bash tool's carried-over working directory (see bash_with_cwd below)
	local start_cwd = mare.cwd
	local shell_cwd = mare.cwd
	local pshell, reset_shell -- the persistent shell (see run_persistent below)
	-- Ctrl+B (`key/background`, Kimi foreground-task.ts / Claude Code): every foreground bash
	-- command running now moves to the background; each waiting loop compares the generation
	-- it started with
	local detach_gen, fg_commands = 0, 0
	ctx:on("key/background", function()
		if fg_commands == 0 then
			if mare.ui.connected and mare.ui.connected() then
				pcall(ui.notify, "No running command to move to the background")
			end
			return
		end
		detach_gen = detach_gen + 1
	end)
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
		local timeout_ms = math.min(a.timeout_ms or cfg.bash_timeout_ms, cfg.bash_max_timeout_ms)
		local started = mare.task.clock()
		local r = mare.proc.run({
			cmd = prog,
			args = args,
			input = input,
			stderr = "merge",
			spill = spill,
			timeout_ms = timeout_ms,
			cancel = t.cancel,
			cwd = a._cwd,
			env = tools.process_env(tools, ctx),
			env_include = tools.env_policy(tools, ctx).env_include,
			env_exclude = tools.env_policy(tools, ctx).env_exclude,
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
			-- pi bash.ts: say what the limit was and how long it ran
			notes[#notes + 1] = ("[command timed out after %.1fs (timeout %.1fs)]"):format(
				(mare.task.clock() - started) / 1000,
				timeout_ms / 1000
			)
		end
		if r.cancelled then
			notes[#notes + 1] = "[command aborted]"
		end
		if r.background_left then
			-- the shell exited but something it started still holds the output (pi bash.ts)
			notes[#notes + 1] = "[the command exited; background processes it started are still running]"
		end
		if r.stop_unconfirmed then
			-- SPEC §3.6 part five: never claim the tree was cleaned up when it wasn't confirmed
			notes[#notes + 1] = "[stop_unconfirmed: the process tree could not be confirmed stopped]"
		end
		local out, binary = clean_output(r.stdout or "")
		return bash_result(a, {
			out = out,
			binary = binary,
			dropped = r.dropped,
			code = r.code,
			notes = notes,
			failed = r.timed_out or r.cancelled,
			denial = r.denial,
			sandbox = r.sandbox,
			program = prog,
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
			stdin = a.stdin == true or a.tty == true,
			input = input,
			tty = a.tty == true,
			cwd = a._cwd,
			env = tools.process_env(tools, ctx),
			env_include = tools.env_policy(tools, ctx).env_include,
			env_exclude = tools.env_policy(tools, ctx).env_exclude,
			spill = spill,
			background = a.run_in_background == true,
		})
		if not job then
			return { content = "Could not start the command: " .. tostring(err), is_error = true }
		end
		if a.run_in_background then
			local report = sandbox_report(job.handle)
			local partial = partial_note(report)
			return {
				content = ("Started background job %s. You will be notified when it finishes; "):format(job.id)
					.. ("read its output any time with job_output(%q)."):format(job.id)
					.. (partial and ("\n" .. partial) or ""),
				details = { job_id = job.id, sandbox = report },
			}
		end
		local h = job.handle
		local limit = math.min(a.timeout_ms or cfg.bash_timeout_ms, cfg.bash_max_timeout_ms)
		local t0 = mare.task.clock()
		local st
		-- silence (`stall_ms`) and Ctrl+B move it to the background too, like the persistent
		-- shell (Codex unified_exec yield)
		local last_out, last_bytes, gen0 = t0, 0, detach_gen
		local why -- "stalled" | "detached" | nil (timeout)
		fg_commands = fg_commands + 1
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
			local now = mare.task.clock()
			if (st.bytes or 0) ~= last_bytes then
				last_bytes, last_out = st.bytes or 0, now
			end
			if detach_gen ~= gen0 then
				why = "detached"
				break
			end
			if cfg.stall_ms > 0 and now - last_out >= cfg.stall_ms then
				why = "stalled"
				break
			end
		end
		fg_commands = fg_commands - 1
		if st and st.cancelled and st.state ~= "exited" then
			-- the tool call itself was cancelled (Esc): the command goes with it
			J.kill(J, ctx, job.id, "cancelled")
			local r = h:read({ max_bytes = cfg.bash_read_bytes })
			local out, binary = clean_output(r.text or "")
			return bash_result(a, {
				out = out,
				binary = binary,
				dropped = r.dropped,
				notes = { "[command aborted]" },
				failed = true,
				job_id = job.id,
			}, spill)
		end
		if not st or st.state ~= "exited" then
			-- outlived the timeout, went silent or was sent away: keep it running as a
			-- background job
			J.background(J, ctx, job.id)
			local r = h:read({ max_bytes = cfg.bash_read_bytes })
			local out = clean_output(r.text or "")
			local head
			if why == "detached" then
				head = ("[moved to background job %s by the user — check it with job_output]"):format(job.id)
			elseif why == "stalled" then
				head = ("[no output for %ds; still running as background job %s — check it with job_output, or stop it with job_kill]"):format(
					cfg.stall_ms // 1000,
					job.id
				)
				local hint = input_prompt_hint(out)
				if hint then
					if a.tty == true or a.stdin == true then
						head = head
							.. "\n"
							.. ("[command appears to be waiting for input; send input with job_write(%q) or stop it with job_kill]"):format(
								job.id
							)
					else
						head = head .. "\n" .. hint
					end
				end
			else
				head = ("[still running after %dms; moved to background job %s]"):format(limit, job.id)
			end
			local report = sandbox_report(h)
			local partial = partial_note(report)
			return {
				content = head .. (out ~= "" and ("\n" .. out) or "") .. (partial and ("\n" .. partial) or ""),
				details = { output = out, job_id = job.id, sandbox = report },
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
		local out, binary = clean_output(r.text or "")
		return bash_result(a, {
			out = out,
			binary = binary,
			dropped = r.dropped,
			code = st.code,
			notes = notes,
			failed = job.kill_reason ~= nil or (st.code == nil and st.signal ~= nil),
			job_id = job.id,
			denial = denial,
			sandbox = report,
			program = prog,
		}, spill)
	end

	---------------------------------------------------------------------------
	-- the shell's working directory (SPEC §8.1 part three; user decision, after Claude Code;
	-- design idea from pi_agent_rust's bash session, no code taken): a `cd` carries over to the
	-- next bash call. Updated only when a foreground command exits 0; checked before every call
	-- and, when the directory is gone, reset to the session's starting directory with a note to
	-- the model (dsh working-directory ensure()); recorded as `working-directory/change` in the
	-- session and restored on resume; background jobs keep the directory they started in; an
	-- explicit `workdir` runs there without changing the carried-over directory (Codex).
	---------------------------------------------------------------------------
	local function set_shell_cwd(dir, reason)
		if dir == shell_cwd then
			return
		end
		local from = shell_cwd
		shell_cwd = dir
		if ctx.session then
			local ok, saved, err = pcall(
				ctx.session.record,
				ctx.session,
				"working-directory/change",
				{ from = from, to = dir, reason = reason }
			)
			if not ok or not saved then
				local message = "Working directory change was not saved: " .. tostring(ok and err or saved)
				ctx:log("warn", message)
				if ui and ui.notify then
					pcall(ui.notify, message, "warning")
				end
			end
		end
		ctx:emit("working-directory/change", { from = from, to = dir, reason = reason })
	end
	--- cwd() -> the directory the next bash command starts in
	function tools.cwd(_, _)
		return shell_cwd
	end
	--- the carried-over directory, or the starting one (with a note) when it no longer exists
	local function ensure_shell_cwd()
		local st = mare.fs.stat(shell_cwd)
		if st and st.kind == "dir" then
			return shell_cwd, nil
		end
		local gone = shell_cwd
		set_shell_cwd(start_cwd, "missing")
		return shell_cwd, ("[working directory %s no longer exists; this command ran in %s]"):format(gone, start_cwd)
	end
	ctx:on("session/loaded", function(ev)
		reset_shell()
		start_cwd = mare.cwd
		shell_cwd = mare.cwd
		-- the session plugin decides (resume_cwd): the last recorded shell directory, a chosen
		-- session directory, or nil for the launch directory
		if ev and type(ev.shell_cwd) == "string" then
			shell_cwd = ev.shell_cwd
		end
	end)
	-- tail reads stop at the newest compaction: write the directory again after one
	ctx:on("compact/after", function()
		if shell_cwd ~= start_cwd and ctx.session then
			pcall(ctx.session.record, ctx.session, "working-directory/change", {
				from = start_cwd,
				to = shell_cwd,
				reason = "compaction",
			})
		end
	end)
	-- One persistent shell (dsh shell/tool-bash-persistent, translated; MIT): commands are sent
	-- on stdin wrapped in nonce markers — `printf START; eval -- $'cmd'; s=$?; printf END s:pwd`
	-- — and run in order. exit, timeout, cancellation or a write failure: reset, never repair; the
	-- next call starts fresh (in the last directory that still exists).
	local SHELL_RESET = "The persistent bash shell was reset; the next bash call starts with a fresh environment."
	-- pshell = { h = job handle, policy = policy version it was started under }
	local shell_tx, shell_rx = mare.task.channel()
	shell_tx:send(true)
	local function bash_quote(v)
		return "$'" .. v:gsub("\\", "\\\\"):gsub("'", "\\'"):gsub("\r", "\\r"):gsub("\n", "\\n") .. "'"
	end
	--- `stop`: false leaves the old shell running (it still has a command to finish), a table
	--- is the job's stop options, nil a quick stop
	function reset_shell(stop)
		local old = pshell
		pshell = nil
		if old and stop ~= false then
			pcall(old.h.stop, old.h, type(stop) == "table" and stop or { grace_ms = 500 })
		end
	end
	-- the shell ends with the plugin (reload, shutdown): `ctx:on("dispose")` was an event
	-- nobody emits, so the shell outlived both — on Windows its open output pipes kept a
	-- blocking reader, and mare, from exiting
	ctx:on_dispose(function()
		reset_shell()
	end)
	local function shell_policy_key()
		local current = mare.exec.current()
		return policy_version() .. "|" .. mare.json.encode(current and current.sandbox or false)
	end
	local function start_shell(cwd, policy_key)
		local sh, err = shell_config()
		if not sh then
			return nil, err
		end
		-- the same program, reading its script from stdin (`-lc` → `-l`)
		local args = {}
		for _, a in ipairs(sh.args) do
			local flags = string.match(a, "^%-(%a*)c$")
			if flags then
				if flags ~= "" then
					args[#args + 1] = "-" .. flags
				end
			else
				args[#args + 1] = a
			end
		end
		local pol = tools.env_policy(tools, ctx)
		local ok, h = pcall(mare.proc.start, {
			cmd = sh.path,
			args = args,
			cwd = cwd,
			stdin = true,
			env = tools.process_env(tools, ctx),
			env_include = pol.env_include,
			env_exclude = pol.env_exclude,
			buffer_bytes = 8 * 1024 * 1024,
		})
		if not ok then
			return nil, tostring(h)
		end
		-- the prelude (and the scrub of what it activates) runs once, at the start
		local _, pargs, input = tools.shell_command(tools, ctx, ":")
		local script = input or (pargs and pargs[#pargs]) or ":"
		pcall(h.write, h, script .. "\n")
		pshell = { h = h, policy = policy_key, program = sh.path }
		return pshell
	end
	--- run one command in the persistent shell: {out, code, notes, failed, job_id?}
	local function run_persistent(a, t)
		local base, note = ensure_shell_cwd()
		local policy_key = shell_policy_key()
		if pshell and pshell.policy ~= policy_key then
			reset_shell()
		end
		local notes = {}
		if note then
			notes[#notes + 1] = note
			reset_shell()
		end
		local fresh = pshell == nil
		local s, err = pshell or start_shell(base, policy_key)
		if not s then
			return { out = "Could not start the shell: " .. tostring(err), failed = true, notes = notes }
		end
		local h = s.h
		local nonce = mare.crypto.random_hex(8)
		local START, END = "__MARE_BASH_START_" .. nonce .. "__", "__MARE_BASH_END_" .. nonce .. ":"
		local pwd = mare.os == "windows" and "$( (pwd -W 2>/dev/null || pwd -P) )" or "$(pwd -P 2>/dev/null)"
		-- stdin is empty (SPEC §8.1): a command that reads it gets EOF instead of eating the
		-- shell's control channel or hanging
		-- the session's MARE_* values are re-exported before every command: the shell outlives
		-- /model, /effort and session switches, and children must see this session's current
		-- values (SPEC §3.6 part two.6: injected after the scrub, never inherited)
		local exports = {}
		local penv = tools.process_env(tools, nil)
		for _, k in ipairs({
			"MARE_SESSION_ID",
			"MARE_SESSION_MODEL",
			"MARE_SESSION_EFFORT",
			"MARE_CWD",
			"MARE_PEER_SOCKET",
		}) do
			if penv[k] ~= nil then
				exports[#exports + 1] = ("export %s=%s; "):format(k, bash_quote(tostring(penv[k])))
			else
				exports[#exports + 1] = ("unset %s; "):format(k)
			end
		end
		-- stderr joins stdout for the command (2>&1): on two pipes, stderr written before the
		-- START marker is read would be dropped as pre-command noise, and its order against
		-- stdout would be lost
		-- exports are prepended after formatting: their values may contain `%`
		local line = table.concat(exports)
			.. ("printf '%%s\\n' %s; eval -- %s </dev/null 2>&1; __mare_s=$?; printf '%%s%%s:%%s\\n' %s \"$__mare_s\" \"%s\"\n"):format(
				bash_quote(START),
				bash_quote(a.command),
				bash_quote(END),
				pwd
			)
		if not pcall(h.write, h, line) then
			reset_shell()
			return {
				out = "",
				failed = true,
				notes = { "[shell exited before the command could be sent]", SHELL_RESET },
			}
		end
		-- output is scanned incrementally: each read is searched for the next marker together
		-- with a marker-length carry, never the whole output again; the body is kept bounded
		-- stdout only: the command's own stderr joins it (2>&1 above), while the shell's stderr
		-- carries its xtrace / verbose echo of this wrapper line (`set -x` / `set -v` left on
		-- by an earlier command) — markers included, which leaked into the output and hid the
		-- real END marker (SPEC §6.8.1: internal markers are never shown)
		local SHELL_READ = { max_bytes = 1024 * 1024, stream = "stdout" }
		local acc = new_output_acc(cfg.shell_buffer_bytes)
		local phase, carry, trailer = "start", "", ""
		-- where the command's output goes: this call's result, or (once moved to the
		-- background) the job's buffer
		local sink = function(s)
			acc:push(s)
		end
		local function feed(text)
			if phase == "start" then
				local win = carry .. text
				local sp = string.find(win, START, 1, true)
				if not sp then
					carry = string.sub(win, -(#START - 1))
					return
				end
				phase, carry, text = "body", "", string.sub(win, sp + #START)
			end
			if phase == "body" then
				local win = carry .. text
				local e = string.find(win, END, 1, true)
				if not e then
					local keep = math.min(#win, #END - 1)
					sink(string.sub(win, 1, #win - keep))
					carry = string.sub(win, #win - keep + 1)
					return
				end
				sink(string.sub(win, 1, e - 1))
				phase, carry, text = "trailer", "", string.sub(win, e + #END)
			end
			trailer = trailer .. text
		end
		--- what was produced so far (on exit, cancellation or timeout): the body plus any
		--- unscanned carry. `keep_carry`: the scan goes on (moved to the background), so a
		--- carry that may hold the start of the END marker stays for it.
		local function so_far(keep_carry)
			if phase == "body" then
				-- keep only the part of the carry that could still begin the END marker
				local keep = 0
				if keep_carry then
					for k = math.min(#carry, #END - 1), 1, -1 do
						if string.sub(carry, -k) == string.sub(END, 1, k) then
							keep = k
							break
						end
					end
				end
				acc:push(string.sub(carry, 1, #carry - keep))
				carry = string.sub(carry, #carry - keep + 1)
			end
			local res = acc:result()
			res.out = string.gsub(res.out, "^\r?\n", "")
			res.sandbox = sandbox_report(h)
			return res
		end
		--- After the move to the background: a job handle for this one command, not for the
		--- shell (dsh tool-bash promotes the command's own execution, never the session). It
		--- keeps scanning the shell's output for this command's END marker and the job ends
		--- there; the shell isn't reused (the next call already gets a fresh one), so it is
		--- stopped then. Same interface as a mare.proc job (see the jobs plugin).
		local function command_handle()
			local cap = cfg.shell_buffer_bytes
			local q = { unread = "", lost = 0, tail = "", total = 0, started = mare.task.clock() }
			sink = function(s)
				if s == "" then
					return
				end
				q.total = q.total + #s
				q.unread = q.unread .. s
				if #q.unread > cap then
					q.lost = q.lost + #q.unread - cap
					q.unread = string.sub(q.unread, -cap)
				end
				q.tail = q.tail .. s
				if #q.tail > cap then
					q.tail = string.sub(q.tail, -cap)
				end
			end
			local function ended(code, signal)
				q.state, q.code, q.signal, q.ended = "exited", code, signal, mare.task.clock()
			end
			local function trailer_code()
				return phase == "trailer" and tonumber(string.match(trailer, "^(%d+):[^\n]*\n")) or nil
			end
			local function pump()
				if q.state then
					return
				end
				local r = h:read(SHELL_READ)
				if r.text and r.text ~= "" then
					feed(r.text)
				end
				local code = trailer_code()
				if code then
					ended(code)
					ctx:spawn(function()
						pcall(h.stop, h, { grace_ms = 500 })
					end)
					return
				end
				local st = h:status()
				if st.state == "exited" then
					feed((h:read(SHELL_READ)).text or "")
					if phase == "body" then
						sink(carry)
						carry = ""
					end
					ended(trailer_code() or st.code, st.signal)
				end
			end
			local hd = {}
			function hd.status()
				pump()
				return {
					state = q.state or "running",
					code = q.code,
					signal = q.signal,
					elapsed_ms = (q.ended or mare.task.clock()) - q.started,
					bytes = q.total,
					unread = #q.unread + q.lost,
				}
			end
			function hd.read(_, o)
				pump()
				local max = (o and o.max_bytes) or 50 * 1024
				local text = string.sub(q.unread, 1, max)
				q.unread = string.sub(q.unread, max + 1)
				local dropped = q.lost
				q.lost = 0
				return { text = text, dropped = dropped, done = q.state ~= nil and q.unread == "" }
			end
			function hd.tail(_, n)
				pump()
				return string.sub(q.tail, -(n or 4096))
			end
			function hd.wait(self, o)
				local deadline = o and o.timeout_ms and (mare.task.clock() + o.timeout_ms)
				local cancel = o and o.cancel
				while true do
					pump()
					if q.state then
						return self:status()
					end
					if cancel and cancel:is_cancelled() then
						local st = self:status()
						st.cancelled = true
						return st
					end
					local left = deadline and (deadline - mare.task.clock()) or 100
					if left <= 0 then
						local st = self:status()
						st.timed_out = true
						return st
					end
					h:wait({ timeout_ms = math.min(100, left), cancel = cancel })
				end
			end
			function hd.kill(_, sig)
				return h:kill(sig)
			end
			function hd.stop(_, opts)
				return h:stop(opts)
			end
			return hd
		end
		local last = 0
		local limit = math.min(a.timeout_ms or cfg.bash_timeout_ms, cfg.bash_max_timeout_ms)
		local t0 = mare.task.clock()
		local last_out = t0
		local gen0 = detach_gen
		while true do
			local r = h:read(SHELL_READ)
			if r.text and r.text ~= "" then
				feed(r.text)
				last_out = mare.task.clock()
			end
			if phase == "trailer" then
				local code, dir = string.match(trailer, "^(%d+):([^\n]*)\n")
				if code then
					local res = so_far()
					res.out = string.gsub(res.out, "\r?\n$", "")
					if dir and dir ~= "" then
						if mare.os == "windows" then
							dir = string.gsub(dir, "/", "\\")
						end
						if dir ~= shell_cwd then
							set_shell_cwd(dir, "cd")
							notes[#notes + 1] = ("[working directory is now %s]"):format(dir)
						end
					end
					res.code, res.notes, res.fresh = tonumber(code), notes, fresh
					-- a failure the sandbox caused, with the path or host it refused (the
					-- permissions plugin's hint names it), like the one-shot runs. The shell's
					-- proxy outlives commands: a refused host counts only when this output names it
					if res.code ~= 0 and h.sandbox_denied then
						local ok, d = pcall(h.sandbox_denied, h, res.out)
						if ok and d and (not d.host or string.find(res.out, d.host, 1, true)) then
							res.denial = d
						end
					end
					return res
				end
			end
			if t.update and mare.task.clock() - last > cfg.update_interval_ms then
				last = mare.task.clock()
				t.update({ output = acc:tail_of(cfg.live_tail_bytes) })
			end
			local st = h:wait({ timeout_ms = 50, cancel = t.cancel })
			if st.state == "exited" then
				reset_shell(false)
				local rest = h:read(SHELL_READ)
				feed(rest.text or "")
				if phase == "start" then
					-- the marker never came: show what there was
					acc:push(carry)
					carry = ""
				end
				local res = so_far()
				-- what bash_result needs to recognise a shell that couldn't start (MSYS under
				-- the Windows sandbox: SANDBOX_MSYS_UNSUPPORTED)
				res.program = s.program
				res.sandbox = h.sandbox and select(2, pcall(h.sandbox, h)) or nil
				notes[#notes + 1] = st.signal and ("[shell killed by signal: %s]"):format(st.signal)
					or ("[shell exited: code %s]"):format(tostring(st.code))
				notes[#notes + 1] = SHELL_RESET
				res.code, res.notes, res.failed = st.code, notes, true
				return res
			end
			if st.cancelled or (t.cancel and t.cancel:is_cancelled()) then
				-- the user's interrupt (SPEC §6.8.1 row 4): SIGINT, 1 s, SIGTERM, the grace
				-- period, SIGKILL — a second Ctrl+C forces it. The signals go to the shell's
				-- process group, which the command shares (no job control); the shell is
				-- reset either way (SPEC §8.1: cancellation resets, never repairs)
				reset_shell({ interrupt = true })
				notes[#notes + 1] = "[command aborted]"
				notes[#notes + 1] = SHELL_RESET
				local res = so_far()
				res.notes, res.failed = notes, true
				return res
			end
			local now = mare.task.clock()
			local stalled = cfg.stall_ms > 0 and now - last_out >= cfg.stall_ms
			local detached = detach_gen ~= gen0
			if now - t0 >= limit or stalled or detached then
				-- outlived its timeout, silent for `stall_ms`, or sent away by the user (Ctrl+B):
				-- this command keeps running as a background job (SPEC §5.7 / §8.1) that ends
				-- with the command, and the next call gets a fresh shell
				reset_shell(false)
				local J = ctx:service("jobs")
				local id
				local job_over_limit
				local res
				if J then
					res = so_far(true)
					local job = J.track(J, ctx, {
						kind = "bash",
						description = mare.text.trunc_width((string.gsub(a.command, "%s+", " ")), 60),
						handle = command_handle(),
						background = true,
					})
					id = job and job.id
					job_over_limit = job and job.over_limit
				else
					pcall(h.stop, h, { grace_ms = 500 })
				end
				if detached and id then
					notes[#notes + 1] = ("[moved to background job %s by the user — check it with job_output]"):format(
						id
					)
				elseif stalled and now - t0 < limit then
					notes[#notes + 1] = id
							and ("[no output for %ds; still running as background job %s — check it with job_output, or stop it with job_kill]"):format(
								cfg.stall_ms // 1000,
								id
							)
						or "[command produced no output and was stopped]"
				else
					notes[#notes + 1] = id
							and ("[still running after %dms; moved to background job %s]"):format(limit, id)
						or ("[command timed out after %.1fs]"):format((now - t0) / 1000)
				end
				if id and job_over_limit then
					notes[#notes + 1] = ("[this job exceeds the limit of %d running background jobs; stop one with job_kill]"):format(
						job_over_limit
					)
				end
				res = res or so_far()
				local hint = input_prompt_hint(res.out)
				if hint then
					notes[#notes + 1] = hint
				end
				notes[#notes + 1] = SHELL_RESET
				res.notes, res.failed, res.job_id = notes, id == nil, id
				return res
			end
		end
	end
	--- the bash tool: persistent shell, or a temporary one for `workdir`, background jobs,
	--- escalated sandboxes and `shell_session = "fresh"`
	local function bash_with_cwd(a, t, runner)
		local temp = cfg.shell_session ~= "persistent"
			or a.run_in_background
			or a.tty == true
			or a.stdin == true
			or (a.workdir and a.workdir ~= "")
			or a.sandbox_permissions ~= nil
		if temp then
			local a2 = {}
			for k, v in pairs(a) do
				a2[k] = v
			end
			local base = cfg.shell_session == "persistent" and ensure_shell_cwd() or start_cwd
			if a.workdir and a.workdir ~= "" then
				local w = a.workdir
				if not string.match(w, "^/") and not string.match(w, "^%a:[/\\]") then
					w = base .. "/" .. w
				end
				a2._cwd = mare.fs.resolve(w)
			else
				a2._cwd = base
			end
			return runner(a2, t)
		end
		shell_rx:recv()
		fg_commands = fg_commands + 1
		local ok, r = pcall(run_persistent, a, t)
		fg_commands = fg_commands - 1
		shell_tx:send(true)
		if not ok then
			error(r, 0)
		end
		-- a flood already streamed to its own spill file (the complete output)
		local spill = r.spill or new_spill()
		local _, nlines = string.gsub(r.out or "", "\n", "")
		if not r.spill and (#(r.out or "") > MAX_BYTES or nlines > MAX_LINES) then
			pcall(mare.proc.spill_write, spill, r.out)
		end
		local notes = r.notes or {}
		if r.code then
			notes[#notes + 1] = ("[Command finished with exit code %d]"):format(r.code)
		end
		local out, binary = clean_output(r.out or "")
		local res = bash_result(a, {
			out = out,
			binary = binary,
			code = nil, -- the trailer above reports it
			exit_code = r.code, -- for the MSYS check only
			program = r.program,
			sandbox = r.sandbox,
			denial = r.denial,
			notes = notes,
			failed = r.failed,
			job_id = r.job_id,
		}, spill)
		res.is_error = res.is_error or (r.code ~= nil and r.code ~= 0)
		res.details = res.details or {}
		res.details.code = r.code
		return res
	end

	return { bash_direct = bash_direct, bash_job = bash_job, bash_with_cwd = bash_with_cwd }
end
