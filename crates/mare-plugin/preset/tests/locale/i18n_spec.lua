local t = require("mare.test")
local describe, it, expect, after_each = t.describe, t.it, t.expect, t.after_each

describe("mare.i18n", function()
	local handles = {}

	local function register(ns, code, dict)
		handles[#handles + 1] = mare.i18n.register(ns, code, dict)
	end

	after_each(function()
		mare.i18n.use({})
		for _, handle in ipairs(handles) do
			handle:remove()
		end
		handles = {}
	end)

	it("runs a loader once, when its locale is active", function()
		local runs = 0
		local function load()
			runs = runs + 1
			return { Hello = "HELLO-A" }
		end
		register("greeter", "xx", load)
		mare.i18n.use({ "yy" })
		expect.eq(runs, 0)
		mare.i18n.use({ "yy", "xx" })
		mare.i18n.use({ "xx" })
		expect.eq(runs, 1)
		expect.eq(mare.i18n.t("greeter", "Hello"), "HELLO-A")

		-- the locale is active now: no switch is needed for a later registration
		register("late", "xx", function()
			return { Hello = "HELLO-B" }
		end)
		expect.eq(mare.i18n.t("late", "Hello"), "HELLO-B")
	end)

	it("shows English for a dictionary that fails to load, and still loads the others", function()
		register("broken", "xx", function()
			error("no such file")
		end)
		register("greeter", "xx", function()
			return { Hello = "HELLO-A" }
		end)
		mare.i18n.use({ "xx" })
		expect.eq(mare.i18n.t("broken", "Hello"), "Hello")
		expect.eq(mare.i18n.t("greeter", "Hello"), "HELLO-A")

		-- a loader that runs inside `register` raises to its plugin
		expect.error(function()
			register("late", "xx", function()
				error("no such file")
			end)
		end, "no such file")
	end)
end)
