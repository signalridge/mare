-- mare.test: public spec organization and assertion helpers.
-- Available on `mare.test` and via `require("mare.test")`.
-- Returns (public_api, run_spec); the host stores `run_spec` in the Lua registry
-- so normal runtime callers only see the pure public functions.

local active_suite = nil

local function format_value(v, depth, seen)
	depth = depth or 0
	local t = type(v)
	if t == "string" then
		return string.format("%q", v)
	elseif t ~= "table" then
		return tostring(v)
	end
	if seen and seen[v] then
		return "<cycle>"
	end
	if depth >= 4 then
		return "{...}"
	end
	seen = seen or {}
	seen[v] = true
	local parts = {}
	local n = #v
	local used = {}
	for i = 1, n do
		used[i] = true
		parts[#parts + 1] = format_value(v[i], depth + 1, seen)
	end
	local keys = {}
	for k in pairs(v) do
		if not used[k] then
			keys[#keys + 1] = k
		end
	end
	table.sort(keys, function(a, b)
		return tostring(a) < tostring(b)
	end)
	for _, k in ipairs(keys) do
		local ks = (type(k) == "string" and k:match("^[%a_][%w_]*$")) and k
			or ("[" .. format_value(k, depth + 1, seen) .. "]")
		parts[#parts + 1] = ks .. " = " .. format_value(v[k], depth + 1, seen)
	end
	seen[v] = nil
	return "{ " .. table.concat(parts, ", ") .. " }"
end

local function is_json_array(t)
	return mare ~= nil
		and type(mare.json) == "table"
		and type(mare.json.is_array) == "function"
		and mare.json.is_array(t)
end

local function deep_eq(a, b, seen)
	if type(a) ~= "table" or type(b) ~= "table" then
		return a == b
	end
	if rawequal(a, b) then
		return true
	end
	if next(a) == nil and next(b) == nil then
		return is_json_array(a) == is_json_array(b)
	end
	seen = seen or {}
	local pair = seen[a]
	if pair and pair[b] then
		return true
	end
	seen[a] = seen[a] or {}
	seen[a][b] = true
	for k, va in next, a do
		local vb = rawget(b, k)
		if vb == nil or not deep_eq(va, vb, seen) then
			return false
		end
	end
	for k in next, b do
		if rawget(a, k) == nil then
			return false
		end
	end
	return true
end

local function fail_prefix(msg)
	if msg ~= nil and msg ~= "" then
		return tostring(msg) .. ": "
	end
	return ""
end

local expect = {}

function expect.eq(actual, expected, msg)
	if not deep_eq(actual, expected) then
		error(fail_prefix(msg) .. "expected " .. format_value(expected) .. ", got " .. format_value(actual), 2)
	end
end

function expect.ne(actual, unexpected, msg)
	if deep_eq(actual, unexpected) then
		error(fail_prefix(msg) .. "expected value not equal to " .. format_value(unexpected), 2)
	end
end

function expect.truthy(value, msg)
	if not value then
		error(fail_prefix(msg) .. "expected truthy value, got " .. format_value(value), 2)
	end
end

function expect.falsy(value, msg)
	if value then
		error(fail_prefix(msg) .. "expected falsy value, got " .. format_value(value), 2)
	end
end

function expect.error(fn, pattern, msg)
	if type(fn) ~= "function" then
		error("expect.error(fn, pattern?, msg?): fn must be a function", 2)
	end
	local ok, err = pcall(fn)
	if ok then
		error(fail_prefix(msg) .. "expected function to error, but it succeeded", 2)
	end
	if pattern ~= nil then
		if type(pattern) ~= "string" then
			error("expect.error(fn, pattern?, msg?): pattern must be a string", 2)
		end
		local s = tostring(err)
		if not string.find(s, pattern) then
			error(
				fail_prefix(msg) .. "expected error matching " .. format_value(pattern) .. ", got " .. format_value(s),
				2
			)
		end
	end
end

function expect.match(str, pattern, msg)
	if type(str) ~= "string" then
		error(fail_prefix(msg) .. "expected string, got " .. type(str), 2)
	end
	if type(pattern) ~= "string" then
		error("expect.match(str, pattern, msg?): pattern must be a string", 2)
	end
	if not string.find(str, pattern) then
		error(fail_prefix(msg) .. "expected " .. format_value(str) .. " to match " .. format_value(pattern), 2)
	end
end

local function require_active(api_name)
	if not active_suite then
		error("mare.test." .. api_name .. "() can only be called while running a spec", 3)
	end
	return active_suite
end

local function describe(name, fn)
	if type(name) ~= "string" then
		error("mare.test.describe(name, fn): name must be a string", 2)
	end
	if type(fn) ~= "function" then
		error("mare.test.describe(name, fn): fn must be a function", 2)
	end
	local parent = require_active("describe")
	local child = {
		name = name,
		tests = {},
		children = {},
		before_each = {},
		after_each = {},
	}
	parent.children[#parent.children + 1] = child
	active_suite = child
	local ok, err = pcall(fn)
	active_suite = parent
	if not ok then
		error(err, 0)
	end
end

local function it(name, fn)
	if type(name) ~= "string" then
		error("mare.test.it(name, fn): name must be a string", 2)
	end
	if type(fn) ~= "function" then
		error("mare.test.it(name, fn): fn must be a function", 2)
	end
	local suite = require_active("it")
	suite.tests[#suite.tests + 1] = { name = name, fn = fn }
end

local function before_each(fn)
	if type(fn) ~= "function" then
		error("mare.test.before_each(fn): fn must be a function", 2)
	end
	local suite = require_active("before_each")
	suite.before_each[#suite.before_each + 1] = fn
end

local function after_each(fn)
	if type(fn) ~= "function" then
		error("mare.test.after_each(fn): fn must be a function", 2)
	end
	local suite = require_active("after_each")
	suite.after_each[#suite.after_each + 1] = fn
end

local function traceback_handler(err)
	if debug and type(debug.traceback) == "function" then
		return debug.traceback(tostring(err), 2)
	end
	return tostring(err)
end

local function run_suite(suite, prefix, inherited_before, inherited_after, results)
	local befores = {}
	for _, fn in ipairs(inherited_before) do
		befores[#befores + 1] = fn
	end
	for _, fn in ipairs(suite.before_each) do
		befores[#befores + 1] = fn
	end

	local afters = {}
	for _, fn in ipairs(suite.after_each) do
		afters[#afters + 1] = fn
	end
	for _, fn in ipairs(inherited_after) do
		afters[#afters + 1] = fn
	end

	local suite_prefix = prefix == "" and suite.name or (suite.name == "" and prefix or (prefix .. " > " .. suite.name))

	for _, test_case in ipairs(suite.tests) do
		results.total = results.total + 1
		local full_name = suite_prefix == "" and test_case.name or (suite_prefix .. " > " .. test_case.name)
		local ok = true
		local err_msg = nil

		for _, hook in ipairs(befores) do
			local h_ok, h_err = xpcall(hook, traceback_handler)
			if not h_ok then
				ok = false
				err_msg = h_err
				break
			end
		end

		if ok then
			local t_ok, t_err = xpcall(test_case.fn, traceback_handler)
			if not t_ok then
				ok = false
				err_msg = t_err
			end
		end

		for _, hook in ipairs(afters) do
			local a_ok, a_err = xpcall(hook, traceback_handler)
			if not a_ok then
				if ok then
					ok = false
					err_msg = a_err
				else
					err_msg = tostring(err_msg) .. "\n(after_each error: " .. tostring(a_err) .. ")"
				end
			end
		end

		if ok then
			results.passed = results.passed + 1
		else
			results.failures[#results.failures + 1] = {
				name = full_name,
				error = tostring(err_msg),
			}
		end
	end

	for _, child in ipairs(suite.children) do
		run_suite(child, suite_prefix, befores, afters, results)
	end
end

local function run_spec(chunk_fn)
	local root = {
		name = "",
		tests = {},
		children = {},
		before_each = {},
		after_each = {},
	}
	local prev = active_suite
	active_suite = root
	local load_ok, load_err = xpcall(chunk_fn, traceback_handler)
	active_suite = prev

	if not load_ok then
		return {
			total = 0,
			passed = 0,
			failures = {
				{
					name = "<spec>",
					error = tostring(load_err),
				},
			},
		}
	end

	local results = {
		total = 0,
		passed = 0,
		failures = {},
	}
	run_suite(root, "", {}, {}, results)
	return results
end

local M = {
	describe = describe,
	it = it,
	before_each = before_each,
	after_each = after_each,
	expect = expect,
}

return M, run_spec
