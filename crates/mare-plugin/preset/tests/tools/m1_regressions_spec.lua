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

		local ok_exec = {
			on_state = function()
				return true
			end,
		}

		for _, bad in ipairs({ 0, -1, 1e300 }) do
			local ls_res =
				tools:execute({ id = "ls-" .. bad, name = "ls", arguments = { path = work, limit = bad } }, ok_exec)
			expect.truthy(ls_res.is_error, "ls limit=" .. bad .. " must fail")
			expect.match(tostring(ls_res.content), "positive integer")

			local read_res = tools:execute(
				{ id = "read-" .. bad, name = "read", arguments = { path = two_lines, offset = bad } },
				ok_exec
			)
			expect.truthy(read_res.is_error, "read offset=" .. bad .. " must fail")
			expect.match(tostring(read_res.content), "positive integer")
		end

		local eof =
			tools:execute({ id = "read-eof", name = "read", arguments = { path = two_lines, offset = 99 } }, ok_exec)
		expect.falsy(eof.is_error)
		expect.match(tostring(eof.content), "past end of file")
		expect.match(tostring(eof.content), "2 lines")

		local maxint_read = tools:execute(
			{ id = "read-maxint", name = "read", arguments = { path = two_lines, offset = 2, limit = math.maxinteger } },
			ok_exec
		)
		expect.falsy(maxint_read.is_error)
		expect.eq(maxint_read.content, "2\tbeta")
		expect.eq(maxint_read.details and maxint_read.details.lines, 1)
		expect.falsy(tostring(maxint_read.content):find("lines 2%-", 1, false), tostring(maxint_read.content))

		local empty_ok =
			tools:execute({ id = "read-empty-1", name = "read", arguments = { path = empty_file } }, ok_exec)
		expect.falsy(empty_ok.is_error)
		expect.eq(empty_ok.content, "")

		local empty_eof = tools:execute(
			{ id = "read-empty-2", name = "read", arguments = { path = empty_file, offset = 2 } },
			ok_exec
		)
		expect.falsy(empty_eof.is_error)
		expect.match(tostring(empty_eof.content), "past end of file")

		local jobs = assert(host:get("jobs"))
		local job = assert(jobs:start({
			cmd = "sh",
			args = { "-c", "printf 'one\ntwo\n'" },
			kind = "bash",
			description = "tail bounds probe",
		}))
		for _, bad in ipairs({ 0, -1, 1e300 }) do
			local missing_jres = tools:execute({
				id = "job-missing-tail-" .. bad,
				name = "job_output",
				arguments = { job_id = "nonexistent", tail = bad },
			}, ok_exec)
			expect.truthy(missing_jres.is_error, "job_output missing+tail=" .. bad .. " must fail validation")
			expect.match(tostring(missing_jres.content), "positive integer")
			local jres = tools:execute({
				id = "job-tail-" .. bad,
				name = "job_output",
				arguments = { job_id = job.job_id, tail = bad },
			}, ok_exec)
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

		local ok_exec = {
			on_state = function()
				return true
			end,
		}
		local wres = tools:execute({
			id = "write-dir",
			name = "write",
			arguments = { path = dir, content = "oops" },
		}, ok_exec)
		expect.truthy(wres.is_error)
		expect.match(tostring(wres.content), "target is a directory")
		expect.falsy(tostring(wres.content):find("created by someone else", 1, true))

		local eres = tools:execute({
			id = "edit-dir",
			name = "edit",
			arguments = { path = dir, old_string = "a", new_string = "b" },
		}, ok_exec)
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
		}, {
			on_state = function()
				return true
			end,
		})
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
		local res = tools:execute({ id = "exec-820", name = "bad_exec_820", arguments = {} }, {
			on_state = function()
				return true
			end,
		})
		expect.truthy(res.is_error)
		expect.match(tostring(res.content), "exec boom")
		expect.falsy(tostring(res.content):find("stack traceback", 1, true))
		expect.falsy(tostring(res.content):find("registry.lua:280", 1, true))
		host:dispose()
	end)

	it("sanitizes output_schema compile and request/prepare errors without leaking Lua tracebacks (#820)", function()
		local host = t.host({
			builtins = { "agent", "llm", "session", "tools" },
			config = {
				llm = {
					default = "faux/echo",
					providers = { faux = true },
				},
			},
		})
		expect.settled(host)
		---@type mare.AgentService
		local agent = assert(host:get("agent"))
		local lib = require("mare_lib")

		local ok_schema, schema_err = pcall(function()
			return agent:prompt("hello", { output_schema = { type = 123 } })
		end)
		expect.falsy(ok_schema)
		local schema_msg = tostring(schema_err)
		expect.match(schema_msg, "invalid output_schema")
		expect.falsy(schema_msg:find("stack traceback", 1, true), schema_msg)
		expect.falsy(schema_msg:find("%.lua:%d+:"), schema_msg)

		host:load({
			name = "prep-boom-probe",
			apply = function(ctx)
				ctx:on("request/prepare", function()
					error("prepare boom\nstack traceback:\n\tpreset/plugins/lua/agent/loop_preflight.lua:75: in fn")
				end)
			end,
		})
		expect.settled(host)
		local prep_started = agent:prompt("hello")
		local prep_res = type(prep_started) == "table" and prep_started.turn_id and agent:wait(prep_started.turn_id)
			or prep_started
		local prep_msg = lib.error_message(type(prep_res) == "table" and prep_res.error or nil) or ""
		expect.match(prep_msg, "prepare boom")
		expect.falsy(prep_msg:find("stack traceback", 1, true), prep_msg)
		expect.falsy(prep_msg:find("%.lua:%d+:"), prep_msg)

		local st_err = lib.structured_error(
			"prepare boom\nstack traceback:\n\tpreset/plugins/lua/agent/loop_preflight.lua:80: in fn",
			"error"
		)
		expect.truthy(st_err)
		expect.eq(st_err.code, "error")
		expect.match(st_err.message, "prepare boom")
		expect.falsy(st_err.message:find("stack traceback", 1, true), st_err.message)
		expect.falsy(st_err.message:find("%.lua:%d+:"), st_err.message)

		host:dispose()
	end)

	it("includes dropped bytes and spill notes when ring buffer drops head below max_bytes (#833)", function()
		local host = t.host({
			builtins = { "tools" },
			config = {
				tools = { max_bytes = 3 * 1024 * 1024, max_lines = 200 },
			},
		})
		expect.settled(host)
		---@type mare.ToolsService
		local tools = assert(host:get("tools"))

		local res = tools:execute({
			id = "bash-dropped-tail-833",
			name = "bash",
			arguments = {
				command = "head -c 2000000 /dev/zero | tr '\\0' 'a'",
			},
		}, {
			on_state = function()
				return true
			end,
		})
		expect.falsy(res.is_error)
		local details_out = tostring(res.details and res.details.output or "")
		expect.match(details_out, "bytes omitted")
		expect.match(details_out, "%[full output:")
		host:dispose()
	end)

	-- The wire rule: codex-rs/codex-mcp/src/mcp/mod.rs:660 (Responses API tool names match ^[a-zA-Z0-9_-]+$).
	it("rejects tool names outside ^[A-Za-z0-9_-]+$ for Lua callers, as for RPC callers (#1150)", function()
		local host = t.host({ builtins = { "tools" } })
		expect.settled(host)
		---@type mare.ToolsService
		local tools = assert(host:get("tools"))
		local function register(name)
			return tools:register(name, {
				description = "name probe",
				parameters = { type = "object", properties = {} },
				execute = function()
					return { content = "ok" }
				end,
			})
		end

		-- control: a conforming name registers and is visible
		local ok_valid, valid_err = pcall(function()
			return register("valid_name-1150")
		end)
		expect.truthy(ok_valid, "valid name must register: " .. tostring(valid_err))
		expect.truthy(tools:get("valid_name-1150"), "valid name must be listed")

		local accepted = {}
		for _, bad in ipairs({ "tag.text", "unsafe/name secret" }) do
			local ok_bad = pcall(function()
				return register(bad)
			end)
			if ok_bad or tools:get(bad) then
				accepted[#accepted + 1] = bad
			end
		end
		expect.eq(#accepted, 0, "tools.register accepted invalid names: " .. table.concat(accepted, ", "))
		host:dispose()
	end)
end)
