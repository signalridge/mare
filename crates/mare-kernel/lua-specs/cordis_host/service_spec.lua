-- mare.Service (crates/mare-kernel/lua/mare_kernel/service.lua; SPEC 3.2 "服务", CK-1 M1/M2): the
-- published value stays a traceable cordis Service, so `self.ctx` is the caller on every read
-- path; declared methods run their guard around the implementation as the provider's owner;
-- admission happens before publishing, export lives as an effect of the provider's fiber.
local describe = mare.test.describe
local it = mare.test.it
local expect = mare.test.expect

local booted = require("mare_kernel.test").boot()
local cordis, host = booted.cordis, booted.host
local makeService = require("mare_kernel.service")

-- stub prims: a contract per name ({ methods = {...}, required = {...}, typed = {...} }), the owner
-- primitive as a plain variable, and a log of what the guards and exports saw
local function stubPrims(contracts)
	local log, current = {}, nil
	local prims = { owner = {}, contracts = {} }
	function prims.owner.current()
		return current
	end
	function prims.owner.enter(id, fn, ...)
		local saved = current
		current = id
		local r = table.pack(pcall(fn, ...))
		current = saved
		if not r[1] then
			error(r[2], 0)
		end
		return table.unpack(r, 2, r.n)
	end
	function prims.contracts.admit(name, value)
		local c = contracts[name]
		if not c then
			error({ code = "invalid_arguments", message = "service `" .. name .. "` has no contract" }, 0)
		end
		for _, m in ipairs(c.required or {}) do
			if type(value[m]) ~= "function" then
				error({ code = "invalid_arguments", message = name .. " requires method `" .. m .. "`" }, 0)
			end
		end
		return { name = name, contract = c }
	end
	function prims.contracts.methods(handle)
		return handle.contract.methods
	end
	function prims.contracts.method_guard(handle, method)
		return {
			typed = handle.contract.typed and handle.contract.typed[method] or false,
			enter = function(...)
				log[#log + 1] = "enter " .. method .. " " .. table.concat({ ... }, ",")
				if (...) == "deny" then
					return { code = "denied", message = handle.name .. "." .. method .. " is not allowed" }
				end
			end,
			leave = function(packed)
				return { checked = packed[1] }
			end,
			fail = function(err)
				return { code = "internal", message = tostring(err) }
			end,
		}
	end
	function prims.contracts.export(handle)
		log[#log + 1] = "export " .. handle.name
		return 7
	end
	function prims.contracts.withdraw(owner, seq)
		log[#log + 1] = "withdraw " .. tostring(owner) .. ":" .. tostring(seq)
	end
	return prims, log
end

describe("mare.Service", function()
	it("publishes a traceable service: self.ctx is the caller through property, get and inject", function()
		local prims = stubPrims({ ms_echo = { methods = { "who" } } })
		local MareService = makeService(prims)
		local Echo = cordis.class("Echo", MareService)
		function Echo:constructor(ctx)
			Echo.super.constructor(self, ctx, "ms_echo")
		end
		function Echo:who()
			return self.ctx
		end
		local root = cordis.Context.new({ host = host })
		cordis.await(root:use({
			name = "provider",
			apply = function(ctx)
				Echo.new(ctx)
			end,
		}))
		local seen = {}
		cordis.await(root:use({
			name = "consumer",
			inject = { "ms_echo" },
			apply = function(ctx)
				seen.prop = { ctx.ms_echo:who(), ctx }
				seen.get = { ctx:get("ms_echo"):who(), ctx }
				ctx:inject({ "ms_echo" }, function(sub)
					seen.inject = { sub.ms_echo:who(), sub }
				end)
			end,
		}))
		cordis.tick(host)
		for _, path in ipairs({ "prop", "get", "inject" }) do
			expect.eq(seen[path] ~= nil, true)
			expect.eq(rawequal(seen[path][1], seen[path][2]), true)
		end
		expect.eq(cordis.Service.is(root:get("ms_echo")), true)
	end)

	it("runs the guard around a declared method as the provider's owner", function()
		local prims, log = stubPrims({ ms_g = { methods = { "op", "typed_op" }, typed = { typed_op = true } } })
		local G = cordis.class("G", makeService(prims))
		function G:constructor(ctx)
			G.super.constructor(self, ctx, "ms_g")
		end
		-- one return value: a traced method passes only the first one on (cordis-lua trace.lua
		-- createShadowMethod; reported to cordis-core)
		function G:op(a)
			return a .. ":" .. tostring(prims.owner.current())
		end
		function G:typed_op(a)
			return a * 2
		end
		function G:helper()
			return prims.owner.current()
		end
		local root = cordis.Context.new({ host = host })
		-- the loader runs apply as the plugin's owner (prims.owner.enter)
		cordis.await(root:use({
			name = "provider",
			apply = function(ctx)
				prims.owner.enter(42, G.new, ctx)
			end,
		}))
		local svc = root:get("ms_g")
		expect.eq(svc:op("x"), "x:42") -- the implementation runs as the provider
		expect.eq(svc:typed_op(3).checked, 6) -- a typed result goes through leave
		expect.eq(svc:helper(), nil) -- undeclared methods are not wrapped
		local ok, err = pcall(svc.op, svc, "deny")
		expect.eq(ok, false)
		expect.eq(err.code, "denied")
		expect.eq(log[2], "enter op x")
	end)

	it("refuses before publishing and ties the export to the provider's fiber", function()
		local prims, log = stubPrims({ ms_req = { methods = { "must" }, required = { "must" } } })
		local MareService = makeService(prims)
		local Missing = cordis.class("Missing", MareService)
		function Missing:constructor(ctx)
			Missing.super.constructor(self, ctx, "ms_req")
		end
		local root = cordis.Context.new({ host = host })
		local fiber = root:use({
			name = "bad",
			apply = function(ctx)
				Missing.new(ctx)
			end,
		})
		local ok = pcall(cordis.await, fiber)
		expect.eq(ok, false)
		expect.eq(fiber.state, cordis.FiberState.FAILED)
		expect.eq(root:get("ms_req"), nil)

		local Good = cordis.class("Good", MareService)
		function Good:constructor(ctx)
			Good.super.constructor(self, ctx, "ms_req")
		end
		function Good:must() end
		local good = root:use({
			name = "good",
			apply = function(ctx)
				prims.owner.enter(5, Good.new, ctx)
			end,
		})
		cordis.await(good)
		expect.eq(log[#log], "export ms_req")
		cordis.await(good:dispose())
		expect.eq(log[#log], "withdraw 5:7")
		expect.eq(root:get("ms_req"), nil)
	end)
end)
