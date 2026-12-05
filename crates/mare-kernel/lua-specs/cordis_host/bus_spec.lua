-- The bus host plugin (crates/mare-kernel/lua/mare_kernel/plugins/bus.lua):
-- an emit / waterfall to nobody returns at once but keeps the Rust entry's emitter check, every
-- other call goes through the Rust entry, and the service shows plugins nothing but its five emit
-- methods (no listener query).
local describe = mare.test.describe
local it = mare.test.it
local expect = mare.test.expect

local booted = require("mare_kernel.test").boot()
local cordis, host = booted.cordis, booted.host

-- stub prims and bus: `quiet` events answer true; `closed` makes the emitter check raise as the
-- Rust entry does for a closed owner; every dispatch is logged
local function setup(quiet)
	local log = { dispatched = {}, checks = 0 }
	local state = { closed = false }
	local prims = {
		events = {
			dispatch = function(mode, event, ...)
				log.dispatched[#log.dispatched + 1] = mode .. " " .. event
				if mode == "waterfall" or mode == "waterfall_checked" then
					return (...)
				end
			end,
			emitter_live = function()
				log.checks = log.checks + 1
				if state.closed then
					error("plugin owner 7 is closed", 0)
				end
			end,
		},
	}
	local bus = {
		quiet = function(event)
			return quiet[event] == true
		end,
	}
	local root = cordis.Context.new({ host = host })
	cordis.await(root:use(require("mare_kernel.plugins.bus"), { prims = prims, bus = bus }))
	local got
	cordis.await(root:use({
		name = "consumer",
		inject = { "bus" },
		apply = function(ctx)
			got = ctx.bus
		end,
	}))
	cordis.tick(host)
	return got, log, state
end

describe("bus host plugin", function()
	it("returns at once for an event nobody takes, keeping the emitter check", function()
		local bus, log = setup({ ["probe/q"] = true })
		expect.eq(bus:emit("probe/q", { n = 1 }), nil)
		expect.eq(bus:waterfall("probe/q", "v", { k = 1 }), "v")
		expect.eq(bus:waterfall_checked("probe/q", "w"), "w")
		expect.eq(#log.dispatched, 0)
		expect.eq(log.checks, 3)
	end)

	it("refuses a quiet emit from a closed owner, as the Rust entry does", function()
		local bus, log, state = setup({ ["probe/q"] = true })
		state.closed = true
		local ok, err = pcall(bus.emit, bus, "probe/q", {})
		expect.eq(ok, false)
		expect.eq(tostring(err):find("plugin owner 7 is closed", 1, true) ~= nil, true)
		expect.eq(#log.dispatched, 0)
	end)

	it("dispatches through the Rust entry when someone takes the event, and always for bail / emit_checked", function()
		local bus, log = setup({ ["probe/q"] = true })
		bus:emit("probe/heard", {})
		expect.eq(bus:waterfall("probe/heard", "v"), "v")
		bus:bail("probe/q", {})
		bus:emit_checked("probe/q", {})
		expect.eq(
			table.concat(log.dispatched, ","),
			"emit probe/heard,waterfall probe/heard,bail probe/q,emit_checked probe/q"
		)
		expect.eq(log.checks, 0)
	end)

	it("shows plugins only its five emit methods", function()
		local bus = setup({})
		expect.eq(bus.quiet, nil)
		expect.eq(bus.dispatch, nil)
		expect.eq(bus.emitter_live, nil)
		for _, mode in ipairs({ "emit", "emit_checked", "bail", "waterfall", "waterfall_checked" }) do
			expect.eq(bus[mode] ~= nil, true)
		end
	end)
end)

describe("bus adapter allocation and dispatch semantics", function()
	local makeBus = require("mare_kernel.bus")

	local function measure_kb(fn)
		collectgarbage("collect")
		collectgarbage("collect")
		collectgarbage("stop")
		local before = collectgarbage("count")
		fn()
		local after = collectgarbage("count")
		collectgarbage("restart")
		return after - before
	end

	it("avoids transient table allocations on listener_count and quiet dispatches", function()
		local tree = cordis.Context.new({ host = host })
		local adapter = makeBus(tree, {
			events = {
				tapped = function()
					return false
				end,
				envelope = function(event)
					return { type = event }
				end,
			},
		})
		local d1 = tree:on("probe/count", function() end)
		local d2 = tree:on("probe/count", function() end)
		local d3 = tree:on("probe/count", function() end)
		d3()
		cordis.tick(host)

		expect.eq(adapter.listener_count("probe/empty"), 0)
		expect.eq(adapter.listener_count("probe/count"), 2)

		local count_kb = measure_kb(function()
			for _ = 1, 1000 do
				local a = adapter.listener_count("probe/empty")
				local b = adapter.listener_count("probe/count")
				assert(a == 0 and b == 2)
			end
		end)

		local quiet_kb = measure_kb(function()
			for _ = 1, 1000 do
				adapter.emit("probe/empty", 1)
				local r = adapter.waterfall("probe/empty", "v", 2)
				assert(r == "v")
			end
		end)

		d1()
		d2()
		cordis.await(tree:close())

		print(string.format("[bench #726] listener_count=%.2f KB quiet=%.2f KB", count_kb, quiet_kb))
		-- Baseline allocates per-call listener arrays, resolve packs, default_ev, and failure tables.
		expect.eq(count_kb < 4, true, string.format("listener_count allocated %.2f KB", count_kb))
		expect.eq(quiet_kb < 8, true, string.format("quiet dispatch allocated %.2f KB", quiet_kb))
	end)

	it("reduces allocations across live emit and waterfall dispatches while keeping isolation", function()
		local tree = cordis.Context.new({ host = host })
		local adapter = makeBus(tree, {
			events = {
				tapped = function()
					return false
				end,
				envelope = function(event)
					return { type = event }
				end,
			},
		})
		local seen = 0
		tree:on("probe/live", function(payload, ev)
			seen = seen + payload
			ev.mutated_by_first = true
		end)
		tree:on("probe/live", function(payload, ev)
			assert(ev.mutated_by_first == nil, "envelope leaked across listeners")
			seen = seen + payload
		end)
		tree:on("probe/wf", function(v, extra, ev)
			assert(extra == "extra")
			return ev(v + 1, extra)
		end)
		tree:on("probe/wf", function(v, extra, ev)
			assert(extra == "extra")
			return ev(v * 2)
		end)
		cordis.tick(host)

		local live_kb = measure_kb(function()
			for _ = 1, 500 do
				adapter.emit("probe/live", 1)
				local w = adapter.waterfall("probe/wf", 3, "extra")
				assert(w == 8)
			end
		end)
		expect.eq(seen, 1000)

		cordis.await(tree:close())
		print(string.format("[bench #726] live dispatch allocated %.2f KB", live_kb))
		-- 500*(2 emit listeners + 2 waterfall listeners) = 2000 hook calls; baseline allocates > 2600 KB.
		expect.eq(live_kb < 1800, true, string.format("live dispatch allocated %.2f KB", live_kb))
	end)

	it("preserves bus error isolation and bare emit first-error and filter semantics", function()
		local tree = cordis.Context.new({ host = host })
		local adapter = makeBus(tree, {
			events = {
				tapped = function()
					return false
				end,
				envelope = function(event)
					return { type = event }
				end,
			},
		})

		-- bus.emit isolates errors and runs all listeners; bus.emit_checked stops on first error
		local second_called = 0
		tree:on("probe/err", function()
			error("boom-1", 0)
		end)
		tree:on("probe/err", function()
			second_called = second_called + 1
			error("boom-2", 0)
		end)
		local failures = adapter.emit("probe/err", "x")
		expect.eq(#(failures or {}), 2)
		expect.eq(second_called, 1)

		second_called = 0
		local plugin, msg = adapter.emit_checked("probe/err", "x")
		expect.eq(plugin ~= nil, true)
		expect.eq(tostring(msg):find("boom-1", 1, true) ~= nil, true)
		expect.eq(second_called, 0)

		-- bare ctx:emit stops on first error
		local bare_second = 0
		tree:on("probe/bare-err", function()
			error("bare-boom", 0)
		end)
		tree:on("probe/bare-err", function()
			bare_second = bare_second + 1
		end)
		local bare_ok, bare_err = pcall(function()
			tree:emit("probe/bare-err", "x")
		end)
		expect.eq(bare_ok, false)
		expect.eq(tostring(bare_err):find("bare-boom", 1, true) ~= nil, true)
		expect.eq(bare_second, 0)

		-- bare ctx:emit honors cordis.symbols.filter and global hooks
		local c1 = tree:extend()
		local c2 = tree:extend()
		local hits = {}
		c1:on("probe/filtered", function()
			hits[#hits + 1] = "c1"
		end)
		c2:on("probe/filtered", function()
			hits[#hits + 1] = "c2"
		end)
		tree:on("probe/filtered", function()
			hits[#hits + 1] = "global"
		end, { global = true })
		local thisArg = {
			[cordis.symbols.filter] = function(_, ctx)
				return ctx == c1
			end,
		}
		tree:emit(thisArg, "probe/filtered", "payload")
		expect.eq(table.concat(hits, ","), "c1,global")

		-- nested waterfall_checked without pcall must report the inner throwing listener's owner
		cordis.await(tree:use({
			name = "outer-plugin",
			apply = function(ctx)
				ctx:on("probe/nested-err", function(v, ev)
					return ev.next(v)
				end)
			end,
		}))
		cordis.await(tree:use({
			name = "inner-plugin",
			apply = function(ctx)
				ctx:on("probe/nested-err", function()
					error("inner-boom", 0)
				end)
			end,
		}))
		local wf_val, wf_owner, wf_err = adapter.waterfall_checked("probe/nested-err", "seed")
		expect.eq(wf_val, nil)
		expect.eq(wf_owner, "inner-plugin")
		expect.eq(tostring(wf_err):find("inner-boom", 1, true) ~= nil, true)

		cordis.await(tree:close())
	end)
end)
