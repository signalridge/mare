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
end)
