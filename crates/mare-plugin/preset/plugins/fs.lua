-- fs: policy-constrained filesystem read/write/list/stat service (SPEC §5.8.1).
---@type mare.PluginDef
return {
	name = "fs",
	tags = { "minimal" },
	provide = { "fs" },
	apply = function(ctx)
		local lib = require("mare_lib")
		local fs_read = mare.fs.read
		local fs_write = mare.fs.write
		local fs_list = mare.fs.list
		local fs_stat = mare.fs.stat
		local base64_encode = mare.crypto.base64_encode
		local base64_decode = mare.crypto.base64_decode
		local json_array = mare.json.array

		local Fs = require("cordis").class("FsService", mare.Service)
		function Fs:constructor(owner)
			Fs.super.constructor(self, owner, "fs")
		end

		local function fail_io(op, path, err)
			error(lib.fail("fs.io_failed", ("%s `%s`: %s"):format(op, path, tostring(err))), 0)
		end

		function Fs:read(path, opts)
			opts = opts or {}
			if opts.max_bytes ~= nil and opts.max_bytes < 0 then
				error(lib.fail("invalid_arguments", "max_bytes must be non-negative"), 0)
			end
			local ok, bytes, err = pcall(fs_read, path, {
				max_bytes = opts.max_bytes,
				session_policy = true,
			})
			if not ok or bytes == nil then
				fail_io("fs.read", path, ok and err or bytes)
			end
			---@cast bytes string
			return { data_base64 = base64_encode(bytes) }
		end

		function Fs:write(path, data_base64, opts)
			opts = opts or {}
			if type(data_base64) ~= "string" or data_base64:find("%s") then
				error(lib.fail("invalid_arguments", "invalid data_base64"), 0)
			end
			local bytes = base64_decode(data_base64)
			if bytes == nil then
				error(lib.fail("invalid_arguments", "invalid data_base64"), 0)
			end
			local ok, written, err = pcall(fs_write, path, bytes, {
				atomic = opts.atomic == true,
				create_new = opts.create_new == true,
				session_policy = true,
				capture_snapshot = true,
			})
			if not ok or not written then
				fail_io("fs.write", path, ok and err or written)
			end
			return {}
		end

		function Fs:list(path)
			local ok, entries, err = pcall(fs_list, path, {
				strict = true,
				filter_denied = true,
				session_policy = true,
			})
			if not ok or entries == nil then
				fail_io("fs.list", path, ok and err or entries)
			end
			---@cast entries mare.FsListEntries
			local data = {}
			for _, entry in ipairs(entries) do
				data[#data + 1] = {
					file_name = entry.name,
					is_file = entry.kind == "file",
					is_directory = entry.kind == "dir",
				}
			end
			return { data = json_array(data) }
		end

		function Fs:stat(path)
			local ok, st, err = pcall(fs_stat, path, {
				strict = true,
				session_policy = true,
			})
			if not ok or st == nil then
				fail_io("fs.stat", path, ok and err or st)
			end
			---@cast st table
			return {
				is_file = st.kind == "file",
				is_directory = st.kind == "dir",
				size = st.size,
				created_at_ms = st.ctime or 0,
				modified_at_ms = math.floor(st.mtime or 0),
				mode = st.mode,
				nlink = st.nlink,
			}
		end

		ctx:plugin(Fs)
	end,
}
