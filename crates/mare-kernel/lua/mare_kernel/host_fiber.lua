-- The host's own fiber (CK-3 steps 3 and 4): the native successor of the old root Ctx
-- (mare_kernel::root_ctx). The Rust host's listeners are native registrations on it — or on an RPC
-- connection's fiber — so they run in the context they registered in (cordis-lua X1) and as their
-- owner, whoever emits, and they go with their fiber (the host's closes with the tree).
--
--   host.owner()                             the host's owner record (`<root>`)
--   host.ctx()                               the host fiber's cordis ctx
--   host.on(ctx, owner, event, fn, opts)    -> release (a plain function): `ctx:on`, opts =
--       { prepend? } (ahead of the listeners registered before; §14, no numeric order)
--   host.voter(ctx, owner, point, fn, opts) -> release: `policy:voter` read through `ctx`, opts =
--       { prepend?, timeout_ms? } (`timeout_ms`: the answer time, 0 = none, nil = the default)
--   Explicit, as the native API is: an event listener is never turned into a voter by its name.
--   host.compat()                            the old-style ctx over the host fiber: the caller of a
--       plain-table (legacy) service. Step 7 deletes it with legacy.
return function(root, prims, legacy, bus)
	local host = {}
	local owner, ctx, compat, fiber

	function host.owner()
		if not owner then
			owner = prims.owner.open("<root>", "root")
		end
		return owner
	end

	function host.ctx()
		if not ctx then
			-- the fiber's ctx exists from its construction (its apply runs a job later)
			local o = host.owner()
			fiber = prims.owner.enter(o, function()
				return root:plugin({ name = "<root>", apply = function() end })
			end)
			ctx = fiber.ctx
			-- the owner record goes with the fiber (disposed last: its first effect), as the policy
			-- fiber's does
			ctx:effect(function()
				return function()
					prims.owner.close(o)
				end
			end, "owner")
		end
		return ctx
	end

	-- the effect's disposer is a callable table; Rust keeps a function
	local function plain(release)
		return function()
			release()
		end
	end

	function host.on(on, as, event, fn, opts)
		opts = opts or {}
		return plain(prims.owner.enter(as, function()
			return on:on(event, fn, { prepend = opts.prepend == true })
		end))
	end

	-- policy:voter's release is already a plain function
	function host.voter(on, as, point, fn, opts)
		opts = opts or {}
		return prims.owner.enter(as, function()
			local policy = on:get("policy")
			if not policy then
				error(("the policy service is not running: no voter for `%s`"):format(point), 0)
			end
			-- the registrant's scope, captured before the service's own owner switch: the voter
			-- runs as its registrant (what it emits is attributed to `as`, not to `policy`)
			local scope = root.host.capture and root.host.capture() or nil
			local run = scope and function(...)
				return scope.run(fn, ...)
			end or fn
			return policy:voter(point, run, { prepend = opts.prepend == true, timeout_ms = opts.timeout_ms })
		end)
	end

	-- whether `f` is the host's fiber (the policy service's host segment: bus.is_host_fiber)
	function host.is(f)
		return f ~= nil and f == fiber
	end
	if bus then
		bus.is_host_fiber = host.is
	end

	function host.compat()
		if not compat then
			compat = legacy.compat(host.ctx(), { name = "<root>" }, host.owner(), {})
		end
		return compat
	end

	return host
end
