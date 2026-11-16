---@meta mare.test
-- LuaLS definitions: spec organization and assertions (`mare.test` / `require("mare.test")`).

---@class mare.test
mare.test = {}

---@class mare.test.expect
mare.test.expect = {}

--- Assert that `actual` equals `expected` (deep structural equality for tables).
---@param actual any
---@param expected any
---@param msg? string
function mare.test.expect.eq(actual, expected, msg) end

--- Assert that `actual` does not equal `unexpected` (deep structural equality for tables).
---@param actual any
---@param unexpected any
---@param msg? string
function mare.test.expect.ne(actual, unexpected, msg) end

--- Assert that `value` is truthy (neither `nil` nor `false`).
---@param value any
---@param msg? string
function mare.test.expect.truthy(value, msg) end

--- Assert that `value` is falsy (`nil` or `false`).
---@param value any
---@param msg? string
function mare.test.expect.falsy(value, msg) end

--- Assert that calling `fn` raises an error, optionally matching Lua pattern `pattern`.
---@param fn fun()
---@param pattern? string
---@param msg? string
function mare.test.expect.error(fn, pattern, msg) end

--- Assert that string `str` matches Lua pattern `pattern`.
---@param str string
---@param pattern string
---@param msg? string
function mare.test.expect.match(str, pattern, msg) end

--- Assert that `value` matches the stored snapshot beside the spec file (`snapshots/<spec_stem>__<name>.snap`).
--- When `name` is omitted, it is derived from the current test case name.
---@param value any
---@param name? string
function mare.test.expect.snapshot(value, name) end

--- Group related spec cases under a named suite (may be nested).
---@param name string
---@param fn fun()
function mare.test.describe(name, fn) end

--- Define a single spec test case. Cases within the same spec file share an isolated file-level Lua environment (use `before_each` / `after_each` to reset shared state).
---@param name string
---@param fn fun()
function mare.test.it(name, fn) end

--- Register a hook that runs before each test case in the current suite and its nested suites.
---@param fn fun()
function mare.test.before_each(fn) end

--- Register a hook that runs after each test case in the current suite and its nested suites.
---@param fn fun()
function mare.test.after_each(fn) end

return mare.test
