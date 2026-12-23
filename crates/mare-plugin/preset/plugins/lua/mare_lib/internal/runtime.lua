-- mare_lib.internal.runtime: internal part of mare_lib, not public API; require("mare_lib") instead.
-- Runtime: services, followers, callables and owner registries, ordering, pagination,
-- render-result normalization, lazy loading, yielding, guards and mutexes. Called once per
-- mare_lib load with its table `M`; installs these fields there.
return function(M)
	--- Publish `impl` as the mare.Service `name`: `impl` is a table of methods
	--- written `function(impl, caller, ...)`; the service's methods call them with the caller's ctx
	--- (`self.ctx`, the traced caller) as `caller`, so a registration a method makes with
	--- `caller:effect(...)` is an effect of the caller's fiber. The published value is a traceable
	--- mare.Service instance; `impl` keeps working for the
	--- plugin's own calls. Every method must be on `impl` when this runs. Returns the instance.
	---@param ctx table the plugin's ctx (the legacy layer's or a cordis ctx)
	---@param name string
	---@param impl table
	---@return table
	function M.service(ctx, name, impl)
		local cordis = require("cordis")
		local Class = cordis.class(name, mare.Service)
		function Class:constructor(owner)
			Class.super.constructor(self, owner, name)
		end
		-- the class's own constructor, taken before the methods are copied on: a service method may be
		-- called `new` (session.new) and then shadows `Class.new` (cordis itself
		-- constructs components through class.construct)
		local construct = Class.new
		for k, v in pairs(impl) do
			if type(v) == "function" then
				Class[k] = function(self, ...)
					return v(impl, self.ctx, ...)
				end
			else
				Class[k] = v
			end
		end
		local svc = construct(ctx)
		-- One method table, as when the published table was the implementation: a method replaced on
		-- the published service (`svc.record = fn`, a test seam or a wrapping plugin) is also what the
		-- provider's own calls (`impl.record(impl, caller, ...)`) run. Until then they run the original,
		-- unguarded, as before.
		for k, v in pairs(impl) do
			if type(v) == "function" then
				local published = svc[k]
				impl[k] = function(self, caller, ...)
					local current = svc[k]
					if current ~= nil and current ~= published then
						return current(svc, ...)
					end
					return v(self, caller, ...)
				end
			end
		end
		return svc
	end

	--- The plugin a caller ctx belongs to: its fiber name, else nil (init.lua, the host).
	---@param caller table|nil
	---@return string|nil
	function M.caller_name(caller)
		if caller == nil then
			return nil
		end
		local ok, n = pcall(function()
			return caller.fiber.name
		end)
		return ok and type(n) == "string" and n or nil
	end

	--- The RPC connection id if `caller` (or an ancestor fiber) belongs to an active RPC connection.
	---@param caller any
	---@return any|nil
	function M.rpc_caller_id(caller)
		if type(caller) ~= "table" then
			return nil
		end
		local ok, id = pcall(function()
			local rpc = caller:get("rpc")
			if not rpc or not rpc.ids then
				return nil
			end
			local f = caller.fiber
			while f do
				local conn_id = rpc.ids[f]
				if conn_id ~= nil then
					return conn_id
				end
				local parent = f.parent and f.parent.fiber
				if parent == f then
					break
				end
				f = parent
			end
			return nil
		end)
		return ok and id or nil
	end

	--- Follow the optional service `name`: set up in `apply`,
	--- returns a getter for the service while it is up, nil otherwise. The getter reads the active
	--- provider on each call (`ctx:get(name)`: strict, only while the provider's fiber is ACTIVE), as
	--- cordis reads an optional service at the point of use (upstream reflect.ts `get`, the loader's
	--- config/tree.ts). So a read in `apply` already sees a provider that is up, where an inject
	--- follower would start one job hop later; and a service that goes or is replaced is seen at once.
	--- The getter returns nil once the plugin itself is unloaded. The plugin does not depend on the
	--- service. For reads made on each call; a registration into an optional service goes in its own
	--- `ctx:inject({ name }, fn)` follower instead (what it registers then goes with the service).
	---@param ctx table the plugin's ctx (in `apply`)
	---@param name string
	---@return fun(): table|nil
	function M.follow(ctx, name)
		local gone = false
		ctx:effect(function()
			return function()
				gone = true
			end
		end, "follow " .. name)
		return function()
			if gone then
				return nil
			end
			return ctx:get(name)
		end
	end

	--- Follow several optional services at once (sharing a single teardown effect): returns a table
	--- whose field `<name>` reads the active service, nil while it is not up or after unload. Set up
	--- once in `apply`; reads on each call (`svc.session`, not a cached local), also inside `apply`.
	---@param ctx table the plugin's ctx (in `apply`)
	---@param names string[]
	---@return table<string, table|nil>
	function M.followers(ctx, names)
		local allowed = {}
		for i = 1, #names do
			allowed[names[i]] = true
		end
		local gone = false
		ctx:effect(function()
			return function()
				gone = true
			end
		end, "followers")
		return setmetatable({}, {
			__index = function(_, name)
				if gone or not allowed[name] then
					return nil
				end
				return ctx:get(name)
			end,
			__newindex = function()
				error("followed services are read-only", 2)
			end,
		})
	end

	local function try_cordis()
		return require("cordis")
	end

	--- Whether `v` can be called: a function, or a callable table. A service's method read through
	--- the tracking proxy of a cordis Service is a callable table, not a function, so
	--- an optional-method check on a service uses this instead of `type(v) == "function"`.
	---@param v any
	---@return boolean
	function M.callable(v)
		if type(v) == "function" then
			return true
		end
		if type(v) ~= "table" then
			return false
		end
		local ok, cordis = pcall(try_cordis)
		if ok and type(cordis) == "table" and cordis.proto then
			return cordis.proto.callable(v)
		end
		local mt = getmetatable(v)
		return type(mt) == "table" and mt.__call ~= nil
	end

	--- A stable identity for the plugin a caller ctx belongs to, for per-owner bookkeeping (e.g.
	--- sandbox cells, presentation documents): its fiber's `uid` (unique while the fiber lives),
	--- else nil (init.lua, the host).
	---@param caller table|userdata|nil
	---@return integer|nil
	function M.caller_id(caller)
		if caller == nil then
			return nil
		end
		local ok, id = pcall(function()
			return caller.fiber.uid
		end)
		return ok and type(id) == "number" and id or nil
	end

	--- Tie `cleanup` to the caller's fiber: a mare.Service method passes the caller's
	--- cordis ctx (`self.ctx`). Returns the disposer to call for an early withdrawal (it ends the effect
	--- too). Without a caller (a JSON caller through the bridge) `cleanup` is returned as it is.
	---@param caller table|nil
	---@param cleanup fun(): any
	---@param label? string
	---@return fun(): any
	function M.owned(caller, cleanup, label)
		if type(caller) == "table" and caller.effect then
			local dispose = caller:effect(function()
				return cleanup
			end, label)
			return function()
				return dispose()
			end
		end
		return cleanup
	end

	--- Manage per-caller owner buckets tied to both the caller's fiber (`caller:effect`) and the
	--- providing service's own lifetime (`ctx:effect`), used by stateful services like `proc` and `terminal`.
	---@param ctx table
	---@param close_fn fun(bucket: any)
	---@param label string
	---@return table
	function M.owner_registry(ctx, close_fn, label)
		local owners = {}
		local function close_owner(owner_id)
			local bucket = owners[owner_id]
			if not bucket then
				return
			end
			owners[owner_id] = nil
			close_fn(bucket)
		end
		local function close_all()
			local ids = {}
			for id in pairs(owners) do
				ids[#ids + 1] = id
			end
			for _, id in ipairs(ids) do
				close_owner(id)
			end
		end
		ctx:effect(function()
			return close_all
		end, label .. " service")
		return {
			get = function(caller, create_fn)
				local id = M.caller_id(caller)
				assert(type(id) == "number", label .. " handle requires an owner context")
				local bucket = owners[id]
				if not bucket and create_fn then
					bucket = create_fn(id)
					owners[id] = bucket
					caller:effect(function()
						return function()
							close_owner(id)
						end
					end, label .. " owner")
				end
				return bucket, id
			end,
			close_all = close_all,
		}
	end

	--- An ordered, removable list (the ordered chains: ui:handler, llm:readiness): entries run in
	--- ascending `order`, equal orders in the order they were added. Traversals work on a snapshot,
	--- so an entry may add or remove entries while one runs.
	---   list.add(order, value) -> remove (idempotent)
	---   list.first(fn) -> the first truthy fn(value), or nil: stops there
	---   list.all(fn) -> whether any fn(value) was truthy: runs every entry
	function M.ordered()
		local entries, seq = {}, 0
		local list = {}
		function list.add(order, value)
			assert(type(order) == "number", "an ordered entry needs a numeric order")
			seq = seq + 1
			local entry = { order = order, seq = seq, value = value }
			entries[#entries + 1] = entry
			return function()
				local i = table.find(entries, entry)
				if i then
					table.remove(entries, i)
				end
			end
		end
		local function snapshot()
			local out = table.move(entries, 1, #entries, 1, {})
			table.sort(out, function(a, b)
				return a.order < b.order or (a.order == b.order and a.seq < b.seq)
			end)
			return out
		end
		function list.first(fn)
			for _, e in ipairs(snapshot()) do
				local r = fn(e.value)
				if r then
					return r
				end
			end
			return nil
		end
		function list.all(fn)
			local any = false
			for _, e in ipairs(snapshot()) do
				any = fn(e.value) and true or any
			end
			return any
		end
		return list
	end

	--- Slice `items` by `{ cursor?, limit? }` with strict positive-integer validation.
	function M.paginate(items, opts)
		opts = type(opts) == "table" and opts or {}
		local start_idx = 1
		if opts.cursor ~= nil then
			if type(opts.cursor) ~= "string" or not opts.cursor:match("^%d+$") then
				M.fail("invalid_arguments", "invalid cursor: " .. tostring(opts.cursor))
			end
			local parsed = tonumber(opts.cursor)
			if not parsed or parsed < 1 or parsed >= math.huge or math.floor(parsed) ~= parsed then
				M.fail("invalid_arguments", "invalid cursor: " .. tostring(opts.cursor))
			end
			start_idx = parsed
		end
		local limit = opts.limit
		if
			limit ~= nil and (type(limit) ~= "number" or limit < 1 or limit >= math.huge or math.floor(limit) ~= limit)
		then
			M.fail("invalid_arguments", "limit must be a positive integer")
		end
		local data = {}
		local end_idx = limit and math.min(#items, start_idx + limit - 1) or #items
		for i = start_idx, end_idx do
			data[#data + 1] = items[i]
		end
		local next_cursor = end_idx < #items and tostring(end_idx + 1) or nil
		return { data = mare.json.array(data), next_cursor = next_cursor }
	end

	local function strip_json_nulls(value, seen)
		local json_null = mare.json and mare.json.null
		if value == nil or (json_null ~= nil and value == json_null) then
			return nil
		end
		if type(value) ~= "table" then
			return value
		end
		seen = seen or {}
		if seen[value] then
			error("cyclic render node", 0)
		end
		seen[value] = true
		local out = {}
		local is_array = mare.json and mare.json.is_array and mare.json.is_array(value)
		for k, v in pairs(value) do
			if json_null == nil or v ~= json_null then
				local cleaned = strip_json_nulls(v, seen)
				if cleaned ~= nil then
					out[k] = cleaned
				end
			end
		end
		seen[value] = nil
		if is_array and mare.json and mare.json.array then
			return mare.json.array(out)
		end
		return out
	end

	--- Normalize a custom message or entry renderer result: unwrap `{node}` / treat `json.null` or `{}`
	--- as `nil`, recursively strip `json.null` optional fields, project secrets, optionally decode wire
	--- images via `node_from_wire`, and validate via `mare.ui.validate_node`.
	function M.normalize_render_result(res, opts)
		local json_null = mare.json and mare.json.null
		if res == nil or (json_null ~= nil and res == json_null) then
			return nil
		end
		if type(res) == "table" then
			if res.node ~= nil then
				if json_null ~= nil and res.node == json_null then
					return nil
				end
				res = res.node
			elseif next(res) == nil then
				return nil
			end
		end
		res = strip_json_nulls(res)
		if res == nil then
			return nil
		end
		if mare.projection and mare.projection.project then
			res = mare.projection.project(res, { preserve_invalid = true })
		end
		if opts and opts.wire and mare.ui and mare.ui.node_from_wire then
			res = mare.ui.node_from_wire(res)
		end
		if mare.ui and mare.ui.validate_node then
			local ok, info = mare.ui.validate_node(res)
			if not ok then
				error(type(info) == "string" and info or "invalid render node", 0)
			end
		end
		return res
	end

	function M.maybe_yield(i, stride)
		if i % (stride or 4096) == 0 and coroutine.isyieldable() then
			mare.task.yield()
		end
	end

	--- Memoize a zero-argument loader so a cold submodule or resource initializes once on first use.
	--- Failed loads are not cached.
	---@generic T
	---@param loader fun(): T
	---@return fun(): T
	function M.lazy(loader)
		local loaded = false
		local value
		return function()
			if not loaded then
				value = loader()
				loaded = true
			end
			return value
		end
	end

	--- Bind a cold submodule's methods on `target` to lazy stubs while preserving outer wrappers
	--- (such as `mare_lib.service` proxies or poison guards) installed afterward.
	--- On first use, `loader()` runs under `pcall`; if it fails (or omits a declared method/field),
	--- saved wrappers are restored and the error is re-raised (failed loads are not cached).
	--- Returns `ensure, proxy`: `ensure()` initializes once and returns `loader()`'s result;
	--- `proxy` forwards field reads to `ensure()[k]`.
	function M.lazy_group(target, methods, loader, opts)
		local fast_unloaded = opts and opts.fast_unloaded or nil
		local extra_target = opts and opts.extra_target or nil
		local extra_fields = opts and opts.extra_fields or nil
		local loaded = false
		local real, api

		local function restore(saved, saved_extra)
			for _, m in ipairs(methods) do
				target[m] = saved[m]
			end
			if saved_extra and extra_fields and extra_target then
				for _, f in ipairs(extra_fields) do
					extra_target[f] = saved_extra[f]
				end
			end
		end

		local function ensure()
			if not loaded then
				local saved = {}
				for _, m in ipairs(methods) do
					saved[m] = target[m]
				end
				local saved_extra
				if extra_target and extra_fields then
					saved_extra = {}
					for _, f in ipairs(extra_fields) do
						saved_extra[f] = extra_target[f]
					end
				end
				local ok, res = pcall(loader)
				if not ok then
					restore(saved, saved_extra)
					error(res, 0)
				end
				local captured = {}
				for _, m in ipairs(methods) do
					local fn = target[m]
					if fn == saved[m] or type(fn) ~= "function" then
						restore(saved, saved_extra)
						error("lazy_group loader did not define method `" .. tostring(m) .. "`", 0)
					end
					captured[m] = fn
					target[m] = saved[m]
				end
				if saved_extra and extra_fields and extra_target then
					for _, f in ipairs(extra_fields) do
						if extra_target[f] == saved_extra[f] then
							restore(saved, saved_extra)
							error("lazy_group loader did not define field `" .. tostring(f) .. "`", 0)
						end
					end
				end
				real = captured
				api = res
				loaded = true
			end
			return api
		end

		for _, m in ipairs(methods) do
			local fast = fast_unloaded and fast_unloaded[m] or nil
			target[m] = function(...)
				if fast and not loaded then
					return fast(...)
				end
				ensure()
				return real[m](...)
			end
		end

		if extra_target and extra_fields then
			for _, f in ipairs(extra_fields) do
				extra_target[f] = function(...)
					ensure()
					return extra_target[f](...)
				end
			end
		end

		local proxy = setmetatable({}, {
			__index = function(_, k)
				return ensure()[k]
			end,
		})
		return ensure, proxy
	end

	--- Round a numeric timestamp into integer Unix epoch milliseconds (`unit == "s"` converts seconds).
	---@param value any
	---@param unit? "ms"|"s"
	---@return integer|nil
	function M.to_epoch_ms(value, unit)
		if type(value) ~= "number" or value ~= value or value == math.huge or value == -math.huge then
			return nil
		end
		if unit == "s" then
			return math.floor(value * 1000 + 0.5)
		end
		return math.floor(value + 0.5)
	end

	--- Return a `<close>`-able guard that invokes `cleanup()` at most once when its scope exits,
	--- including on errors and `mare.task.select` coroutine aborts. Call `:disarm()` to cancel the
	--- cleanup or `:release()` to run it early.
	function M.guard(cleanup)
		assert(type(cleanup) == "function", "mare_lib.guard expects a cleanup function")
		local active = true
		local function run()
			if active then
				active = false
				cleanup()
			end
		end
		return setmetatable({
			disarm = function()
				active = false
			end,
			release = run,
		}, {
			__close = run,
		})
	end

	--- Coroutine-safe mutex backed by a 1-token `mare.task.channel()` whose lease is released via
	--- `<close>` so `mare.task.select` aborts never lose the lock token.
	function M.mutex()
		local tx, rx = mare.task.channel()
		tx:send(true)
		local m = {}
		function m:acquire()
			rx:recv()
			return M.guard(function()
				tx:send(true)
			end)
		end
		function m:with(fn, ...)
			local _lease <close> = self:acquire()
			return fn(...)
		end
		return m
	end
end
