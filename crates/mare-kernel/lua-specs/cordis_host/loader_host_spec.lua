-- The `loader` host plugin (crates/mare-kernel/lua/mare_kernel/plugins/loader.lua, CK-2 interface
-- §4): rows from the kernel become the plugin tree through `config.component`; apply_rows,
-- replace and dump are what the kernel calls.
local describe = mare.test.describe
local it = mare.test.it
local expect = mare.test.expect

local booted = require("mare_kernel.test").boot()
local cordis, host = booted.cordis, booted.host
local LoaderPlugin = require("mare_kernel.plugins.loader")

-- a fresh root with the loader plugin over `defs` (name -> component)
local function setup(defs, refused, record)
	local root = cordis.Context.new({ host = host })
	local function component(name)
		return defs[name] or error("module '" .. name .. "' not found:\n\tno definition", 0)
	end
	local prims = {
		refused = function()
			return refused or {}
		end,
		profile_record = record,
	}
	cordis.await(root:use(LoaderPlugin, { component = component, prims = prims }))
	return root, root:get("loader")
end

local function byId(dump)
	local out = {}
	for _, item in ipairs(dump) do
		out[item.id] = item
	end
	return out
end

describe("loader host plugin", function()
	it("turns rows into fibers and reports them in dump", function()
		local log = {}
		local defs = {
			provider = {
				name = "provider",
				apply = function(ctx, config)
					log[#log + 1] = "provider " .. tostring(config.n)
					ctx:provide("lh_svc", {})
					ctx:effect(function()
						return function() end
					end)
				end,
			},
			consumer = {
				name = "consumer",
				inject = { "lh_svc" },
				apply = function()
					log[#log + 1] = "consumer"
				end,
			},
			waiting = { name = "waiting", inject = { "lh_never" }, apply = function() end },
		}
		local _, loader = setup(defs, {
			{ id = "dup", origin = "user", refused = "provides lh_svc already provided by provider (<builtin>)" },
		})
		loader
			:apply_rows({
				{ id = "provider", name = "provider", config = { n = 1 }, origin = "builtin" },
				{ id = "consumer", name = "consumer", config = {}, origin = "user", path = "/u/consumer/init.lua" },
				{ id = "waiting", name = "waiting", config = {}, origin = "builtin" },
				{ id = "off", name = "off", disabled = true },
				{ id = "unknown", name = "unknown", config = {}, origin = "project" },
			})
			:await()
		local d = byId(loader:dump())
		expect.eq(d.provider.state, "ACTIVE")
		expect.eq(d.provider.provides[1], "lh_svc")
		expect.eq(d.provider.effects >= 1, true)
		expect.eq(d.consumer.state, "ACTIVE")
		expect.eq(d.consumer.path, "/u/consumer/init.lua")
		expect.eq(d.waiting.state, "PENDING")
		expect.eq(d.waiting.missing[1], "lh_never")
		expect.eq(d.off.disabled, true)
		expect.eq(d.off.state, nil)
		-- refused definitions are not rows: listed after them, never run (review A5)
		expect.eq(d.dup.refused, "provides lh_svc already provided by provider (<builtin>)")
		expect.eq(d.dup.disabled, true)
		expect.eq(d.dup.state, nil)
		expect.eq(d.unknown.state, "NONE")
		expect.eq(table.concat(log, ","), "provider 1,consumer")
	end)

	it("follows a new row list: config change, removal, disabling, re-enabling", function()
		local applied, disposed = {}, {}
		local function def(name)
			return {
				name = name,
				apply = function(ctx, config)
					applied[#applied + 1] = name .. ":" .. tostring(config.n)
					ctx:effect(function()
						return function()
							disposed[#disposed + 1] = name
						end
					end)
				end,
			}
		end
		local _, loader = setup({ a = def("a"), b = def("b"), c = def("c") })
		local function rows(spec)
			local out = {}
			for _, r in ipairs(spec) do
				out[#out + 1] = { id = r[1], name = r[1], config = { n = r[2] }, disabled = r[3] }
			end
			return out
		end
		loader:apply_rows(rows({ { "a", 1 }, { "b", 1 }, { "c", 1 } })):await()
		loader:apply_rows(rows({ { "a", 2 }, { "c", 1, true } })):await()
		expect.eq(table.concat(applied, ","), "a:1,b:1,c:1,a:2")
		table.sort(disposed)
		expect.eq(table.concat(disposed, ","), "a,b,c")
		local d = byId(loader:dump())
		expect.eq(d.b, nil)
		expect.eq(d.c.disabled, true)
		loader:apply_rows(rows({ { "a", 2 }, { "c", 1 } })):await()
		expect.eq(byId(loader:dump()).c.state, "ACTIVE")
		expect.eq(applied[#applied], "c:1")
	end)

	it("replaces a definition, and puts the old one back when the new one fails", function()
		local log = {}
		local v1 = {
			name = "p",
			apply = function()
				log[#log + 1] = "v1"
			end,
		}
		local v2 = {
			name = "p",
			apply = function()
				log[#log + 1] = "v2"
			end,
		}
		local bad = {
			name = "p",
			apply = function()
				error("bad definition")
			end,
		}
		local _, loader = setup({ p = v1 })
		loader:apply_rows({ { id = "p", name = "p", config = {} } }):await()
		loader:replace("p", v2):await()
		expect.eq(table.concat(log, ","), "v1,v2")
		local ok, err = pcall(function()
			loader:replace("p", bad):await()
		end)
		expect.eq(ok, false)
		expect.match(tostring(err), "bad definition")
		expect.eq(log[#log], "v2")
		expect.eq(byId(loader:dump()).p.state, "ACTIVE")
	end)
	it("waits for a removed plugin's cleanup and retries a failed plugin (review A6)", function()
		local cleaned = false
		local attempts = 0
		local defs = {
			slow = {
				name = "slow",
				apply = function(ctx)
					ctx:effect(function()
						return cordis.async(function()
							mare.task.sleep(50)
							cleaned = true
						end)
					end)
				end,
			},
			flaky = {
				name = "flaky",
				apply = function()
					attempts = attempts + 1
					if attempts == 1 then
						error("first start fails")
					end
				end,
			},
		}
		local _, loader = setup(defs)
		local rows = {
			{ id = "slow", name = "slow", config = {} },
			{ id = "flaky", name = "flaky", config = {} },
		}
		loader:apply_rows(rows):await()
		expect.eq(byId(loader:dump()).flaky.state, "FAILED")
		-- the same rows again: the failed plugin is retried; slow is removed and its cleanup awaited
		loader:apply_rows({ { id = "flaky", name = "flaky", config = {} } }):await()
		expect.eq(cleaned, true)
		expect.eq(attempts, 2)
		expect.eq(byId(loader:dump()).flaky.state, "ACTIVE")
	end)
	-- CK-2 checkpoint (mare-test, ck2/mare-test@d3a7b169): a reload must only touch the rows that
	-- changed; today's reload_all restarts unchanged plugins too
	it("leaves the other plugins alone when one row changes", function()
		local applied, disposed = {}, {}
		local function def(name)
			return {
				name = name,
				apply = function(ctx)
					applied[name] = (applied[name] or 0) + 1
					ctx:effect(function()
						return function()
							disposed[name] = (disposed[name] or 0) + 1
						end
					end)
				end,
			}
		end
		local _, loader = setup({ a = def("a"), b = def("b"), c = def("c") })
		local function rows(n)
			return {
				{ id = "a", name = "a", config = { n = n } },
				{ id = "b", name = "b", config = { n = 1 } },
				{ id = "c", name = "c", config = { n = 1 } },
			}
		end
		loader:apply_rows(rows(1)):await()
		local b, c = loader.store.b.innerFiber, loader.store.c.innerFiber
		local buid, cuid = b.uid, c.uid
		loader:apply_rows(rows(2)):await()
		expect.eq(applied.a, 2)
		expect.eq(applied.b, 1)
		expect.eq(applied.c, 1)
		expect.eq(disposed.b, nil)
		expect.eq(disposed.c, nil)
		expect.eq(loader.store.b.innerFiber, b)
		expect.eq(loader.store.c.innerFiber, c)
		expect.eq(b.uid, buid)
		expect.eq(c.uid, cuid)
	end)
	-- the startup profile gets one `plugin <name> (<origin>)` entry per apply, like the old path
	it("records each plugin's apply in the startup profile", function()
		local recorded = {}
		local function def(name, fail)
			return {
				name = name,
				apply = function()
					if fail then
						error("no")
					end
				end,
			}
		end
		-- fresh tables per import, as boot's component() returns
		local _, loader = setup(
			setmetatable({}, {
				__index = function(_, name)
					if name == "a" or name == "b" then
						return def(name)
					end
				end,
			}),
			nil,
			function(label, ms)
				recorded[#recorded + 1] = label
				expect.eq(type(ms), "number")
				expect.eq(ms >= 0, true)
			end
		)
		loader
			:apply_rows({
				{ id = "a", name = "a", config = {}, origin = "user" },
				{ id = "b", name = "b", config = {} },
			})
			:await()
		table.sort(recorded)
		expect.eq(table.concat(recorded, ","), "plugin a (user),plugin b (builtin)")
		expect.eq(byId(loader:dump()).a.state, "ACTIVE")
	end)
	it("extends settled rows additively without reapplying them while waking pending rows", function()
		local applied, cleaned = {}, {}
		local defs = {
			waiter = {
				name = "waiter",
				inject = { "late_svc" },
				apply = function(ctx)
					applied.waiter = (applied.waiter or 0) + 1
					ctx:effect(function()
						return function()
							cleaned.waiter = true
						end
					end)
				end,
			},
			settled = {
				name = "settled",
				apply = function(ctx)
					applied.settled = (applied.settled or 0) + 1
					ctx:effect(function()
						return function()
							cleaned.settled = true
						end
					end)
				end,
			},
			provider = {
				name = "provider",
				provide = { "late_svc" },
				apply = function(ctx)
					applied.provider = (applied.provider or 0) + 1
					ctx:provide("late_svc", { ok = true })
				end,
			},
		}
		local _, loader = setup(defs)
		local rWaiter = { id = "waiter", name = "waiter", config = {}, origin = "builtin" }
		local rSettled = { id = "settled", name = "settled", config = {}, origin = "builtin" }
		loader:apply_rows({ rWaiter, rSettled }):await()
		local settledFiber = loader.store.settled.innerFiber
		expect.eq(applied.settled, 1)
		expect.eq(applied.waiter, nil)
		expect.eq(byId(loader:dump()).waiter.state, "PENDING")

		local rProvider = { id = "provider", name = "provider", config = {}, origin = "user" }
		local updates = 0
		local origUpdate = loader.root.update
		loader.root.update = function(...)
			updates = updates + 1
			return origUpdate(...)
		end
		loader:apply_rows({ rWaiter, rSettled, rProvider }):await()
		expect.eq(updates, 0)
		expect.eq(applied.settled, 1)
		expect.eq(applied.waiter, 1)
		expect.eq(applied.provider, 1)
		expect.eq(loader.store.settled.innerFiber, settledFiber)
		expect.eq(cleaned.settled, nil)
		expect.eq(byId(loader:dump()).waiter.state, "ACTIVE")
		expect.eq(byId(loader:dump()).provider.state, "ACTIVE")
	end)
	it("still reconciles when an existing row table is mutated to disabled, config, or config_error", function()
		local applied, cleaned = 0, false
		local defs = {
			a = {
				name = "a",
				apply = function(ctx)
					applied = applied + 1
					ctx:effect(function()
						return function()
							cleaned = true
						end
					end)
				end,
			},
		}
		local _, loader = setup(defs)
		local updates = 0
		local origUpdate = loader.root.update
		loader.root.update = function(...)
			updates = updates + 1
			return origUpdate(...)
		end
		local row = { id = "a", name = "a", config = { n = 1 } }
		loader:apply_rows({ row }):await()
		expect.eq(applied, 1)
		expect.eq(updates, 1)

		-- replacing row.config in place (simulating internal/commit) bypasses the fast path
		row.config = { n = 2 }
		loader:apply_rows({ row }):await()
		expect.eq(updates, 2)

		-- mutating row.config_error bypasses the fast path as well
		row.config_error = "invalid option"
		loader:apply_rows({ row }):await()
		expect.eq(updates, 3)
		expect.eq(byId(loader:dump()).a.state, "FAILED")
		expect.eq(byId(loader:dump()).a.error, "invalid option")

		row.config_error = nil
		row.disabled = true
		loader:apply_rows({ row }):await()
		expect.eq(updates, 4)
		expect.eq(cleaned, true)
		expect.eq(byId(loader:dump()).a.disabled, true)
	end)
end)
