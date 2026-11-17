-- Storage mechanisms shared by result policies, renderers and other producers.
-- Backends own their opaque handles and must enforce the supplied session owner.
local PREFIX = "output:v1:"
return {
	name = "output",
	provide = { "output" },
	-- a native Cordis plugin (CK-3, §14)
	cordis = true,
	inject = { "bus" },
	config_schema = {
		root = { type = "string", desc = "Directory of the local output store." },
		backend = { type = "string", default = "local", desc = "Name of the output store backend." },
		cleanup_period_days = { type = "integer", default = 30, desc = "Days stored outputs are kept." },
	},
	apply = function(ctx, cfg)
		local backends, service = {}, {}
		local local_store = mare.spill.new_local({ root = cfg.root, cleanup_period_days = cfg.cleanup_period_days })
		backends["local"] = local_store
		ctx:effect(function()
			return function()
				local_store.dispose()
			end
		end, "output local store")
		local function changed(name, kind)
			ctx.bus:emit("output/backends-changed", { name = name, kind = kind })
		end
		local function backend(name)
			assert(type(name) == "string" and backends[name], "output backend unavailable: " .. tostring(name))
			return backends[name]
		end
		local function unpack_handle(handle)
			assert(type(handle) == "string" and #handle <= 65536, "invalid output locator")
			assert(handle:sub(1, #PREFIX) == PREFIX, "invalid output locator")
			local name, namespace, encoded =
				handle:sub(#PREFIX + 1):match("^([a-z][a-z0-9_-]*):([A-Za-z0-9_-]+):([A-Za-z0-9_-]+)$")
			assert(name, "invalid output locator")
			local identity = mare.crypto.base64url_decode(namespace)
			assert(mare.crypto.base64url_encode(identity) == namespace, "noncanonical output namespace")
			assert(backend(name).identity == identity, "output backend namespace changed: " .. name)
			local raw = mare.crypto.base64url_decode(encoded)
			assert(mare.crypto.base64url_encode(raw) == encoded, "noncanonical output locator")
			return name, raw
		end
		function service.register(_, caller, name, implementation)
			assert(
				type(name) == "string" and #name <= 64 and name:match("^[a-z][a-z0-9_-]*$"),
				"invalid output backend name"
			)
			assert(not backends[name], "output backend already registered: " .. name)
			assert(type(implementation) == "table", "output backend must be a table")
			assert(
				type(implementation.identity) == "string"
					and #implementation.identity > 0
					and #implementation.identity <= 128,
				"output backend requires a stable opaque identity"
			)
			local captured = { identity = implementation.identity }
			for _, method in ipairs({ "save", "read", "remove", "save_bytes", "read_bytes", "dispose" }) do
				assert(type(implementation[method]) == "function", "output backend missing " .. method)
				captured[method] = implementation[method]
			end
			backends[name] = captured
			local removed = false
			local function remove()
				if removed then
					return
				end
				removed = true
				if backends[name] == captured then
					backends[name] = nil
					changed(name, "removed")
				end
				captured.dispose()
			end
			-- the backend is withdrawn with the registering plugin's fiber (SPEC 3.2, CK-3)
			caller:effect(function()
				return remove
			end, "output backend " .. name)
			changed(name, "registered")
			return remove
		end
		function service.list()
			local result = {}
			for name in pairs(backends) do
				result[#result + 1] = { name = name, selected = name == cfg.backend }
			end
			table.sort(result, function(a, b)
				return a.name < b.name
			end)
			return result
		end
		local function strip_backend(opts)
			if opts == nil then
				return nil
			end
			local copy, has = {}, false
			for key, value in pairs(opts) do
				if key ~= "backend" then
					copy[key] = value
					has = true
				end
			end
			return has and copy or nil
		end
		local function save(method, owner, content, opts)
			assert(type(owner) == "string" and owner ~= "", "output requires a session owner")
			local name = opts and opts.backend or cfg.backend
			local implementation = backend(name)
			local ref = implementation[method](owner, content, strip_backend(opts))
			local ok, failure = pcall(function()
				assert(
					type(ref) == "table" and type(ref.handle) == "string" and ref.handle ~= "" and #ref.handle <= 32768,
					"output backend returned an invalid reference"
				)
				assert(
					type(ref.size) == "number" and ref.size >= 0 and ref.size <= 9007199254740991 and ref.size % 1 == 0,
					"output backend returned an invalid size"
				)
			end)
			if not ok then
				if type(ref) == "table" and type(ref.handle) == "string" then
					pcall(implementation.remove, owner, ref.handle)
				end
				error(failure, 0)
			end
			local result = {}
			for key, value in pairs(ref) do
				result[key] = value
			end
			result.handle = PREFIX
				.. name
				.. ":"
				.. mare.crypto.base64url_encode(implementation.identity)
				.. ":"
				.. mare.crypto.base64url_encode(ref.handle)
			result.backend = name
			return result
		end
		function service.save(_, _, owner, content, opts)
			return save("save", owner, content, opts)
		end
		function service.save_bytes(_, _, owner, content, opts)
			return save("save_bytes", owner, content, opts)
		end
		-- a raw mare.spill handle (what a producer gets from mare.spill.save / save_bytes): the default
		-- spill store reads it and enforces its session owner
		local function spilled(handle)
			return type(handle) == "string" and handle:sub(1, #PREFIX) ~= PREFIX
		end
		function service.read(_, _, owner, handle, opts)
			if spilled(handle) then
				return mare.spill.read(owner, handle, strip_backend(opts))
			end
			local name, raw = unpack_handle(handle)
			return backend(name).read(owner, raw, strip_backend(opts) or {})
		end
		function service.read_bytes(_, _, owner, handle, opts)
			if spilled(handle) then
				return mare.spill.read_bytes(owner, handle, strip_backend(opts))
			end
			local name, raw = unpack_handle(handle)
			return backend(name).read_bytes(owner, raw, strip_backend(opts) or {})
		end
		function service.remove(_, _, owner, handle)
			local name, raw = unpack_handle(handle)
			return backend(name).remove(owner, raw)
		end
		-- a mare.Service (SPEC 3.2, CK-3): `caller` in a method is the calling plugin's ctx
		require("mare_lib").service(ctx, "output", service)
	end,
}
