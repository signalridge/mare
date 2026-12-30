-- tools.bash_remote: foreground bash execution over a remote `mare.Target` (P2b).
-- Refuses run_in_background, stdin, tty and never uses the local persistent shell,
-- local process_env, local prelude, or timeout-to-background.
return function(D, validate_timeout)
	local cfg = D.cfg
	local LIVE_TAIL_BYTES = 4096
	local UPDATE_INTERVAL_MS = 150
	local new_spill, clean_output, bash_result =
		D.bash_output.new_spill, D.bash_output.clean_output, D.bash_output.bash_result
	local SPILL = D.bash_output.spill_prefix
	local target_mod = require("tools.target")

	local function refuse(msg)
		return {
			content = msg,
			is_error = true,
			error_code = "ENV_UNSUPPORTED",
			refused = true,
		}
	end

	local function env_err(id, err, code)
		return {
			content = target_mod.format_env_error(id, err, code),
			is_error = true,
			error_code = code,
		}
	end

	-- Explicit non-interactive defaults only: local env vars, tokens, PATH, HOME,
	-- MARE_PEER_SOCKET, MARE_DETACHED_PID and cfg.env.set are never sent to the target.
	local function remote_env(remote_cwd)
		return {
			TERM = "dumb",
			PAGER = "cat",
			GIT_PAGER = "cat",
			GH_PAGER = "cat",
			NO_COLOR = "1",
			MARE_CWD = remote_cwd,
		}
	end

	local function run(a, t)
		local terr = validate_timeout(a)
		if terr then
			return { content = terr, is_error = true }
		end
		if a.run_in_background == true then
			return refuse(
				"run_in_background is not available on a remote environment yet; run the command in the foreground instead."
			)
		end
		if a.stdin == true then
			return refuse(
				"stdin is not available on a remote environment yet; pass input inside the command (for example with a heredoc or printf pipe) instead."
			)
		end
		if a.tty == true then
			return refuse("tty is not available on a remote environment yet; run the command without tty instead.")
		end

		local target = t and t.target
		local id = target:id()

		-- If `/env reconnect` closed the pre-approval handle for the *same* generation
		-- before execution began, pick up the live handle without failing or re-asking.
		if target:status() == "closed" then
			local envs = D.svc and D.svc.environments
			local cur = envs and envs.current and envs:current() or nil
			if not cur or cur.env_id ~= id or cur.fingerprint ~= target:generation() then
				return env_err(id, "environment configuration changed", "ENV_CHANGED")
			end
			if envs and envs.resolve then
				local resolved, rerr, rcode = envs:resolve(nil, t.cancel)
				if not resolved then
					return env_err(id, rerr, rcode or "ENV_OFFLINE")
				end
				target = resolved
			end
		end

		local sh, serr, scode = target.proc.shell({ login = cfg.shell_login })
		if not sh then
			if target_mod.is_env_code(scode) then
				return env_err(id, serr, scode)
			end
			return {
				content = ("No shell available on %s: %s"):format(id, tostring(serr or "unknown error")),
				is_error = true,
			}
		end

		local args = {}
		for i, v in ipairs(sh.args or {}) do
			args[i] = v
		end
		-- End shell option parsing so commands beginning with `-` arrive verbatim.
		args[#args + 1] = "--"
		args[#args + 1] = a.command

		local envs = D.svc and D.svc.environments
		local binding = envs and envs.child_binding and envs:child_binding() or nil
		local remote_cwd = (type(a._cwd) == "string" and a._cwd ~= "") and a._cwd or (binding and binding.cwd) or "/"
		local base_cwd = (binding and binding.cwd) or remote_cwd

		local tail = ""
		local last, last_tail = 0, ""
		local spill = new_spill()
		local timeout_ms = math.min(a.timeout_ms or cfg.bash_timeout_ms, cfg.bash_max_timeout_ms)
		local started = mare.task.clock()

		local r, rerr, rcode
		D.remote_fg_commands = (D.remote_fg_commands or 0) + 1
		local _rfg_guard <close> = require("mare_lib").guard(function()
			D.remote_fg_commands = math.max(0, (D.remote_fg_commands or 1) - 1)
		end)
		r, rerr, rcode = target.proc.run({
			cmd = sh.path,
			args = args,
			stderr = "merge",
			spill = spill,
			spill_prefix = SPILL,
			timeout_ms = timeout_ms,
			cancel = t.cancel,
			cwd = remote_cwd,
			env = remote_env(base_cwd),
			on_output = function(chunk)
				tail = tail .. chunk
				if #tail > 2 * LIVE_TAIL_BYTES then
					local start = D.bash_output.utf8_align_start(tail, #tail - LIVE_TAIL_BYTES + 1)
					tail = string.sub(tail, start)
				end
				local now = mare.task.clock()
				if t.update and now - last > UPDATE_INTERVAL_MS then
					local live = mare.text.utf8_trim_tail(tail)
					if live ~= "" and live ~= last_tail then
						last = now
						last_tail = live
						t.update({ output = live })
					end
				end
			end,
		})

		if not r then
			D.bash_output.remove_spill(spill)
			if target_mod.is_env_code(rcode) then
				return env_err(id, rerr, rcode)
			end
			return {
				content = ("Could not run command on %s: %s"):format(id, tostring(rerr or "unknown error")),
				is_error = true,
			}
		end

		local notes = {}
		if r.timed_out then
			notes[#notes + 1] = ("[command timed out after %.1fs (timeout %.1fs); terminated on %s because background jobs are not available remotely yet]"):format(
				(mare.task.clock() - started) / 1000,
				timeout_ms / 1000,
				id
			)
		end
		if r.cancelled then
			notes[#notes + 1] = "[command aborted]"
		end
		if r.code == nil and r.signal ~= nil and not r.timed_out and not r.cancelled then
			notes[#notes + 1] = ("[command killed by signal %d]"):format(r.signal)
		end
		if r.background_left then
			notes[#notes + 1] = ("[the command exited; background processes it started may still be running on %s]"):format(
				id
			)
		end
		if r.stop_unconfirmed then
			notes[#notes + 1] = "[stop_unconfirmed: the remote process tree could not be confirmed stopped]"
		end

		local out, binary = clean_output(r.stdout or "")
		local res = bash_result(a, {
			out = out,
			binary = binary,
			dropped = r.dropped,
			spill_incomplete = r.spill_incomplete,
			spill_unfinished = r.spill_unfinished,
			code = r.code,
			notes = notes,
			failed = r.timed_out or r.cancelled or (r.code == nil and r.signal ~= nil),
			program = sh.path,
		}, spill)
		if r.signal ~= nil then
			res.details = res.details or {}
			res.details.signal = r.signal
		end
		return res
	end

	return { run = run }
end
