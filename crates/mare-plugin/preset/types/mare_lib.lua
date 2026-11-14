---@meta mare_lib
-- `require("mare_lib")`: small helpers the built-in plugins share (preset/plugins/lua/mare_lib.lua).
-- Any plugin may require it; it only wraps what every plugin already has through `mare`, so it
-- grants nothing a plugin couldn't write itself (SPEC §3.5.1 rule 1). Load it at run time
-- (inside `apply` or later).

---@class mare_lib
local M = {}

--- Tool-call arguments as a table. A parse failure is never silently `{}`: the second value is
--- the error (SPEC §3.6).
---@param raw string|nil JSON text
---@return table args
---@return string|nil err
function M.parse_args(raw) end

--- `try again in 1.5s` / `in 20ms` / `in 2 seconds` in a rate-limit message → milliseconds.
---@param message any
---@return integer|nil
function M.retry_after_from_text(message) end

--- Recursive copy of a table (other values are returned as they are).
---@generic T
---@param t T
---@return T
function M.copy_deep(t) end

--- `p` relative to the working directory when it lies below it, else `p` unchanged.
---@param p string
---@return string
function M.rel(p) end

--- One runtime choice from state.json (the whole table when `key` is nil), `default` when unset.
--- A missing, corrupt or unreadable file is logged through `ctx` (when given), never raised.
---@param ctx mare.Ctx|nil
---@param key? string
---@param default? any
---@return any
function M.load_state(ctx, key, default) end

--- Persist one runtime choice to state.json (not from a child agent). A failure is logged, and
--- with `notify` also shown in the UI.
---@param ctx mare.Ctx
---@param key string
---@param value any
---@param notify? boolean
function M.save_state(ctx, key, value, notify) end

--- Register a system prompt section for a plugin that may apply before `context` or doesn't
--- depend on it: `ctx:with_service("context", ...)` — now if the `context` service is up, and
--- again for each new provider. Withdrawn with that provider and when the caller is disposed.
---@param ctx mare.Ctx
---@param def mare.PromptSection
function M.prompt_section(ctx, def) end

--- The readiness contract's priority bands for `request/prepare` / `request/ready` listeners,
--- higher first (SPEC §3.6 part six); the host runs before all, plugins without a priority after.
---@type {llm: integer, mcp: integer, context: integer}
M.READY_PRIORITY = {}

--- Canonical call/metadata binding for a frozen policy evaluation (not an authorization token).
---@param call table
---@param info? table
---@return string
function M.policy_binding(call, info) end

---@param inbox table
---@return boolean
function M.validate_inbox(inbox) end

return M
