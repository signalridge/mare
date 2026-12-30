-- statusline.external: external statusLine command runner and status segment;
-- part of the `statusline` plugin (plugins/statusline.lua).
local M = {}

local MAX_INITIAL_RETRIES = 2
local RETRY_BASE_MS = 250
local KILL_GRACE_MS = 250

local function build_payload(ctx, S)
	local m = ctx.llm:current()
	local usage_service = ctx:get("usage")
	local used = usage_service and usage_service:context_tokens() or 0
	local window = m and m.context_window or nil
	local session_service = ctx:get("session")
	local info = session_service and session_service:info() or {}
	local totals = usage_service and usage_service:totals() or {}
	local status_service = ctx:get("status")
	return mare.json.encode({
		session_id = info.session_id,
		transcript_path = info.path,
		cwd = mare.cwd,
		width = mare.ui.width and mare.ui.width() or nil,
		model = m and { id = m.id, name = m.name, ref = m.ref } or nil,
		context = {
			used = used,
			window = window,
			percent = window and window > 0 and math.floor(used * 100 / window) or nil,
		},
		cost = totals.cost,
		git_branch = S.branch,
		-- the unified agent state: state, message, session, seq
		status = status_service and status_service:get() or nil,
	})
end

local function resolve_command(command)
	if type(command) == "table" then
		return command[1], { table.unpack(command, 2) }
	end
	if mare.os == "windows" then
		local comspec = mare.env("COMSPEC")
		if type(comspec) ~= "string" or comspec:match("^%s*$") then
			comspec = "cmd.exe"
		end
		return comspec, { "/d", "/s", "/c", command }
	end
	return "sh", { "-c", command }
end

local function warn_once(ctx, key, msg, state)
	if state.last_error == key then
		return
	end
	state.last_error = key
	if ctx.logger and ctx.logger.warn then
		ctx.logger:warn(msg)
	elseif mare.log then
		mare.log("warn", msg)
	end
end

local function invalidate_all(ctx)
	ctx.ui:invalidate("external")
	ctx.ui:invalidate("left")
	ctx.ui:invalidate("right")
end

local function run_error_details(cmd, cfg, ok, r)
	if not ok then
		local err = tostring(r)
		return "spawn:" .. tostring(cmd) .. ":" .. err,
			("statusline command failed to launch (%s): %s"):format(tostring(cmd), err),
			"statusline: failed to launch"
	end
	if r and r.timed_out then
		local ms = tostring(cfg.command_timeout_ms)
		local suffix = r.stop_unconfirmed and " (stop unconfirmed)" or ""
		return "timeout:" .. ms .. suffix,
			("statusline command timed out after %sms%s"):format(ms, suffix),
			("statusline: timed out (%sms)%s"):format(ms, suffix)
	end
	local code = r and r.code
	local code_str = code == nil and "unknown" or tostring(code)
	return "exit:" .. code_str,
		("statusline command exited with code %s"):format(code_str),
		("statusline: exit %s"):format(code_str)
end

function M.create(ctx, cfg, S)
	local running = false
	local rerun = false
	local retry_pending = false
	local has_output = false
	local retries = 0
	local diag = { last_error = nil }
	local cancel = mare.task and mare.task.token and mare.task.token() or nil
	if ctx.effect and cancel then
		ctx:effect(function()
			return function()
				cancel:cancel()
			end
		end, "statusline external")
	end

	local start_run
	local function schedule_retry()
		if retry_pending or has_output or retries >= MAX_INITIAL_RETRIES then
			return
		end
		if cancel and cancel:is_cancelled() then
			return
		end
		retries = retries + 1
		local delay_ms = RETRY_BASE_MS * retries
		retry_pending = true
		ctx:spawn(function()
			local _clear <close> = require("mare_lib").guard(function()
				retry_pending = false
			end)
			if not mare.task.sleep(delay_ms, cancel) then
				return
			end
			if cancel and cancel:is_cancelled() then
				return
			end
			if not has_output then
				start_run()
			end
		end)
	end

	start_run = function()
		if not cfg.command then
			return
		end
		if cancel and cancel:is_cancelled() then
			return
		end
		if running then
			rerun = true
			return
		end
		running = true
		ctx:spawn(function()
			local _reset <close> = require("mare_lib").guard(function()
				running = false
				rerun = false
			end)
			repeat
				rerun = false
				local payload = build_payload(ctx, S)
				local cmd, args = resolve_command(cfg.command)
				local ok, r = pcall(mare.proc.run, {
					cmd = cmd,
					args = args,
					input = payload,
					timeout_ms = cfg.command_timeout_ms,
					kill_grace_ms = KILL_GRACE_MS,
					cancel = cancel,
					max_output = 4096,
				})
				if cancel and cancel:is_cancelled() then
					return
				end
				if ok and r and not r.timed_out and r.code == 0 then
					has_output = true
					retries = 0
					diag.last_error = nil
					S.external_error = nil
					local line = (string.match(r.stdout or "", "^([^\n]*)") or ""):gsub("\r+$", "")
					S.external_text = mare.text.sanitize(line)
					invalidate_all(ctx)
				else
					local key, log_msg, short_msg = run_error_details(cmd, cfg, ok, r)
					warn_once(ctx, key, log_msg, diag)
					if not has_output then
						S.external_error = short_msg
						invalidate_all(ctx)
						if not rerun then
							schedule_retry()
						end
					end
				end
			until not rerun
		end)
	end

	return start_run
end

return M
