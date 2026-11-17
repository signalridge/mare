-- Run cordis-lua's own test suite on the mlua executor against the vendored copy (batch-10
-- CK-0 T6). `require("cordis")` is served by the kernel (crates/mare-kernel/lua/cordis/, enabled
-- for `mare test`); the specs and their kit come from cordis-lua's `test/` at the commit in
-- VENDOR, exported by scripts/cordis-suite.sh into $CORDIS_SUITE_TESTS.
local tests = assert(os.getenv("CORDIS_SUITE_TESTS"), "run through scripts/cordis-suite.sh")
local here = assert(os.getenv("CORDIS_SUITE_DIR"), "run through scripts/cordis-suite.sh")
local report = os.getenv("CORDIS_SUITE_REPORT")

-- mare's `require` reads no package.path: serve the test kit and specs' helpers from files
local templates = { tests .. "/?.lua", here .. "/?.lua" }
table.insert(package.searchers, 2, function(name)
	if name == "cordis" or name:sub(1, 7) == "cordis." then
		return nil -- the kernel's vendored copy
	end
	local rel = name:gsub("%.", "/")
	for _, t in ipairs(templates) do
		local path = t:gsub("%?", rel)
		local f = io.open(path)
		if f then
			f:close()
			return assert(loadfile(path)), path
		end
	end
	return "\n\tno file in the cordis-lua test tree for '" .. name .. "'"
end)

local runner = require("kit.runner")
local scheduler = require("mare_scheduler")

local files = {}
local p = io.popen('find "' .. tests .. '" -name "*_spec.lua" | sort')
for line in p:lines() do
	-- lib/host_spec.lua tests cordis-lua's reference scheduler (cordis.host.coroutine), which is
	-- not vendored: inside mare the host is mare's own
	-- lib/capture_spec.lua drives that scheduler's labelled contexts to test extension X1; on
	-- mare, X1 is covered by crates/mare-kernel/lua-specs/cordis_host/ against the real capture binding
	if not line:find("/test/lib/host_spec.lua", 1, true) and not line:find("/test/lib/capture_spec.lua", 1, true) then
		files[#files + 1] = line
	end
end
p:close()

mare.test.describe("cordis-lua suite on mlua", function()
	mare.test.it("runs with no failures", function()
		local result = runner.run({ files = files, filter = os.getenv("CORDIS_FILTER"), scheduler = scheduler.new })
		local lines = { string.format("passed %d failed %d skipped %d", result.passed, result.failed, #result.skipped) }
		for _, f in ipairs(result.failures) do
			lines[#lines + 1] = "FAIL " .. f
		end
		for _, s in ipairs(result.skipped) do
			lines[#lines + 1] = string.format("SKIP %s > %s (%s)", s.file:gsub("^.*/test/", ""), s.name, s.reason)
		end
		local text = table.concat(lines, "\n")
		if report then
			local out = assert(io.open(report, "w"))
			out:write(text, "\n")
			out:close()
		end
		print(lines[1])
		mare.test.expect.eq(result.failed, 0, text)
	end)
end)
