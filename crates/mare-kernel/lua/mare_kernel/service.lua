-- mare.Service (batch-10 §1.2, §2.2; SPEC 3.2 "服务", CK-1 M1/M2): the base class of every mare
-- service. It is a cordis.Service, so the instance it publishes is traceable: whoever reads it
-- (`ctx.<name>`, `ctx:get`, an `inject` callback, the RPC bridge) gets Cordis' tracking proxy and
-- `self.ctx` inside a method is the caller's ctx. The contract is enforced without an outer proxy:
--
--   * admission: before publishing, the contract is selected and checked (`prims.contracts.admit`;
--     a missing required method, an undeclared function, no contract, a bad `authorizes` raise, so
--     the plugin's fiber is FAILED);
--   * guards: every method the contract declares is replaced on the instance by a wrapper that runs
--     the method's guard (peer authorization, typed argument / result checks, error values) around
--     the implementation; the wrapper switches the owner (attribution, not rights) to the provider's
--     fiber, so events emitted inside a method are the provider's (M2); the grant and the tool
--     context stay the caller's;
--   * export: in an effect of the provider's fiber, the admitted value is registered for JSON callers
--     and the catalog, and withdrawn with the fiber.
--
-- `prims` is the boot fragment's capability table (types/mare/host/*.lua): `contracts` (mare-api) and
-- `owner` (mare-fix). boot.lua builds the class once: `require("mare_kernel.service")(prims)`.
return function(prims)
	local cordis = require("cordis")

	local Service = cordis.class("mare.Service", cordis.Service)
	prims.contracts.base(Service)

	-- the wrapper of one declared method: session barrier, guard, owner switch, implementation,
	-- result. A poisoned session refuses the method before anything runs (prims.barrier, the check
	-- the kernel's proxies run: agent / session / tools, diagnostics allowed)
	local function guarded(guard, owner, impl, method, name)
		if guard == nil and owner == nil then
			-- a name-only contract's method: the barrier, then the implementation as it is (its
			-- results and errors unchanged)
			return function(svc, ...)
				prims.barrier(name, method)
				return impl(svc, ...)
			end
		end
		guard = guard or {}
		return function(svc, ...)
			prims.barrier(name, method)
			if guard.enter then
				local err = guard.enter(...)
				if err ~= nil then
					error(err, 2)
				end
			end
			local results
			if owner ~= nil then
				-- caught inside the owner switch: a raised value (a coded table) crossing the Rust
				-- call would arrive as its string
				local ok, inner = pcall(prims.owner.enter, owner, function(...)
					return table.pack(pcall(impl, ...))
				end, svc, ...)
				results = ok and inner or table.pack(false, inner)
			else
				results = table.pack(pcall(impl, svc, ...))
			end
			if not results[1] then
				error(guard.fail and guard.fail(results[2]) or results[2], 2)
			end
			if not guard.typed then
				return table.unpack(results, 2, results.n)
			end
			local value, failure = guard.leave(table.pack(table.unpack(results, 2, results.n)))
			if failure ~= nil then
				error(failure, 2)
			end
			return value
		end,
			method
	end

	--- `name`: the service name its contract declares (default: the class's static `provide`);
	--- `options`: what a provide takes (`replace`, …), handed to admission.
	function Service:constructor(ctx, name, options)
		name = name or self.provide
		assert(type(name) == "string", "mare.Service needs the service name")
		local handle = prims.contracts.admit(name, self, options)
		local owner = prims.owner.current()
		-- a name-only contract's methods get the session barrier only: no typed guard and no owner
		-- switch (they run in their caller's context, as they did before they were wrapped)
		local switch = prims.contracts.full(handle) and owner or nil
		for _, method in ipairs(prims.contracts.methods(handle)) do
			local impl = self[method]
			if type(impl) == "function" then
				rawset(
					self,
					method,
					(guarded(prims.contracts.method_guard(handle, method), switch, impl, method, name))
				)
			end
		end
		Service.super.constructor(self, ctx, name)
		ctx:effect(function()
			local seq = prims.contracts.export(handle, self)
			return function()
				prims.contracts.withdraw(owner, seq)
			end
		end, "mare.Service export " .. name)
	end

	return Service
end
