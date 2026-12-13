-- Session-owned local recovery spill store shared by result policies, renderers and other producers.
local PREFIX = "spill:v1:"
local MAX_SPILL_BYTES = 8 * 1024 * 1024
local MAX_SPILL_BASE64 = 11184812
local MAX_TEXT_LIMIT = 2000

return {
	name = "spill",
	provide = { "spill" },
	config_schema = {
		root = { type = "string", desc = "Directory of the local spill store." },
		cleanup_period_days = { type = "integer", default = 30, desc = "Days stored spills are kept." },
	},
	apply = function(ctx, cfg)
		local lib = require("mare_lib")
		local service = {}
		local local_store = mare.spill.new_local({
			root = cfg.root,
			cleanup_period_days = cfg.cleanup_period_days,
			sweep_bash_spills = true,
		})
		ctx:effect(function()
			return function()
				local_store.dispose()
			end
		end, "spill local store")
		ctx:on("session/deleted", function(ev)
			if type(ev) == "table" and type(ev.session_id) == "string" and ev.session_id ~= "" then
				pcall(local_store.release_session, ev.session_id)
				if mare.spill and mare.spill.release_session then
					pcall(mare.spill.release_session, ev.session_id)
				end
			end
		end)
		local function unpack_spill_id(spill_id)
			if type(spill_id) ~= "string" or #spill_id > 65536 or spill_id:sub(1, #PREFIX) ~= PREFIX then
				lib.fail("invalid_arguments", "invalid spill locator")
			end
			local encoded = spill_id:sub(#PREFIX + 1):match("^([A-Za-z0-9_-]+)$")
			if not encoded then
				lib.fail("invalid_arguments", "invalid spill locator")
			end
			local raw = mare.crypto.base64url_decode(encoded)
			if raw == nil or raw == "" or mare.crypto.base64url_encode(raw) ~= encoded then
				lib.fail("invalid_arguments", "noncanonical spill locator")
			end
			return raw
		end
		local function active_session_id(missing_code)
			local session = ctx:get("session")
			local info = session and session:info()
			if type(info) ~= "table" or type(info.session_id) ~= "string" or info.session_id == "" then
				lib.fail(missing_code or "spill.unknown_spill", "spill requires an active session")
			end
			return info.session_id
		end
		local function save_for(method, owner, content, opts)
			assert(type(owner) == "string" and owner ~= "", "spill requires a session owner")
			local ref = local_store[method](owner, content, opts)
			local result = {}
			for key, value in pairs(ref) do
				if key ~= "spill_id" then
					result[key] = value
				end
			end
			result.spill_id = PREFIX .. mare.crypto.base64url_encode(ref.spill_id)
			return result
		end
		local function is_raw_spill_id(spill_id)
			return type(spill_id) == "string"
				and #spill_id > 0
				and #spill_id <= 65536
				and not spill_id:match("^spill:")
				and spill_id:match("^[^:]+:.+$") ~= nil
		end
		local function classify_read_error(err)
			if type(err) == "table" and type(err.code) == "string" then
				error(err, 0)
			end
			local msg = lib.clean_error(err)
			local lower = msg:lower()
			if
				lower:find("cursor exceeds", 1, true)
				or lower:find("limit must be", 1, true)
				or lower:find("offset >= 1", 1, true)
				or lower:find("utf-8", 1, true)
				or lower:find("utf8", 1, true)
			then
				lib.fail("invalid_arguments", msg)
			end
			if
				lower:find("sandbox:", 1, true)
				or lower:find("deny_read", 1, true)
				or lower:find("access denied", 1, true)
				or lower:find("permission denied", 1, true)
			then
				lib.fail("denied", msg)
			end
			lib.fail("spill.unknown_spill", msg)
		end
		local function read_for(method, owner, spill_id, opts)
			local backend_opts = { session_id = owner }
			if opts and opts.offset ~= nil then
				backend_opts.cursor = opts.offset
			end
			if opts and opts.limit ~= nil then
				backend_opts.limit = opts.limit
			end
			local ok, res
			if type(spill_id) == "string" and spill_id:sub(1, #PREFIX) ~= PREFIX then
				if not is_raw_spill_id(spill_id) then
					lib.fail("invalid_arguments", "invalid spill locator")
				end
				ok, res = pcall(mare.spill[method], spill_id, backend_opts)
			else
				local raw = unpack_spill_id(spill_id)
				ok, res = pcall(local_store[method], raw, backend_opts)
			end
			if not ok then
				classify_read_error(res)
			end
			local next_offset = res.more and res.next_byte or nil
			if method == "read_bytes" then
				return { bytes = res.bytes, next_offset = next_offset, size = res.size }
			end
			return { content = res.content, next_offset = next_offset }
		end
		local function delete_for(owner, spill_id)
			local raw = unpack_spill_id(spill_id)
			local ok, removed = pcall(local_store.delete, raw, { session_id = owner })
			if not ok then
				if type(removed) == "table" and type(removed.code) == "string" then
					error(removed, 0)
				end
				lib.fail("spill.unknown_spill", lib.clean_error(removed))
			end
			return removed ~= false
		end
		local function bounded_int(v, name, min, max)
			if v == nil then
				return
			end
			if type(v) ~= "number" or v % 1 ~= 0 or v < min or (max and v > max) then
				local msg = max and string.format("%s must be between %d and %d", name, min, max)
					or string.format("%s must be >= %d", name, min)
				lib.fail("invalid_arguments", msg)
			end
		end

		function service.save(_, _, opts)
			local owner = active_session_id("unavailable")
			if type(opts) ~= "table" then
				lib.fail("invalid_arguments", "spill.save requires an arguments table")
			end
			local has_content = opts.content ~= nil
			local has_data = opts.data_base64 ~= nil
			if has_content == has_data then
				lib.fail("invalid_arguments", "spill.save requires exactly one of `content` or `data_base64`")
			end
			if has_content then
				if type(opts.content) ~= "string" then
					lib.fail("invalid_arguments", "spill.save `content` must be a string")
				end
				local saved = save_for("save", owner, opts.content)
				return { spill_id = saved.spill_id, size = saved.size }
			end
			if type(opts.data_base64) ~= "string" then
				lib.fail("invalid_arguments", "spill.save `data_base64` must be a string")
			end
			if #opts.data_base64 > MAX_SPILL_BASE64 then
				lib.fail("invalid_arguments", "base64 payload exceeds 8 MiB limit")
			end
			local bytes = mare.crypto.base64_decode(opts.data_base64)
			if bytes == nil or mare.crypto.base64_encode(bytes) ~= opts.data_base64 then
				lib.fail("invalid_arguments", "invalid canonical padded base64 payload")
			end
			if #bytes > MAX_SPILL_BYTES then
				lib.fail("invalid_arguments", "spill payload exceeds 8 MiB limit")
			end
			local saved = save_for("save_bytes", owner, bytes)
			return { spill_id = saved.spill_id, size = saved.size }
		end

		function service.read(_, _, spill_id, opts)
			local owner = active_session_id()
			opts = opts or {}
			local encoding = opts.encoding or "text"
			bounded_int(opts.offset, "offset", 0)
			if encoding == "base64" then
				bounded_int(opts.limit, "base64 read limit", 1, MAX_SPILL_BYTES)
				local page = read_for("read_bytes", owner, spill_id, { offset = opts.offset, limit = opts.limit })
				return {
					data_base64 = mare.crypto.base64_encode(page.bytes),
					next_offset = page.next_offset,
					size = page.size,
				}
			elseif encoding == "text" then
				bounded_int(opts.limit, "text read limit", 1, MAX_TEXT_LIMIT)
				local page = read_for("read", owner, spill_id, { offset = opts.offset, limit = opts.limit })
				return {
					content = page.content,
					next_offset = page.next_offset,
				}
			else
				lib.fail("invalid_arguments", "unknown read encoding: " .. tostring(encoding))
			end
		end

		function service.delete(_, _, spill_id)
			local owner = active_session_id()
			if not delete_for(owner, spill_id) then
				lib.fail("spill.unknown_spill", "spill object not found")
			end
			return {}
		end

		function service.save_owned(_, _, owner, content, opts)
			return save_for("save", owner, content, opts)
		end
		function service.save_file(_, _, owner, src_path, opts)
			return save_for("save_file", owner, src_path, opts)
		end
		function service.save_bytes(_, _, owner, content, opts)
			return save_for("save_bytes", owner, content, opts)
		end
		function service.read_owned(_, _, owner, spill_id, opts)
			return read_for("read", owner, spill_id, opts)
		end
		function service.read_bytes(_, _, owner, spill_id, opts)
			return read_for("read_bytes", owner, spill_id, opts)
		end
		function service.delete_owned(_, _, owner, spill_id)
			return delete_for(owner, spill_id)
		end
		function service.share(_, _, source_id, fork_id)
			local_store.share(source_id, fork_id)
			if mare.spill and mare.spill.share then
				mare.spill.share(source_id, fork_id)
			end
		end
		function service.inherits(_, _, child_id, ancestor_id)
			return local_store.inherits(child_id, ancestor_id)
		end

		-- a mare.Service: `caller` in a method is the calling plugin's ctx
		lib.service(ctx, "spill", service)
	end,
}
