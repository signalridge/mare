---@meta _
-- GENERATED from types/mare/services/contracts/environments.lua (service `environments`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.EnvironmentsService
local M = {}

--- Return the binding a subagent inherits from this session, or nil when running locally.
---@return {cwd: string, env_id: string, fingerprint: string}|nil
function M:child_binding() end

--- Return the session's current environment binding and target handle (`local` when unbound).
---@return {env_id: string, cwd: string, fingerprint: string, target?: mare.Target, kind?: string, status?: string, missing?: boolean, changed?: boolean}
function M:current() end

--- Declare a remote execution environment for this VM; returns an owner-scoped disposer.
---@param env_id string
---@param decl table<string, any>
---@return fun()
function M:declare(env_id, decl) end

--- List declared environments with their cwd, status, fingerprint, and current flag.
---@return {current: boolean, cwd: string, env_id: string, executor_version?: string, fingerprint: string, kind: string, status: string, [string]: any}[]
function M:list() end

--- Open (if needed, bounded by connect_timeout_ms and optional cancel token) and return the target handle for `env_id` or the current binding.
---@param env_id? string
---@param cancel? mare.Token
---@return mare.Target|nil
---@return string?
---@return string?
function M:resolve(env_id, cancel) end

--- Return the prefetched facts (`info`, `instructions`, `skills`, `status`) for the bound environment.
---@return {info?: mare.TargetInfo, instructions?: table[], skills?: table[], status: string, error?: string, error_code?: string}
function M:snapshot() end

--- Bind the current session to `env_id` (with optional `cwd`) before the first turn.
---@param env_id string
---@param cwd? string
---@return true|nil
---@return string?
function M:use(env_id, cwd) end
