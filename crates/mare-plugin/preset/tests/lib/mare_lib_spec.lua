local describe = mare.test.describe
local it = mare.test.it
local expect = mare.test.expect
local lib = require("mare_lib")

describe("mare_lib", function()
	describe("parse_args", function()
		it("parses valid JSON objects", function()
			local args, err = lib.parse_args('{"path":"foo.txt","count":3}')
			expect.falsy(err)
			expect.eq(args, { path = "foo.txt", count = 3 })
		end)

		it("returns nil and an error on nil or empty input", function()
			local args, err = lib.parse_args(nil)
			expect.eq(args, nil)
			expect.truthy(err)
			expect.match(tostring(err), "missing or empty JSON")
		end)

		it("returns nil and an error instead of silently returning {}", function()
			local args, err = lib.parse_args("{not json")
			expect.eq(args, nil)
			expect.truthy(err)
		end)
	end)

	describe("retry_after_from_text", function()
		it("parses seconds, milliseconds, and fractional seconds", function()
			expect.eq(lib.retry_after_from_text("try again in 1.5s"), 1500)
			expect.eq(lib.retry_after_from_text("try again in 20ms"), 20)
			expect.eq(lib.retry_after_from_text("try again in 2 seconds"), 2000)
		end)

		it("returns nil for non-matching or non-string inputs", function()
			expect.eq(lib.retry_after_from_text("no delay here"), nil)
			expect.eq(lib.retry_after_from_text(nil), nil)
		end)
	end)

	describe("copy_deep", function()
		it("clones nested tables without sharing references", function()
			local orig = { a = { b = { 1, 2 } }, c = "x" }
			local cloned = lib.copy_deep(orig)
			expect.eq(cloned, orig)
			cloned.a.b[1] = 99
			expect.eq(orig.a.b[1], 1)
		end)
	end)

	describe("truncate_utf8", function()
		it("never splits multi-byte UTF-8 characters", function()
			local text = string.rep("a", 10) .. "中文测试"
			local out, truncated = lib.truncate_utf8(text, { max_bytes = 12 })
			expect.truthy(truncated)
			expect.truthy(utf8.len(out) ~= nil)
		end)

		it("returns input unchanged when within limits", function()
			local out, truncated = lib.truncate_utf8("hello", { max_bytes = 20 })
			expect.falsy(truncated)
			expect.eq(out, "hello")
		end)
	end)

	describe("clean_error", function()
		it("strips runtime error, stack traceback, and Lua file:line prefixes", function()
			expect.eq(lib.clean_error(nil), "")
			expect.eq(
				lib.clean_error(
					'runtime error: runtime error: [string "preset/plugins/foo.lua"]:42: File not found: x\nstack traceback:\n\t[C]: in ?'
				),
				"File not found: x"
			)
			expect.eq(lib.clean_error("...ins/lua/web/tools.lua:83: assertion failed!"), "assertion failed!")
			expect.eq(
				lib.clean_error("C:\\repo\\tools\\file_tools.lua:169: File not found: a.txt"),
				"File not found: a.txt"
			)
			expect.eq(lib.clean_error("core/require:12: module 'nope' not found"), "module 'nope' not found")
			expect.eq(
				lib.clean_error({
					code = "denied",
					message = "runtime error: builtin/subagent.lua:10: blocked\nstack traceback:\n\tx",
				}),
				"blocked"
			)
			expect.eq(
				lib.clean_error(
					mare.error("invalid_result", "runtime error: preset/foo.lua:1: bad\nstack traceback:\n\tx")
				),
				"invalid_result: bad"
			)
			expect.eq(
				lib.clean_error("test:15: runtime error: preset/plugins/fake.lua:42: leaf exploded"),
				"leaf exploded"
			)
		end)

		it("preserves non-Lua host:port and source file:line messages", function()
			expect.eq(lib.clean_error("localhost:11434: connection refused"), "localhost:11434: connection refused")
			expect.eq(
				lib.clean_error("http://127.0.0.1:1234/v1/models: timeout"),
				"http://127.0.0.1:1234/v1/models: timeout"
			)
			expect.eq(lib.clean_error("src/main.rs:42: expected `;`"), "src/main.rs:42: expected `;`")
		end)
	end)

	describe("validate_positive_int", function()
		it("accepts nil and positive integers while rejecting zero, negatives, floats, and NaN", function()
			expect.eq(lib.validate_positive_int("read", "offset", nil), nil)
			expect.eq(lib.validate_positive_int("read", "offset", 1), nil)
			expect.eq(lib.validate_positive_int("ls", "limit", 50), nil)
			for _, bad in ipairs({ 0, -1, 1.5, "10", math.huge, -math.huge, 0 / 0, 1e20, 1e300, -1e300 }) do
				local res = lib.validate_positive_int("ls", "limit", bad)
				expect.truthy(type(res) == "table" and res.is_error == true)
				expect.match(tostring(res.content), "positive integer")
			end
		end)
	end)
end)
