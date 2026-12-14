-- What the service guards share (service.lua for mare.Service, rpc.lua): coded error values and
-- the caller's fiber, to refuse a call made through a context that has gone away.
local cordis = require("cordis")

local M = {}

-- Service instances that have passed contract admission, with the name they were admitted under;
-- weak keys (do not extend their lifetime).
M.admitted = setmetatable({}, { __mode = "k" })

-- Per-coroutine active caller ctx while invoking a host-provided method (weak keys by thread).
local active_ctxs = setmetatable({}, { __mode = "k" })

function M.active_ctx()
	local th = coroutine.running()
	return th and active_ctxs[th] or nil
end

function M.set_active_ctx(ctx)
	local th = coroutine.running()
	if not th then
		return nil
	end
	local prev = active_ctxs[th]
	active_ctxs[th] = ctx
	return prev
end

local UNLOADING, DISPOSED = cordis.FiberState.UNLOADING, cordis.FiberState.DISPOSED

---The caller's fiber and cordis ctx, when the caller is a cordis ctx.
function M.caller_fiber(caller)
	if type(caller) ~= "table" or not cordis.Context.is(caller) then
		return nil
	end
	return caller.fiber, caller
end

---Resolve `(conn_id, owner_id)` walking `M.fibers_up(fiber)` nearest-first.
function M.resolve_caller(fiber, rpc_ids)
	local conn_id, owner_id
	for f in M.fibers_up(fiber) do
		if not conn_id and rpc_ids then
			conn_id = rpc_ids[f]
		end
		if not owner_id then
			owner_id = conn_id or M.owners[f]
		end
		if conn_id and owner_id then
			break
		end
	end
	return conn_id, owner_id
end

---Enter `owner_id` (no-op when nil) while invoking `fn`, propagating Lua errors cleanly.
function M.as_owner(prims, owner_id, fn)
	if not owner_id then
		return fn()
	end
	local results = prims.owner.enter(owner_id, function()
		return table.pack(pcall(fn))
	end)
	if not results[1] then
		error(results[2], 0)
	end
	return table.unpack(results, 2, results.n)
end

---The fibers from `fiber` up, nearest first, as an iterator. The walk ends at `stop` (exclusive) and
---at the root: a fiber without a runtime, or one whose parent context's fiber is itself (cordis'
---root, fiber.lua `Fiber.__get.name`).
function M.fibers_up(fiber, stop)
	return function()
		local current = fiber
		if not current or current == stop or not current.runtime then
			return nil
		end
		local parent = current.parent and current.parent.fiber
		fiber = not rawequal(parent, current) and parent or nil
		return current
	end
end

---The name of the plugin a fiber belongs to: the nearest fiber up to `stop` (exclusive) whose
---runtime is named (a row, a host plugin, an rpc connection); an anonymous fiber (an inject
---follower, a with_service scope, a child service) is its plugin's.
function M.plugin_of(fiber, stop)
	for f in M.fibers_up(fiber, stop) do
		local rt = f.runtime
		local name = rt.name or (type(rt.callback) == "table" and rawget(rt.callback, "name"))
		if type(name) == "string" then
			return name
		end
	end
	return nil
end

---The owner record of each plugin row's fiber, from the row's `prims.owner.open` (before its
---apply runs) to its close; weak, a disposed fiber drops out. A caller's owner is the first fiber
---up its chain (fibers_up) that has one: a child service or follower is its row's.
M.owners = setmetatable({}, { __mode = "k" })

local ENTRY_KEY = require("cordis.symbols").symbolFor("cordis.entry")
local proto = require("cordis.proto")

local function registrant_label(ctx)
	local fiber_name = ctx and ctx.fiber and ctx.fiber.name or "root"
	local entry = ctx and ctx[ENTRY_KEY]
	local opts = entry and entry.options
	local name = (opts and (opts.id or opts.name)) or fiber_name
	local path = opts and opts.path
	local origin = opts and opts.origin
	if path then
		return string.format("%s (%s)", name, path)
	elseif origin and origin ~= "" then
		return string.format("%s (<%s>)", name, origin)
	end
	return string.format("<%s>", name)
end

local function already_provided_error(ctx, name, existing, level)
	error(
		M.coded(
			"already_provided",
			("service `%s` is already provided by %s (attempted by %s)"):format(
				name,
				registrant_label(existing.ctx),
				registrant_label(ctx)
			)
		),
		level
	)
end

---One slot per service: a name already provided in `ctx` is refused with a code, never
---with cordis's message text (mare.Service's constructor).
function M.refuse_taken(ctx, name, level)
	local existing = ctx.reflect:getImpl(name, false)
	if existing then
		already_provided_error(ctx, name, existing, level + 1)
	end
end

---Enforce `mare.Service` admission for declared services and single-slot conflict messages
---naming both registrants on `internal/provide`. Same-fiber `ReflectService:set` passes through.
function M.check_internal_provide(providing_ctx, name, value, contracts)
	if type(name) ~= "string" then
		return
	end
	-- a provide through a traced ctx hands over a traced proxy of the instance mare.Service
	-- admitted (an inline `Class.new(ctx)` in an apply): the admitted mark is on its target
	local raw = value
	while proto.isProxy(raw) do
		raw = proto.proxyTarget(raw)
	end
	-- admitted for this name: an admitted instance raw-provided under another declared name is not
	if M.admitted[raw] ~= name and contracts.declared(name) then
		error(
			M.coded(
				"invalid_arguments",
				("service `%s` is declared: provide it through mare.Service (mare_lib.service)"):format(name)
			),
			0
		)
	end
	local existing = providing_ctx and providing_ctx.reflect and providing_ctx.reflect:getImpl(name, false)
	if existing and existing.ctx.fiber ~= providing_ctx.fiber then
		already_provided_error(providing_ctx, name, existing, 0)
	end
end

---The effect metas (`ctx:effect` disposer's `[cordis.Context.effect]`) of the kernel's own
---bookkeeping inside a plugin's fiber (component.lua's owner effect); weak. The stall report
---(boot.lua `booted.stalled`) leaves them out: they are not what the plugin waits for.
M.kernel_effects = setmetatable({}, { __mode = "k" })

---Whether a fiber has gone (or is going) away.
function M.inactive(fiber)
	return fiber.uid == nil or fiber.state == UNLOADING or fiber.state == DISPOSED
end

---Whether a fiber has completely finished disposal (after UNLOADING effects ran).
function M.disposed(fiber)
	return fiber.state == DISPOSED or (fiber.uid == nil and fiber.state ~= UNLOADING)
end

---Return a Future that resolves once `fiber` reaches `DISPOSED` (or `nil` if already `DISPOSED`).
---Assumes disposal of `fiber` has already been initiated (e.g. a repeat `fiber:dispose()` returned `nil`).
function M.wait_disposed(host, fiber)
	if not fiber or fiber.state == DISPOSED then
		return nil
	end
	local f, resolve, reject = cordis.Future.withResolvers(host)
	local function step()
		if fiber.state == DISPOSED then
			resolve(nil)
			return
		end
		local inertia = fiber.inertia
		if inertia then
			inertia:next(step, function(err)
				if rawequal(fiber.inertia, inertia) then
					reject(err)
				else
					step()
				end
			end)
		else
			cordis.Future.resolve(host, nil):next(step, reject)
		end
	end
	step()
	return f
end

---Dispose `fiber` and return a Future that waits for `DISPOSED` (or `nil` if already `DISPOSED`),
---even when another caller already initiated disposal so repeat `fiber:dispose()` returns `nil`.
function M.dispose_settled(host, fiber)
	if not fiber then
		return nil
	end
	local done = fiber:dispose()
	if done then
		return done
	end
	---Forward Cordis logger errors outside fiber apply failures into `prims.handler_failed` (and
	---optionally `mare.log`), shared between `boot.lua` and `test_host.lua`.
	function M.attach_error_exporter(root, prims, log_to_mare)
		local function applyError(err)
			for _, rt in ipairs(root.registry:values()) do
				for _, fiber in ipairs(rt.fibers:values()) do
					if fiber.error ~= nil and rawequal(fiber.error, err) then
						return true
					end
				end
			end
			return false
		end
		root.logger:exporter({
			levels = { default = cordis.LoggerLevel.WARN },
			export = function(message)
				local text = cordis.Logger.format({}, message)
				if log_to_mare and mare and mare.log then
					pcall(mare.log, message.type == "error" and "error" or "warn", "[" .. message.name .. "] " .. text)
				end
				if message.type == "error" and prims.handler_failed then
					local err = message.args and message.args[1]
					if not applyError(err) then
						pcall(prims.handler_failed, message.name, "callback", text)
					end
				end
			end,
		})
	end

	---Mount `prims.contracts.host_only_services()` (such as `workspace`) as `mare.Service` fibers
	---on `root` if not already provided, and await all mounted fibers.
	function M.mount_host_services(root, prims, Service, fibers)
		fibers = fibers or {}
		if not (prims.contracts and prims.contracts.host_only_services) then
			return fibers
		end
		for _, svc_name in ipairs(prims.contracts.host_only_services()) do
			if not fibers[svc_name] and root.reflect:getImpl(svc_name, false) == nil then
				local HostSvc = cordis.class("HostService_" .. svc_name, Service)
				function HostSvc:constructor(ctx)
					local owner = prims.owner.open(svc_name, "root")
					ctx:effect(function()
						return function()
							prims.owner.close(owner)
						end
					end, "owner")
					prims.owner.enter(owner, HostSvc.super.constructor, self, ctx, svc_name)
				end
				fibers[svc_name] = root:use(HostSvc)
			end
		end
		for _, fiber in pairs(fibers) do
			cordis.await(fiber)
		end
		return fibers
	end

	return M.wait_disposed(host, fiber)
end

---Format a cordis/Lua error value into a message string.
function M.error_message(err)
	return tostring(type(err) == "table" and err.message or err)
end

---Visit every fiber currently in `root`'s registry (`root` is any cordis Context).
function M.each_fiber(root, fn)
	root.registry:forEach(function(rt)
		for _, fiber in ipairs(rt.fibers:values()) do
			fn(fiber)
		end
	end)
end

-- Per-root parent -> { [childFiber] = true } index maintained via `internal/plugin`, so
-- `loadingChildren`, `settle`, and `dump` walk only a fiber's subtree instead of scanning the
-- entire registry (O(subtree) instead of O(N^2)).
local child_indices = setmetatable({}, { __mode = "k" })

---Return (installing once per root context) the parent->children fiber index for `rootCtx`.
function M.child_index(rootCtx)
	local root = rootCtx[cordis.Context.root] or rootCtx
	local idx = child_indices[root]
	if idx then
		return idx
	end
	idx = setmetatable({}, { __mode = "k" })
	child_indices[root] = idx
	local function track(fiber)
		local parent = fiber.parent and fiber.parent.fiber
		if not parent or rawequal(parent, fiber) then
			return
		end
		if fiber.uid ~= nil then
			local bucket = idx[parent]
			if not bucket then
				bucket = setmetatable({}, { __mode = "k" })
				idx[parent] = bucket
			end
			bucket[fiber] = true
		else
			local bucket = idx[parent]
			if bucket then
				bucket[fiber] = nil
				if next(bucket) == nil then
					idx[parent] = nil
				end
			end
		end
	end
	M.each_fiber(root, track)
	root:on("internal/plugin", track, { global = true })
	return idx
end

---Visit every active descendant fiber of `parentFiber` (excluding `parentFiber` itself)
---in deterministic ascending `uid` order.
function M.each_descendant(rootCtx, parentFiber, fn)
	local idx = M.child_index(rootCtx)
	local direct = idx[parentFiber]
	if not direct then
		return
	end
	local stack = {}
	local top = 0
	for child in pairs(direct) do
		top = top + 1
		stack[top] = child
	end
	local out = {}
	local n = 0
	while top > 0 do
		local cur = stack[top]
		stack[top] = nil
		top = top - 1
		n = n + 1
		out[n] = cur
		local kids = idx[cur]
		if kids then
			for child in pairs(kids) do
				top = top + 1
				stack[top] = child
			end
		end
	end
	if n > 1 then
		table.sort(out, function(a, b)
			return (a.uid or 0) < (b.uid or 0)
		end)
	end
	for i = 1, n do
		fn(out[i])
	end
end

---Whether `fiber` is a child component (`ctx:plugin(Service)` or named component) rather than an
---anonymous `ctx:inject` follower.
function M.is_child_component(fiber)
	local rt = fiber.runtime
	return rt ~= nil and (rt.name ~= nil or cordis.class.is(rt.callback) or fiber.provisions:size() > 0)
end

---Forward Cordis logger errors outside fiber apply failures into `prims.handler_failed` (and
---optionally `mare.log`), shared between `boot.lua` and `test_host.lua`.
function M.attach_error_exporter(root, prims, log_to_mare)
	local function applyError(err)
		for _, rt in ipairs(root.registry:values()) do
			for _, fiber in ipairs(rt.fibers:values()) do
				if fiber.error ~= nil and rawequal(fiber.error, err) then
					return true
				end
			end
		end
		return false
	end
	root.logger:exporter({
		levels = { default = cordis.LoggerLevel.WARN },
		export = function(message)
			local text = cordis.Logger.format({}, message)
			if log_to_mare and mare and mare.log then
				pcall(mare.log, message.type == "error" and "error" or "warn", "[" .. message.name .. "] " .. text)
			end
			if message.type == "error" and prims.handler_failed then
				local err = message.args and message.args[1]
				if not applyError(err) then
					pcall(prims.handler_failed, message.name, "callback", text)
				end
			end
		end,
	})
end

---Mount `prims.contracts.host_only_services()` (such as `workspace`) as `mare.Service` fibers
---on `root` if not already provided, and await all mounted fibers.
function M.mount_host_services(root, prims, Service, fibers)
	fibers = fibers or {}
	if not (prims.contracts and prims.contracts.host_only_services) then
		return fibers
	end
	for _, svc_name in ipairs(prims.contracts.host_only_services()) do
		if not fibers[svc_name] and root.reflect:getImpl(svc_name, false) == nil then
			local HostSvc = cordis.class("HostService_" .. svc_name, Service)
			function HostSvc:constructor(ctx)
				local owner = prims.owner.open(svc_name, "root")
				ctx:effect(function()
					return function()
						prims.owner.close(owner)
					end
				end, "owner")
				prims.owner.enter(owner, HostSvc.super.constructor, self, ctx, svc_name)
			end
			fibers[svc_name] = root:use(HostSvc)
		end
	end
	for _, fiber in pairs(fibers) do
		cordis.await(fiber)
	end
	return fibers
end

---Install `ctx:on_ready(fn)` on `root.events` and mix it into `root` contexts.
---`is_ready_fn()` returns whether `app/ready` has already completed for this tree.
function M.install_on_ready(root, cordis_mod, is_ready_fn)
	local proto = require("cordis.proto")
	local symbols = require("cordis.symbols")
	local future = require("cordis.future")
	local events_svc = root.events
	while proto.isProxy(events_svc) do
		events_svc = proto.proxyTarget(events_svc)
	end
	local FS_UNLOADING = cordis_mod.FiberState.UNLOADING
	local pending = {}
	local function run_on_ready(caller_ctx, scope, fn)
		local bound = caller_ctx.reflect:bind(fn)
		local ok, err = pcall(future.runSync, caller_ctx.host, scope, bound)
		if not ok then
			caller_ctx.logger:error(err)
		end
	end
	proto.defineOwn(events_svc, "on_ready", function(ev_self, fn)
		if not proto.callable(fn) or symbols.isSymbol(fn) then
			error(M.coded("invalid_arguments", "ctx:on_ready: callback must be callable"), 0)
		end
		local caller_ctx = ev_self.ctx
		if type(caller_ctx) ~= "table" or not caller_ctx.fiber then
			error(M.coded("invalid_arguments", "ctx:on_ready: missing caller context"), 0)
		end
		local fiber = caller_ctx.fiber
		fiber:assertActive()
		if fiber.state == FS_UNLOADING then
			error(require("cordis.error").CordisError.new("INACTIVE_EFFECT"), 0)
		end
		local scope = future.capture(caller_ctx.host)
		if is_ready_fn() then
			run_on_ready(caller_ctx, scope, fn)
			return function() end
		end
		local entry = { ctx = caller_ctx, scope = scope, fn = fn, pending = true }
		pending[#pending + 1] = entry
		entry.cancel_once = ev_self:once("app/ready", function()
			if not entry.pending then
				return
			end
			entry.pending = false
			return fn()
		end)
		return function()
			entry.pending = false
			if entry.cancel_once then
				entry.cancel_once()
			end
		end
	end)
	root:mixin("events", { "on_ready" })
	return function()
		while #pending > 0 do
			local batch = pending
			pending = {}
			for _, entry in ipairs(batch) do
				if entry.pending then
					entry.pending = false
					if entry.cancel_once then
						entry.cancel_once()
					end
					if not M.inactive(entry.ctx.fiber) then
						run_on_ready(entry.ctx, entry.scope, entry.fn)
					end
				end
			end
		end
	end
end

return M
