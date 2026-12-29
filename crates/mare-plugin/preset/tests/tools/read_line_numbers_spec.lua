local t = require("mare.test")
local describe = t.describe
local it = t.it
local expect = t.expect

local ok_exec = {
	on_state = function()
		return true
	end,
}

local function setup()
	local host = t.host({ builtins = { "tools" } })
	expect.settled(host)
	---@type mare.ToolsService
	local tools = assert(host:get("tools"))
	local base = mare.paths and mare.paths.state or "."
	local work = base .. "/read-lines-" .. mare.crypto.random_hex(4)
	mare.fs.mkdir(work)
	return tools, work
end

local function read(tools, id, args)
	local res = tools:execute({ id = id, name = "read", arguments = args }, ok_exec)
	expect.falsy(res.is_error, tostring(res.content))
	return tostring(res.content)
end

describe("read line numbers", function()
	-- ported from Kimi agent-core-v2 test/os/backends/node-local/tools/read.test.ts
	-- 'reads text content with stable one-based line numbers'
	it("prefixes each line with its absolute line number and a tab", function()
		local tools, work = setup()
		local path = work .. "/abc.txt"
		mare.fs.write(path, "a\nb\nc\n")

		expect.eq(read(tools, "whole", { path = path }), "1\ta\n2\tb\n3\tc")
		expect.eq(
			read(tools, "window", { path = path, offset = 2, limit = 1 }),
			"2\tb\n\n[lines 2-2 of 3; continue with offset=3]"
		)

		mare.fs.remove(path)
		mare.fs.remove(work)
	end)

	-- ported from Kimi read.test.ts 'pages through the requested range without losing text
	-- or exceeding the character budget' (strips /^\d+\t/gm before joining the pages)
	it("pages a file over the byte budget without losing text or line numbers", function()
		local tools, work = setup()
		local path = work .. "/big.tsv"
		-- 1500 lines of ~100 bytes (about 150KB): the byte budget ends each page, not the line
		-- cap. Each line starts with digits and a tab of its own, which must survive the strip.
		local lines = {}
		for i = 1, 1500 do
			lines[i] = tostring(i * 7) .. "\t" .. string.rep(string.char(97 + i % 26), 90 + i % 9)
		end
		local original = table.concat(lines, "\n") .. "\n"
		mare.fs.write(path, original)

		local pages, offset, guard = {}, 1, 0
		while offset do
			guard = guard + 1
			expect.truthy(guard <= 20, "read never reached the end of the file")
			local out = read(tools, "page-" .. guard, { path = path, offset = offset })
			local body, next_offset =
				string.match(out, "^(.-)\n\n%[lines %d+%-%d+ of %d+; continue with offset=(%d+)%]$")
			body = body or out
			-- the 50 KiB default budget counts the line-number prefixes, not only the file text
			expect.truthy(#body <= 50 * 1024, "page " .. guard .. " is over the byte budget: " .. #body)
			local expect_n = offset
			local stripped = {}
			for line in (body .. "\n"):gmatch("(.-)\n") do
				local n, rest = string.match(line, "^(%d+)\t(.*)$")
				expect.eq(tonumber(n), expect_n, "line number prefix on page " .. guard)
				stripped[#stripped + 1] = rest
				expect_n = expect_n + 1
			end
			pages[#pages + 1] = table.concat(stripped, "\n")
			if next_offset then
				expect.eq(tonumber(next_offset), expect_n, "continue offset follows the last shown line")
			end
			offset = next_offset and tonumber(next_offset) or nil
		end
		expect.truthy(#pages > 1, "a file over the byte budget must take several pages")
		expect.eq(table.concat(pages, "\n") .. "\n", original)

		mare.fs.remove(path)
		mare.fs.remove(work)
	end)
end)
