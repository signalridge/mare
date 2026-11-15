local describe = mare.test.describe
local it = mare.test.it
local expect = mare.test.expect

describe("mare.json", function()
	it("round-trips nested tables and arrays", function()
		local value = {
			name = "mare",
			items = { 1, 2, 3 },
			nested = { ok = true },
		}
		local encoded = mare.json.encode(value)
		local decoded = mare.json.decode(encoded)
		expect.eq(decoded, value)
	end)

	it("returns nil and an error on invalid JSON decode", function()
		local val, err = mare.json.decode("{invalid")
		expect.eq(val, nil)
		expect.truthy(err)
	end)

	it("raises an error on encode_strict with a function", function()
		expect.error(function()
			mare.json.encode_strict({ fn = function() end })
		end)
	end)
end)

describe("mare.text", function()
	it("compiles and matches regexes", function()
		local re = mare.text.regex("^mare-[0-9]+$")
		expect.truthy(re:is_match("mare-42"))
		expect.falsy(re:is_match("mare-abc"))
	end)
end)
