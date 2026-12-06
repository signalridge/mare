local t = require("mare.test")
local describe = t.describe
local it = t.it
local expect = t.expect

describe("tools and jobs M1 regressions", function()
	it("bounds ls limit and job_output tail, and reports past-EOF read offsets (#888)", function()
		local host = t.host({ builtins = { "tools", "jobs" } })
		expect.settled(host)
		---@type mare.ToolsService
		local tools = assert(host:get("tools"))

		local base = mare.paths and mare.paths.state or "."
		local work = base .. "/m1-bounds-" .. mare.crypto.random_hex(4)
		mare.fs.mkdir(work)
		local two_lines = work .. "/two.txt"
		local empty_file = work .. "/empty.txt"
		mare.fs.write(two_lines, "alpha\nbeta\n")
		mare.fs.write(empty_file, "")

		for _, bad in ipairs({ 0, -1 }) do
			local ls_res = tools:execute({ id = "ls-" .. bad, name = "ls", arguments = { path = work, limit = bad } }, {})
			expect.truthy(ls_res.is_error, "ls limit=" .. bad .. " must fail")
			expect.match(tostring(ls_res.content), "positive integer")
		end

		local eof = tools:execute({ id = "read-eof", name = "read", arguments = { path = two_lines, offset = 99 } }, {})
		expect.falsy(eof.is_error)
		expect.match(tostring(eof.content), "past end of file")
		expect.match(tostring(eof.content), "2 lines")

		local empty_ok = tools:execute({ id = "read-empty-1", name = "read", arguments = { path = empty_file } }, {})
		expect.falsy(empty_ok.is_error)
		expect.eq(empty_ok.content, "")

		local empty_eof =
			tools:execute({ id = "read-empty-2", name = "read", arguments = { path = empty_file, offset = 2 } }, {})
		expect.falsy(empty_eof.is_error)
		expect.match(tostring(empty_eof.content), "past end of file")

		local jobs = assert(host:get("jobs"))
		local job = assert(jobs:start({
			cmd = "sh",
			args = { "-c", "printf 'one\ntwo\n'" },
			kind = "bash",
			description = "tail bounds probe",
		}))
		for _, bad in ipairs({ 0, -1 }) do
			local missing_jres = tools:execute({
				id = "job-missing-tail-" .. bad,
				name = "job_output",
				arguments = { job_id = "nonexistent", tail = bad },
			}, {})
			expect.truthy(missing_jres.is_error, "job_output missing+tail=" .. bad .. " must fail validation")
			expect.match(tostring(missing_jres.content), "positive integer")
			local jres = tools:execute({
				id = "job-tail-" .. bad,
				name = "job_output",
				arguments = { job_id = job.job_id, tail = bad },
			}, {})
			expect.truthy(jres.is_error, "job_output tail=" .. bad .. " must fail")
			expect.match(tostring(jres.content), "positive integer")
		end
		job.handle:wait({ timeout_ms = 5000 })

		mare.fs.remove(two_lines)
		mare.fs.remove(empty_file)
		mare.fs.remove(work)
		host:dispose()
	end)

	it("reports an accurate directory error instead of concurrent-creation on write/edit (#887)", function()
		local host = t.host({ builtins = { "tools" } })
		expect.settled(host)
		---@type mare.ToolsService
		local tools = assert(host:get("tools"))

		local base = mare.paths and mare.paths.state or "."
		local dir = base .. "/m1-dir-" .. mare.crypto.random_hex(4)
		mare.fs.mkdir(dir)

		local wres = tools:execute({
			id = "write-dir",
			name = "write",
			arguments = { path = dir, content = "oops" },
		}, {})
		expect.truthy(wres.is_error)
		expect.match(tostring(wres.content), "target is a directory")
		expect.falsy(tostring(wres.content):find("created by someone else", 1, true))

		local eres = tools:execute({
			id = "edit-dir",
			name = "edit",
			arguments = { path = dir, old_string = "a", new_string = "b" },
		}, {})
		expect.truthy(eres.is_error)
		expect.match(tostring(eres.content), "target is a directory")

		mare.fs.remove(dir)
		host:dispose()
	end)

	it("caps bash details.output to configured max_bytes (#833)", function()
		local host = t.host({ builtins = { "tools" } })
		expect.settled(host)
		---@type mare.ToolsService
		local tools = assert(host:get("tools"))

		local res = tools:execute({
			id = "bash-cap-833",
			name = "bash",
			arguments = {
				command = "head -c 150000 /dev/zero | tr '\\0' 'x'",
			},
		}, {})
		expect.falsy(res.is_error)
		local details_out = res.details and res.details.output
		expect.truthy(type(details_out) == "string")
		expect.truthy(#details_out < 60000, "expected bounded details.output, got bytes=" .. tostring(#details_out))
		host:dispose()
	end)

	it("strips internal Lua tracebacks from model-facing tool and job failures (#820)", function()
		local host = t.host({ builtins = { "tools", "jobs" } })
		expect.settled(host)
		---@type mare.ToolsService
		local tools = assert(host:get("tools"))
		---@type mare.JobsService
		local jobs = assert(host:get("jobs"))

		local started, jerr = jobs:start({
			cmd = "/nonexistent-mare-cmd-820",
			args = {},
			kind = "bash",
			description = "missing bin 820",
		})
		expect.falsy(started)
		expect.truthy(jerr)
		expect.falsy(tostring(jerr):find("stack traceback", 1, true))
		expect.falsy(tostring(jerr):find("registry.lua:", 1, true))

		tools:register("bad_exec_820", {
			description = "Raise a Lua error inside execute",
			parameters = { type = "object", properties = {} },
			execute = function()
				error("exec boom\nstack traceback:\n\tpreset/plugins/lua/jobs/registry.lua:280: in fn")
			end,
		})
		local res = tools:execute({ id = "exec-820", name = "bad_exec_820", arguments = {} }, {})
		expect.truthy(res.is_error)
		expect.match(tostring(res.content), "exec boom")
		expect.falsy(tostring(res.content):find("stack traceback", 1, true))
		expect.falsy(tostring(res.content):find("registry.lua:280", 1, true))
		host:dispose()
	end)
end)
