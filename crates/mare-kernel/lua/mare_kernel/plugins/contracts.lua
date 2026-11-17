-- Host plugin `contracts` (batch-10 CK-2, ck2-interface.md §10; fidelity-decisions A1): a service is
-- admitted under its contract and provided as a guarded value, and what a caller registers through
-- a `registration = true` method is an effect on the caller's fiber.
--
--   contracts:provide(pctx, name, impl, opts) -> dispose   what the legacy `ctx:provide` calls
--
-- In one effect on the providing fiber: admission (Rust, `prims.contracts.admit`), the registry
-- entry JSON callers and `mare.contracts.*` read (`export`), and the cordis provision of the
-- guarded value. The guard wraps at provide time (A1): `inject`, `get` and property reads all reach
-- the same value, nothing hooks `internal/get`. Unloading the provider withdraws all three.
local cordis = require("cordis")
local symbols = require("cordis.symbols")

local UNLOADING, DISPOSED = 5, 4

local ContractsService = cordis.class("ContractsService", cordis.Service)

function ContractsService:constructor(ctx, config)
	cordis.Service.constructor(self, ctx, "contracts")
	self.prims = config.prims
	local contracts = self.prims.contracts
	-- public: were ctx:permitted / ctx:validate
	mare.contracts = { permitted = contracts.permitted, validate = contracts.validate }
end

local ERROR = {
	__tostring = function(e)
		return e.code .. ": " .. e.message
	end,
}

-- the caller's fiber, when the caller is a plugin context (legacy compat ctx or a cordis ctx)
local function caller_fiber(caller)
	if type(caller) ~= "table" then
		return nil
	end
	local ctx = rawget(caller, "cordis") or (cordis.Context.is(caller) and caller) or nil
	return ctx and ctx.fiber, ctx
end

local function inactive(fiber)
	return fiber.uid == nil or fiber.state == UNLOADING or fiber.state == DISPOSED
end

-- `method` of the guarded view, for a registration method: the caller must be active before the
-- provider runs (M7-1 A4), the provider's disposer becomes an effect on the caller's fiber (released
-- with it, idempotent: A1–A3), and once the provision is gone a release no longer calls into it
-- (B7: the provider's instance is unloaded).
local function registering(name, method, call, live)
	return function(self, caller, ...)
		local fiber, cctx = caller_fiber(caller)
		if fiber and inactive(fiber) then
			error(
				setmetatable({
					code = "inactive_ctx",
					message = ("%s.%s: the caller's context was disposed"):format(name, method),
				}, ERROR),
				2
			)
		end
		local dispose = call(self, caller, ...)
		if not cctx or type(dispose) ~= "function" then
			return dispose
		end
		local released = false
		local function release()
			if released then
				return
			end
			released = true
			if live.alive then
				return dispose()
			end
		end
		local ok, owned = pcall(cctx.effect, cctx, function()
			return release
		end, ("%s.%s()"):format(name, method))
		if not ok then
			release()
			error(owned, 0)
		end
		return owned
	end
end

local function guarded(name, view, registrations, live, impl)
	local wrap = {}
	for _, method in ipairs(registrations) do
		wrap[method] = true
	end
	local cache = {}
	return setmetatable({}, {
		__index = function(_, k)
			-- cordis reads its own symbol keys (`cordis.tracker`, ...) off service values: they are
			-- not part of any contract and must not reach the guard
			if symbols.isSymbol(k) then
				return nil
			end
			-- a contract declares methods by name: any other key is refused, never read from the
			-- provider (a peer must not reach `impl[1]` or `impl[true]`)
			if type(k) ~= "string" then
				error(
					setmetatable({
						code = "invalid_arguments",
						message = ("service `%s`: a %s key is not a method of its contract"):format(name, type(k)),
					}, ERROR),
					0
				)
			end
			local v = view[k]
			if type(v) ~= "function" or not wrap[k] then
				return v
			end
			local f = cache[k]
			if not f then
				f = registering(name, k, v, live)
				cache[k] = f
			end
			return f
		end,
		-- a write goes to the provider's table, as through the old caller proxy (a test or a
		-- plugin replacing a method of a service it uses); the next read sees it
		__newindex = function(_, k, v)
			cache[k] = nil
			impl[k] = v
		end,
		__tostring = function()
			return "service: " .. name
		end,
	})
end

---Admit `impl` as service `name` under its contract and provide its guarded value from `pctx`.
function ContractsService:provide(pctx, name, impl, opts)
	-- one slot per service (SPEC 3.2): refused here with a code, never by cordis's message text
	if pctx.reflect:_getImpl(name, false) then
		error(
			setmetatable(
				{ code = "already_provided", message = ("service `%s` is already provided"):format(name) },
				ERROR
			),
			0
		)
	end
	local contracts = self.prims.contracts
	local owner = self.prims.owner.current()
	-- refused here (missing method, contract replaced, undeclared provide): the caller's error
	local handle = contracts.admit(name, impl, opts)
	local registrations = contracts.registrations(handle)
	-- a name-only contract has no guards: its value is provided as it is
	local full = contracts.full(handle)
	local live = { alive = true }
	return pctx:effect(function()
		local seq = contracts.export(handle, impl)
		local value = full
				and type(impl) == "table"
				and guarded(name, contracts.view(name, impl, seq), registrations, live, impl)
			or impl
		local ok, provided = pcall(pctx.reflect.provide, pctx.reflect, name, value)
		if not ok then
			contracts.withdraw(owner, seq)
			error(provided, 0)
		end
		-- a provide made inside this effect's setup belongs to the fiber, not to this effect
		-- (upstream: only effect iterators collect nested effects), so its disposer is called
		-- here. It frees the slot at once and settles once the dependents have unloaded.
		return function()
			live.alive = false
			contracts.withdraw(owner, seq)
			return provided()
		end
	end, ("contracts.provide(%s)"):format(name))
end

return ContractsService
