-- mare_lib.local_spill: recognize paths inside the active session's local spill directory
-- without following symlinks out of it or crossing into another session's directory.
local M = {}

local function is_abs_local(p)
	if type(p) ~= "string" or p == "" or p:find("%z") then
		return false
	end
	if mare.os == "windows" then
		return p:match("^%a:[/\\]") ~= nil or p:sub(1, 2) == "\\\\"
	end
	return p:sub(1, 1) == "/"
end

local function configured_spill_root()
	local plugins = mare.config and mare.config.plugins
	local spill_cfg = type(plugins) == "table" and plugins.spill or nil
	if type(spill_cfg) == "table" and type(spill_cfg.root) == "string" and spill_cfg.root ~= "" then
		return spill_cfg.root
	end
	return mare.paths and mare.paths.state and (mare.paths.state .. "/spill-results") or nil
end

--- Return the active session's un-resolved local spill directory path, or nil.
function M.session_spill_dir(session_id)
	local root = configured_spill_root()
	if not root then
		return nil
	end
	local owner = (type(session_id) == "string" and session_id ~= "") and session_id or "host"
	return root .. "/" .. mare.crypto.sha256(owner)
end

--- Return true iff `raw_path` is a direct non-symlinked entry inside this session's local spill dir.
function M.is_local_spill_path(raw_path, session_id)
	if not is_abs_local(raw_path) then
		return false
	end
	local root = configured_spill_root()
	if not root then
		return false
	end
	local owner = (type(session_id) == "string" and session_id ~= "") and session_id or "host"
	local owner_hash = mare.crypto.sha256(owner)
	local dir = root .. "/" .. owner_hash
	local ok_r, root_res = pcall(mare.fs.resolve_path, root)
	local ok_d, dir_res = pcall(mare.fs.resolve_path, dir)
	if
		not ok_r
		or type(root_res) ~= "table"
		or not root_res.physical
		or not root_res.logical
		or not ok_d
		or type(dir_res) ~= "table"
		or not dir_res.physical
		or not dir_res.logical
	then
		return false
	end
	if
		not mare.fs.path_within(dir_res.physical, root_res.physical, true)
		or dir_res.physical:sub(#root_res.physical + 2) ~= owner_hash
	then
		return false
	end
	local ok_p, res = pcall(mare.fs.resolve_path, raw_path)
	if not ok_p or type(res) ~= "table" or not res.physical or not res.logical then
		return false
	end
	local dl, dp = dir_res.logical, dir_res.physical
	if not mare.fs.path_within(res.logical, dl, true) or not mare.fs.path_within(res.physical, dp, true) then
		return false
	end
	if res.physical == dp or res.logical == dl then
		return false
	end
	local tail_l = res.logical:sub(#dl + 2)
	local tail_p = res.physical:sub(#dp + 2)
	if tail_l == "" or tail_l ~= tail_p then
		return false
	end
	if tail_l:find("/", 1, true) or (mare.os == "windows" and tail_l:find("\\", 1, true)) then
		return false
	end
	return true
end

return M
