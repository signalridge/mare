-- Host plugin `rpc` (batch-10 CK-E, SPEC 5.8.3 parts four and seven; review/ck/cke-rust-plan.md):
-- every RPC connection is a fiber, and a remote hook is an ordinary cordis listener on it whose body
-- is one reverse request. Closing the connection disposes the fiber, and with it every hook.
--
--   rpc:connect(id)                           the connection's fiber (`id` = the frontend's connection id)
--   rpc:disconnect(id)                        dispose it
--   rpc:hook(id, hook, event, mode, prepend)  -> dispose; a remote listener (`hook` = its id on the wire)
--   rpc:next(id, nextId)                      -> the inner value of a remote waterfall step (`hooks.next`)
--
-- Remote participants attach to asynchronous dispatch only (fidelity A3): `emit` is a one-way
-- notification (`hook.notify`, nothing awaited), `parallel` / `serial` a request (`hook.call`, its
-- answer is the listener's result), an asynchronous `waterfall` a request with a one-time `nextId`:
-- the remote answers `{ next = true }` (pass on), `{ value = v }` (short-circuit), or first sends
-- `hooks.next { nextId }` for the inner value and then answers `{ value = v }` (rewrite). A rewrite
-- point (`tool/rewrite`, the policy service's) has no inner value: `hooks.next` is refused there. A
-- continuation is invalidated by whatever revokes it (a withdrawn grant or publicity, an
-- unsubscribed hook, a withdrawn capabilities.hooks) and then refused, and an inner value is never
-- handed out once its connection may no longer receive the event. Which events allow which mode is
-- the protocol's table (`prims.rpc.remote_mode(event)`), one source for both faces.
local cordis = require("cordis")
local calls = require("mare_kernel.calls")

local RpcService = cordis.class("RpcService", cordis.Service)

function RpcService:constructor(ctx, config)
	cordis.Service.constructor(self, ctx, "rpc")
	self.prims = config.prims
	self.fibers = {}
	self.contexts = {}
	self.ids = setmetatable({}, { __mode = "k" }) -- [connection fiber] = connection id
	self.nexts = {} -- [connection id] = { [nextId] = slot }
	self.serial = 0
	-- a withdrawn grant or publicity takes back what the peer holds, not only what it is sent
	-- later: every pending continuation of an event no longer delivered to its connection is
	-- invalidated at once (a later `hooks.next` on it is refused, the inner chain never runs for
	-- it); one that is running is refused when it ends (RpcService:next)
	ctx:on("option/changed", function()
		self:invalidate()
	end)
end

---Invalidate pending continuation slots (`hooks.next`). With `why`: every slot of connection `id`
---(only hook `hook`'s when given), revoked by the caller (an unsubscribed hook, a withdrawn
---capabilities.hooks). Without: every slot whose event its connection may no longer receive.
function RpcService:invalidate(id, hook, why)
	local rpc = self.prims.rpc
	for conn, slots in pairs(self.nexts) do
		if id == nil or conn == id then
			for _, slot in pairs(slots) do
				if slot.event and not slot.revoked and (hook == nil or slot.hook == hook) then
					slot.revoked = why or rpc.revoked(conn, slot.event)
				end
			end
		end
	end
end

-- a coded error value ({ code, message }); it reads as "<code>: <message>" wherever it is shown
local function fail(code, message)
	error(calls.coded(code, message), 0)
end

-- `fn()` as the connection's owner. Caught inside the owner switch and raised again outside it: a
-- raised value (a coded table, e.g. the policy service's `denied`) crossing the Rust call would
-- arrive as its string, losing its code
local function as_owner(prims, id, fn)
	local results = prims.owner.enter(id, function()
		return table.pack(pcall(fn))
	end)
	if not results[1] then
		error(results[2], 0)
	end
	return table.unpack(results, 2, results.n)
end

function RpcService:connect(id)
	if self.fibers[id] then
		return self.fibers[id]
	end
	local this = self
	local fiber = self.ctx:plugin({ name = "rpc:" .. tostring(id), apply = function() end })
	-- the fiber's ctx exists from its construction (its apply runs a job later): what the
	-- connection registers right after connecting (initialize's subscriptions) has its fiber.
	-- Its cleanup is attached before anything is published, so a connection closed before the
	-- apply job ran leaves nothing behind either.
	fiber.ctx:effect(function()
		return function()
			this.contexts[id] = nil
			this.nexts[id] = nil
		end
	end, "rpc connection")
	self.contexts[id] = fiber.ctx
	self.nexts[id] = {}
	self.fibers[id] = fiber
	self.ids[fiber] = id
	return fiber
end

---The connection's cordis context (nil once closed): services called with it see the connection as
---the caller, and what they register goes with the connection's fiber.
function RpcService:context(id)
	return self.contexts[id]
end

function RpcService:disconnect(id)
	local fiber = self.fibers[id]
	self.fibers[id] = nil
	if fiber then
		return fiber:dispose()
	end
end

-- The event's arguments travel as the request's `args`, projected by prims.rpc.call_hook /
-- notify_hook as for every remote participant: runtime-only fields stay in the process, the rest
-- is strictly encodable (SPEC 5.8.1 "转换严格": a value that cannot be encoded fails the dispatch).

function RpcService:hook(id, hook, event, mode, prepend)
	local ctx = self.contexts[id]
	if not ctx then
		fail("inactive_ctx", "the connection is closed")
	end
	local allowed = self.prims.rpc.remote_mode(event)
	if allowed == nil then
		fail("invalid_arguments", ("`%s` does not allow remote participants"):format(event))
	end
	if allowed ~= mode then
		fail(
			"invalid_arguments",
			("`%s` is dispatched as `%s`; a remote hook cannot attach as `%s`"):format(event, allowed, tostring(mode))
		)
	end
	local rpc = self.prims.rpc
	local this = self
	local rewrite = false
	for _, p in ipairs(self.prims.policy and self.prims.policy.rewrite_points or {}) do
		rewrite = rewrite or p == event
	end
	local listener
	if mode == "emit" then
		listener = function(...)
			if not rpc.revoked(id, event) then
				rpc.notify_hook(id, { hook = hook, event = event, mode = "emit" }, ...)
			end
		end
	elseif mode == "parallel" or mode == "serial" then
		listener = function(...)
			-- a withdrawn grant: as if the hook were not there
			if rpc.revoked(id, event) then
				return nil
			end
			local reply = rpc.call_hook(id, { hook = hook, event = event, mode = mode }, ...)
			if type(reply) ~= "table" then
				fail("invalid_result", ("remote hook on `%s` answered no { value } envelope"):format(event))
			end
			return reply.value
		end
	elseif mode == "waterfall" then
		listener = function(...)
			local n = select("#", ...)
			local next = select(n, ...)
			if rpc.revoked(id, event) then
				return next()
			end
			local packed = table.pack(...)
			this.serial = this.serial + 1
			local next_id = ("%s:%d"):format(tostring(hook), this.serial)
			local slots = this.nexts[id]
			local slot = { event = event, hook = hook }
			if rewrite then
				slot.refuse = ("`%s` is a rewrite point: it does not support hooks.next (answer { next = true } or { value = call })"):format(
					event
				)
			else
				slot.next = next
			end
			slots[next_id] = slot
			local ok, reply = pcall(
				rpc.call_hook,
				id,
				{ hook = hook, event = event, mode = mode, nextId = next_id },
				table.unpack(packed, 1, n - 1)
			)
			slots[next_id] = nil
			if not ok then
				error(reply, 0)
			end
			if slot.revoked then
				fail("denied", slot.revoked)
			end
			if type(reply) == "table" and reply.next == true then
				-- pass on (or, after hooks.next, the inner value unchanged)
				if slot.used then
					return slot.value
				end
				return next()
			end
			if type(reply) == "table" and reply.value ~= nil then
				return reply.value
			end
			fail("invalid_result", ("remote hook on `%s` answered neither next nor value"):format(event))
		end
	else
		fail("invalid_arguments", ("unknown hook mode `%s`"):format(tostring(mode)))
	end
	-- a rewrite point (tool/rewrite) is the policy service's: the remote waterfall over the call is
	-- one of its rewriters — passing on keeps the arguments, an answered call's arguments replace them
	if rewrite then
		local policy = ctx:get("policy")
		if not policy then
			fail("unavailable", "the policy host plugin is not running")
		end
		return as_owner(self.prims, id, function()
			return policy:rewriter(event, function(call)
				local kept = {}
				local rewritten = listener(call, function()
					return kept
				end)
				if rewritten == kept or rewritten == nil then
					return nil
				end
				if type(rewritten) ~= "table" or type(rewritten.arguments) ~= "table" then
					fail("invalid_result", ("remote rewrite on `%s` answered no call with arguments"):format(event))
				end
				return rewritten.arguments
			end, { prepend = prepend == true })
		end)
	end
	local dispose = ctx:on(event, listener, prepend == true)
	-- an unsubscribed hook's pending continuations go with it
	return function(...)
		this:invalidate(id, hook, "the hook was unsubscribed")
		return dispose(...)
	end
end

---`services.register` on the tree: provide `impl` as service `name` from the connection's fiber, admitted
---under its contract like any provide (contracts host plugin), running as the connection's owner
---(`id` is the connection's owner id). Returns the disposer; the provision also goes with the connection.
function RpcService:provide(id, name, impl, options)
	local ctx = self.contexts[id]
	if not ctx then
		fail("inactive_ctx", "the connection is closed")
	end
	local prims, ids = self.prims, self.ids
	-- the caller a remote method answers for, as the owner id the RPC side resolves (caller id,
	-- its lifetime): the first fiber up the chain that is a connection (its id) or a plugin row (its
	-- owner, also while its apply runs); the host (the root) is no caller
	local function caller(svc)
		for f in calls.fibers_up(svc.ctx and svc.ctx.fiber) do
			local owner = ids[f] or calls.owners[f]
			if owner then
				return owner
			end
		end
		return nil
	end
	-- the client's service is a mare.Service (CK-3 kernel contracts item 6): native callers call it
	-- `svc:m(...)`, the caller being the traced `self.ctx`, as every native service; the methods
	-- are the RPC side's `(implementation, caller, ...)`
	local Remote = cordis.class("rpc " .. name, mare.Service)
	function Remote:constructor(c)
		for method, f in pairs(impl) do
			self[method] = function(svc, ...)
				return f(svc, caller(svc), ...)
			end
		end
		Remote.super.constructor(self, c, name, options)
	end
	-- a child fiber of the connection: unregistering disposes only it; a refused admission fails
	-- it, and the refusal is the provide's error
	return as_owner(prims, id, function()
		local fiber = ctx:plugin(Remote)
		-- a refused admission fails the fiber (and may raise out of the await): the failed child is
		-- disposed either way before the refusal is the provide's error, so a client retrying a
		-- refused registration leaves nothing behind
		local ok, raised = pcall(cordis.await, fiber)
		if not ok or fiber.state ~= cordis.FiberState.ACTIVE then
			local err = (not ok and raised) or fiber._error
			local done = fiber:dispose()
			if done then
				done:await()
			end
			error(err or ("service `" .. name .. "` did not start"), 0)
		end
		-- awaited: an unregister is done when the service is withdrawn (a register right after it
		-- must not still see this one)
		return function()
			local done = fiber:dispose()
			if done then
				done:await()
			end
		end
	end)
end

---A remote voter (`hooks.subscribe { mode = "policy" }`): registered with the policy service from the
---connection's context (it goes with the connection); its vote is the answer to one `hook.call`.
---A failed, timed-out or disconnected call is a deny, like any voter (the policy fold).
function RpcService:voter(id, hook, point, prepend)
	local ctx = self.contexts[id]
	if not ctx then
		fail("inactive_ctx", "the connection is closed")
	end
	-- a decision point the policy service lists, refused with a code (the contract guard's own
	-- refusal reaches here uncoded, through the trace)
	local points = self.prims.policy and self.prims.policy.points or {}
	local listed = false
	for _, p in ipairs(points) do
		listed = listed or p == point
	end
	if not listed then
		fail(
			"invalid_arguments",
			("`%s` is not a policy decision point (one of: %s)"):format(tostring(point), table.concat(points, ", "))
		)
	end
	local policy = ctx:get("policy")
	if not policy then
		fail("unavailable", "the policy host plugin is not running")
	end
	local rpc = self.prims.rpc
	local this = self
	return as_owner(self.prims, id, function()
		return policy:voter(point, function(...)
			local why = rpc.revoked(id, point)
			if why then
				return { decision = "deny", reason = "RPC host hook: " .. why }
			end
			this.serial = this.serial + 1
			local slot_id = ("%s:%d"):format(tostring(hook), this.serial)
			local slots = this.nexts[id]
			local slot = { event = point, hook = hook, refuse = "a voter does not support hooks.next" }
			slots[slot_id] = slot
			local _cleanup <close> = setmetatable({}, {
				__close = function()
					slots[slot_id] = nil
				end,
			})
			local ok, reply = pcall(rpc.call_hook, id, { hook = hook, event = point, mode = "policy" }, ...)
			slots[slot_id] = nil
			if not ok then
				error(reply, 0)
			end
			why = slot.revoked or rpc.revoked(id, point)
			if why then
				return { decision = "deny", reason = "RPC host hook: " .. why }
			end
			-- the answer is `{ value = vote }`; anything else is malformed (the fold denies)
			if type(reply) ~= "table" then
				fail("invalid_result", ("remote voter on `%s` answered no { value } envelope"):format(point))
			end
			return reply.value
		end, { prepend = prepend == true })
	end)
end

---`hooks.next { nextId }`: run the inner part of a remote waterfall step once; returns its value and
---the step's event (the caller projects the value for the wire as the event's arguments).
function RpcService:next(id, next_id)
	local slots = self.nexts[id]
	local slot = slots and slots[next_id]
	if slot and slot.refuse then
		fail("invalid_arguments", slot.refuse)
	end
	if not slot or slot.used then
		fail("invalid_arguments", "unknown, used or foreign nextId")
	end
	if slot.revoked then
		fail("denied", slot.revoked)
	end
	slot.used = true
	local value = slot.next()
	if cordis.future.isThenable(value) then
		value = cordis.await(value)
	end
	-- the step goes on with the inner value either way; the client gets it only if it may still
	-- receive the event (it may have been revoked while the chain ran)
	slot.value = value
	local why = slot.revoked or self.prims.rpc.revoked(id, slot.event)
	if why then
		fail("denied", why)
	end
	return value, slot.event
end

return RpcService
