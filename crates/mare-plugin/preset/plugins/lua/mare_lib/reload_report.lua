-- Shared formatting helpers for `ctx.kernel:reload_report` results and reload error messages.
local T = mare.i18n.bind("commands")
local M = {}

function M.clean_error(err)
	local lib = require("mare_lib")
	local msg = lib.error_message(err) or "unknown error"
	msg = msg:match("^(.-)%s*stack traceback:") or msg
	while msg:find("^runtime error: ") do
		msg = msg:sub(16)
	end
	msg = msg:gsub("^kernel%.[%w_]+ failed:%s*", "")
	local cleaned = lib.clean_error(msg)
	return cleaned ~= "" and cleaned or (msg:gsub("%s+$", ""))
end

local function has_item(list, value)
	for _, item in ipairs(list or {}) do
		if item == value then
			return true
		end
	end
	return false
end

local function failure_for(report, id, translate)
	local prefix = "plugin " .. id .. " failed"
	for _, line in ipairs(report and report.failures or {}) do
		if type(line) == "string" and (line == prefix or line:sub(1, #prefix + 2) == prefix .. ": ") then
			if line == prefix then
				return translate and T("failed to apply") or "failed to apply"
			end
			return M.clean_error(line:sub(#prefix + 3))
		end
	end
	return nil
end

function M.format_plugin_failure(name, active, detail, translate)
	if translate then
		return active
				and T(
					"{name} reload failed (previous version stays active): {detail}",
					{ name = name, detail = detail }
				)
			or T(
				"{name} reload failed (previous version is no longer active): {detail}",
				{ name = name, detail = detail }
			)
	end
	local state = active and "previous version stays active" or "previous version is no longer active"
	return ("%s reload failed (%s): %s"):format(name, state, detail)
end

local function is_plugin_failure_line(line, failed_ids)
	for id in pairs(failed_ids) do
		local prefix = "plugin " .. id .. " failed"
		if line == prefix or line:sub(1, #prefix + 2) == prefix .. ": " then
			return true
		end
	end
	return false
end

function M.collect_failure_lines(report, target, translate)
	local lines = {}
	local failed_list = report and report.failed_plugins or {}
	local failed_ids = {}
	local ordered = {}
	if target and has_item(failed_list, target) then
		ordered[#ordered + 1] = target
		failed_ids[target] = true
	end
	for _, id in ipairs(failed_list) do
		if not failed_ids[id] then
			ordered[#ordered + 1] = id
			failed_ids[id] = true
		end
	end
	for _, id in ipairs(ordered) do
		local status = mare.plugins.status(id)
		local detail = failure_for(report, id, translate)
			or (status.failure and status.failure.summary)
			or (translate and T("plugin failed to apply; see /plugins") or "plugin failed to apply; see /plugins")
		lines[#lines + 1] = M.format_plugin_failure(id, status.active, detail, translate)
	end
	for _, line in ipairs(report and report.failures or {}) do
		if type(line) == "string" and not is_plugin_failure_line(line, failed_ids) then
			lines[#lines + 1] = M.clean_error(line)
		end
	end
	return lines, target ~= nil and failed_ids[target] == true
end

return M
