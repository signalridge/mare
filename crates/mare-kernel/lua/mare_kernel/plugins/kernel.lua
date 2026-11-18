-- Host plugin `kernel` (batch-10 CK-2; fable §1.1, ck2-interface.md §7): the old Ctx introspection
-- and reload methods as one contracted service, `kernel`, instead of methods on every ctx.
--
--   kernel:plugins() -> { {name, origin, active, overrides?}, ... }
--   kernel:problems() -> { line, ... }
--   kernel:is_builtin(name) -> boolean
--   kernel:plugin_row(name) -> integer   plugin `name`'s row (its position in kernel:plugins()), 0 if none
--   kernel:provides(name) -> boolean       whether the caller's fiber provides `name`
--   kernel:reload(name?) -> applied        the full reload path (definitions prepared in Rust)
--   kernel:reload_barrier()                wait until no reload is running
--   kernel:reload_generation() -> integer  the running (or latest) reload's generation
--
-- `require(...)(prims, Service)`: reads `prims.kernel`, `prims.reload` and `prims.owner`; Service
-- is boot's mare.Service.
local cordis = require("cordis")

local function method(doc, properties, order, access)
	local props = {}
	for k, v in pairs(properties or {}) do
		props[k] = v
	end
	return {
		doc = doc,
		expose = "lua",
		params = { type = "object", properties = props, additionalProperties = false },
		order = order or {},
		access = access,
	}
end

local CONTRACT = {
	methods = {
		plugins = method("the plugin rows: name, origin, active, overrides"),
		problems = method("the current problem lines"),
		-- about the caller itself or a static fact: allowed while working for a peer (the old
		-- ctx:provides / ctx:is_builtin were not access-checked)
		is_builtin = method("whether plugin `name` is a built-in", { name = { type = "string" } }, { "name" }, "peer"),
		-- the position alone, not the rows' origin / active / overrides: the tools registry orders
		-- a registration by it, also when it registers for a peer (an RPC tools.register)
		plugin_row = method(
			"plugin `name`'s row in the plugin list, 0 if it has none",
			{ name = { type = "string" } },
			{ "name" },
			"peer"
		),
		provides = method(
			"whether the caller's fiber provides `name`",
			{ name = { type = "string" } },
			{ "name" },
			"peer"
		),
		reload = method("reload plugin `name`, or all plugins", { name = { type = "string" } }, { "name" }),
		reload_barrier = method("wait until no reload is running"),
		reload_generation = method(
			"the running (or latest) reload's generation: one more per plugin reload and per config row update"
		),
	},
}

return function(prims, Service)
	local Kernel = cordis.class("KernelService", Service)
	local k = prims.kernel

	-- admission needs a running owner: the host plugin's own record, closed with its fiber
	function Kernel:constructor(ctx)
		local owner = prims.owner.open("kernel", "root")
		ctx:effect(function()
			return function()
				prims.owner.close(owner)
			end
		end, "owner")
		prims.owner.enter(owner, Kernel.super.constructor, self, ctx, "kernel", { contract = CONTRACT })
	end

	function Kernel:plugins()
		return k.plugins()
	end

	function Kernel:problems()
		return k.problems()
	end

	function Kernel:plugin_row(name)
		for i, p in ipairs(k.plugins()) do
			if p.name == name then
				return i
			end
		end
		return 0
	end

	function Kernel:is_builtin(name)
		return k.origin(name) == "builtin"
	end

	-- `self.ctx` is the caller's context (mare.Service, ck2-interface §11); a legacy caller
	-- passes its cordis context's fiber through it
	function Kernel:provides(name)
		local impl = self.ctx.reflect:_getImpl(name, false)
		return impl ~= nil and impl.ctx.fiber == self.ctx.fiber
	end

	function Kernel:reload(name)
		return k.reload(name)
	end

	function Kernel:reload_barrier()
		return prims.reload.barrier()
	end

	function Kernel:reload_generation()
		return prims.reload.generation()
	end

	return Kernel
end
