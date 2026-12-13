local t = require("mare.test")
local describe = t.describe
local it = t.it
local before_each = t.before_each
local after_each = t.after_each
local expect = t.expect

describe("mare.test", function()
	it("exposes the same module on mare.test and require('mare.test')", function()
		expect.eq(t, mare.test)
	end)

	it("checks deep table equality and inequality", function()
		expect.eq({ a = 1, b = { 2, 3 } }, { a = 1, b = { 2, 3 } })
		expect.ne({ a = 1, b = { 2, 3 } }, { a = 1, b = { 2, 4 } })
		expect.ne({ a = 1 }, { a = 1, b = 2 })
	end)

	it("ignores __eq, __pairs, and __index metamethods in deep_eq", function()
		local mt = {
			__eq = function()
				return true
			end,
			__pairs = function()
				return function()
					return nil
				end
			end,
			__index = { hidden = 99 },
		}
		local a = setmetatable({ value = 1 }, mt)
		local b = setmetatable({ value = 2 }, mt)
		expect.ne(a, b)

		local c = setmetatable({ value = 1 }, {
			__index = { extra = 42 },
		})
		expect.eq(c, { value = 1 })
		expect.ne({ value = 1, extra = 42 }, c)
		expect.ne(c, { value = 1, extra = 42 })
	end)

	it("distinguishes mare.json.array({}) from {} in deep_eq", function()
		expect.ne(mare.json.array({}), {})
		expect.eq(mare.json.array({}), mare.json.array({}))
		expect.eq(mare.json.array({ 1, 2 }), mare.json.array({ 1, 2 }))
		expect.eq(mare.json.array({ 1, 2 }), { 1, 2 })
	end)

	it("checks truthy, falsy, match, and error", function()
		expect.truthy(true)
		expect.truthy(1)
		expect.truthy("")
		expect.falsy(false)
		expect.falsy(nil)
		expect.match("hello mare 123", "mare %d+")
		expect.error(function()
			error("boom: 42")
		end, "boom: %d+")
	end)

	it("supports deterministic expect.snapshot", function()
		expect.snapshot({
			z = "last",
			a = 1,
			nested = { items = mare.json.array({ "x", "y" }) },
		}, "basic_table")
	end)

	describe("hooks ordering", function()
		local log = {}

		before_each(function()
			log[#log + 1] = "outer_before"
		end)

		after_each(function()
			log[#log + 1] = "outer_after"
		end)

		describe("inner", function()
			before_each(function()
				log[#log + 1] = "inner_before"
			end)

			after_each(function()
				log[#log + 1] = "inner_after"
			end)

			it("runs before_each outer-to-inner", function()
				log[#log + 1] = "test_1"
				expect.eq(log, { "outer_before", "inner_before", "test_1" })
			end)

			it("ran after_each inner-to-outer after the previous test", function()
				log[#log + 1] = "test_2"
				expect.eq(log, {
					"outer_before",
					"inner_before",
					"test_1",
					"inner_after",
					"outer_after",
					"outer_before",
					"inner_before",
					"test_2",
				})
			end)
		end)
	end)

	describe("mare.test.host", function()
		local counter_contract = {
			methods = {
				add = {
					doc = "Add n to the counter and return the new total.",
					params = {
						type = "object",
						properties = { n = { type = "integer" } },
						required = { "n" },
						additionalProperties = false,
					},
					order = { "n" },
					result = { type = "integer" },
				},
			},
		}

		it("gates inject, runs contract admission and guards, and withdraws on dispose", function()
			local host = t.host()
			local cleaned = false
			local total = 0

			host:load({
				name = "counter_consumer",
				inject = { "counter_demo" },
				apply = function(ctx)
					---@type { add: fun(self: table, n: integer): integer }
					local counter = assert(ctx:get("counter_demo"))
					total = counter:add(4)
					ctx:effect(function()
						return function()
							cleaned = true
						end
					end)
				end,
			})
			expect.eq(host:state("counter_consumer"), "PENDING")
			expect.error(function()
				expect.settled(host)
			end, "PENDING")

			-- Contract admission rejects missing required methods.
			expect.error(function()
				host:provide("counter_demo", {}, { contract = counter_contract })
			end)

			local value = 10
			local withdraw = host:provide("counter_demo", {
				add = function(_, n)
					value = value + n
					return value
				end,
			}, { contract = counter_contract })

			expect.eq(host:state("counter_consumer"), "ACTIVE")
			expect.settled(host)
			expect.eq(total, 14)

			-- Runtime contract guards validate arguments and results.
			local svc = host:get("counter_demo")
			expect.eq(svc:add(6), 20)
			expect.error(function()
				svc:add("not_an_integer")
			end, "invalid_arguments")

			-- Withdrawing the provider cleans up the dependent and moves it back to PENDING.
			withdraw()
			expect.eq(cleaned, true)
			expect.eq(host:get("counter_demo"), nil)
			expect.eq(host:state("counter_consumer"), "PENDING")

			host:dispose()
			expect.eq(host:state("counter_consumer"), "DISPOSED")
		end)

		it("rolls back to the previous version when reload fails", function()
			local host = t.host()
			local version = 0
			local disposed = {}

			host:load({
				name = "reload_demo",
				apply = function(ctx)
					version = 1
					ctx:effect(function()
						return function()
							disposed[#disposed + 1] = "v1"
						end
					end)
				end,
			})
			expect.settled(host)
			expect.eq(version, 1)

			local ok, err = host:reload("reload_demo", {
				name = "reload_demo",
				apply = function()
					error("broken v2")
				end,
			})
			expect.falsy(ok)
			expect.match(assert(err), "broken v2")
			expect.eq(host:state("reload_demo"), "ACTIVE")
			expect.eq(version, 1)

			local ok2 = host:reload("reload_demo", {
				name = "reload_demo",
				apply = function()
					version = 2
				end,
			})
			expect.truthy(ok2)
			expect.settled(host)
			expect.eq(version, 2)
			expect.eq(disposed[#disposed], "v1")
			host:dispose()
		end)

		it("isolates multiple test hosts and withdraws tool registrations on dispose", function()
			local a = t.host({ builtins = { "tools" } })
			local b = t.host({ builtins = { "tools" } })
			expect.settled(a)
			expect.settled(b)

			a:load({
				name = "only_in_a",
				inject = { "tools" },
				apply = function(ctx)
					ctx.tools:register("probe_a", {
						description = "Probe tool in host A",
						parameters = { type = "object", properties = {} },
						execute = function()
							return { content = "ok" }
						end,
					})
				end,
			})
			expect.settled(a)
			expect.truthy(a:get("tools"):get("probe_a"))
			expect.eq(b:get("tools"):get("probe_a"), nil)

			a:dispose()
			expect.eq(a:get("tools"), nil)
			expect.truthy(b:get("tools"))
			b:dispose()
		end)

		it("validates timers, hooks.subscribe, and config_schema.on_invalid (#896)", function()
			local host = t.host()
			expect.settled(host)

			host:load({
				name = "bad_timers_and_hooks",
				inject = { "hooks", "task" },
				apply = function(ctx)
					expect.error(function()
						---@diagnostic disable-next-line: param-type-mismatch
						ctx:after("x", function() end)
					end, "finite number")
					expect.error(function()
						ctx:after(-1, function() end)
					end, "ms must be >= 0")
					expect.error(function()
						ctx:every(0 / 0, function() end)
					end, "finite number")
					expect.error(function()
						ctx:every(-5, function() end)
					end, "ms must be >= 0")
					expect.error(function()
						ctx.hooks:subscribe("nonexistent/event", { handle = function() end })
					end, "invalid_arguments")
				end,
			})
			expect.settled(host)

			expect.error(function()
				host:load({
					name = "bad_on_invalid",
					config_schema = {
						---@diagnostic disable-next-line: assign-type-mismatch
						x = { type = "integer", default = 1, on_invalid = "bogus_mode" },
					},
					apply = function() end,
				})
			end, "bogus_mode")

			host:dispose()
		end)

		it("wires bus:emit, kernel:problems, reload_generation, and workspace in test host (#907)", function()
			local cordis = require("cordis")
			local host = t.host()
			local seen = 0

			host:load({
				name = "evs_prov",
				inject = { "bus" },
				provide = { "evs" },
				contracts = {
					evs = {
						doc = "Event test service",
						methods = {
							ping = {
								doc = "Emit evs/hello",
								params = { type = "object", properties = {}, additionalProperties = false },
								order = {},
								result = { type = "boolean" },
							},
						},
						events = {
							hello = {
								doc = "Test event",
								mode = "emit",
								expose = "lua",
								data = { type = "object", properties = {}, additionalProperties = false },
							},
						},
					},
				},
				apply = function(ctx)
					local C = cordis.class("EvsTestSvc", mare.Service)
					function C:constructor(sctx)
						self.sctx = sctx
						C.super.constructor(self, sctx, "evs")
					end
					function C:ping()
						self.sctx.bus:emit("evs/hello", {})
						return true
					end
					ctx:plugin(C)
				end,
			})
			host:load({
				name = "evs_listener",
				inject = { "bus", "evs", "kernel", "workspace" },
				apply = function(ctx)
					ctx:on("evs/hello", function()
						seen = seen + 1
					end)
					ctx.logger:error("boom")
				end,
			})
			expect.settled(host)

			expect.eq(host:get("evs"):ping(), true)
			expect.eq(seen, 1)

			local k = host:get("kernel")
			local probs = k:problems()
			expect.truthy(#probs >= 1)
			expect.eq(k:reload_generation(), 0)
			expect.truthy(host:reload("evs_listener"))
			expect.eq(k:reload_generation(), 1)

			local ws = host:get("workspace"):get()
			expect.eq(type(ws.root), "string")
			expect.eq(ws.trusted, false)
			host:dispose()
		end)

		it("supports isolated ctx:on_ready across load, reload, and validation in test host", function()
			local host = t.host()
			local calls = 0

			host:load({
				name = "ready_probe",
				apply = function(ctx)
					local off = ctx:on_ready(function()
						calls = calls + 1
					end)
					expect.truthy(type(off) == "function" or type(off) == "table")
					expect.error(function()
						---@diagnostic disable-next-line: param-type-mismatch
						ctx:on_ready("not-a-function")
					end, "callback must be callable")
				end,
			})
			expect.settled(host)
			expect.eq(calls, 0)

			-- Reloading inside an isolated test host must not leak outer host readiness.
			expect.truthy(host:reload("ready_probe"))
			expect.settled(host)
			expect.eq(calls, 0)

			host:dispose()
		end)
	end)
end)
