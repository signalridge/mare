---@meta _
-- LuaLS definitions: generic execution targets (`localhost` and remote executors) (entry: types/mare.lua)

---@alias mare.TargetStatus "idle"|"connecting"|"ready"|"lost"|"closed"
---@alias mare.TargetErrorCode "ENV_OFFLINE"|"ENV_EXECUTOR_MISSING"|"ENV_EXECUTOR_VERSION"|"ENV_LOST"|"ENV_CLOSED"|"ENV_UNSUPPORTED"|"CANCELLED"

---@class (exact) mare.TargetLaunch
---@field argv string[] full launcher argv, ending in the executor invocation
---@field cwd string absolute path on the target (part of the generation)
---@field sandbox? "inherit"|"none" part of the generation (default `"inherit"`)
---@field env? table<string,string> extra env for the launcher process (sensitive); controller env is scrubbed
---@field connect_timeout_ms? number handshake deadline in milliseconds (default 30000)

---@class (exact) mare.TargetShellInfo
---@field path string
---@field kind string

---@class (exact) mare.TargetInfo
---@field os "linux"|"macos"|"windows"|string
---@field arch string
---@field home string
---@field tmp_dir string
---@field path_class "posix"|"windows"
---@field shell mare.TargetShellInfo|nil
---@field executor_version string
---@field protocol integer
---@field methods string[]
---@field sandbox table

---@class mare.TargetFs
local TargetFs = {}
--- Resolve `p` lexically for this target's `path_class` without touching local files or opening a connection.
--- Expands `~` to the target's `home` once known (keeps the last known info after a disconnect); while
--- `home` is unknown, returns a normalized `~` / `~/...` path without joining it under `cwd`. Resolves
--- relative paths against `base` (or the target's `cwd`).
---@param p string
---@param base? string
---@return string
function TargetFs.resolve(p, base) end
--- Inspect `p` on the target. When `strict` is false/omitted, filesystem failures return `nil`;
--- transport failures (`ENV_*`) always return `nil, err, code`.
---@async
---@param p string
---@param opts? {strict?: boolean}
---@return mare.FsStat|nil info, string|nil err, mare.FsErrorKind|mare.TargetErrorCode|nil kind_or_code
function TargetFs.stat(p, opts) end
--- Return whether `p` exists on the target; transport failures (`ENV_*`) return `nil, err, code`.
---@async
---@param p string
---@return boolean|nil exists, string|nil err, mare.TargetErrorCode|nil code
function TargetFs.exists(p) end
--- List directory entries sorted by name on the target.
---@async
---@param p string
---@param opts? {strict?: boolean}
---@return mare.FsListEntries|nil entries, string|nil err, mare.FsErrorKind|mare.TargetErrorCode|nil kind_or_code
function TargetFs.list(p, opts) end
--- Read all bytes of `p` on the target in ranged chunks (up to 32 MiB unless `max_bytes` is set).
---@async
---@param p string
---@param opts? {max_bytes?: integer}
---@return string|nil content, string|nil err, mare.FsErrorKind|mare.TargetErrorCode|nil kind_or_code
function TargetFs.read(p, opts) end
--- Read a 1-based line slice of `p` on the target.
---@async
---@param p string
---@param opts? {offset?: integer, limit?: integer, max_output_bytes?: integer, max_line_bytes?: integer}
---@return mare.FsReadWindow|nil window, string|nil err, mare.FsErrorKind|mare.TargetErrorCode|nil kind_or_code
function TargetFs.read_window(p, opts) end
--- Bounded content sniff for `p` on the target.
---@async
---@param p string
---@return {binary: boolean, kind: string, size: integer, encoding?: "utf-16le"|"utf-16be"}|nil info, string|nil err, mare.FsErrorKind|mare.TargetErrorCode|nil kind_or_code
function TargetFs.sniff(p) end
--- Canonical path (symlinks resolved) on the target.
---@async
---@param p string
---@return string|nil path, string|nil err, mare.FsErrorKind|mare.TargetErrorCode|nil kind_or_code
function TargetFs.realpath(p) end
--- File identity on the target. Exec protocol v1 has no `fs/identity` method, so remote targets
--- return `nil, err, "ENV_UNSUPPORTED"`.
---@async
---@param p string
---@return string|nil identity, string|nil err, mare.TargetErrorCode|nil code
function TargetFs.identity(p) end
--- Write `data` to `p` on the target (up to 32 MiB, sent in 1 MiB chunks).
--- When `atomic` is true and `append` is false, writes to a private sibling temp file and
--- publishes via `fs/rename` with `expected_hash`, `create_new`, `no_follow`, and mode
--- preservation checked by the executor right before the rename.
---@async
---@param p string
---@param data string
---@param opts? {mode?: integer, append?: boolean, atomic?: boolean, create_new?: boolean, expected_hash?: string, capture_snapshot?: boolean}
---@return boolean|nil ok, string|nil err, mare.FsErrorKind|mare.TargetErrorCode|nil kind_or_code
function TargetFs.write(p, data, opts) end
--- Create directory `p` on the target (`recursive` defaults to `true`).
---@async
---@param p string
---@param opts? {recursive?: boolean}
---@return boolean|nil ok, string|nil err, mare.FsErrorKind|mare.TargetErrorCode|nil kind_or_code
function TargetFs.mkdir(p, opts) end
--- Remove file or directory `p` on the target.
---@async
---@param p string
---@param recursive? boolean
---@return boolean|nil ok, string|nil err, mare.FsErrorKind|mare.TargetErrorCode|nil kind_or_code
function TargetFs.remove(p, recursive) end
--- Rename `a` to `b` on the target.
---@async
---@param a string
---@param b string
---@return boolean|nil ok, string|nil err, mare.FsErrorKind|mare.TargetErrorCode|nil kind_or_code
function TargetFs.rename(a, b) end

---@class mare.TargetProc
local TargetProc = {}
--- Run a command to completion on the target. `env` carries explicit overrides only; the
--- controller's environment is never sent. `input` (stdin) is refused with `ENV_UNSUPPORTED` on
--- exec protocol v1. Transport failures (`ENV_OFFLINE`, `ENV_LOST`, ...) return `nil, err, code`.
---@async
---@param opts {cmd: string, args?: string[], cwd?: string, env?: table<string,string>, timeout_ms?: number, kill_grace_ms?: number, cancel?: mare.Token, on_output?: fun(chunk: string), max_output?: integer, stderr?: "pipe"|"merge", spill?: string, spill_prefix?: string}
---@return {code: integer|nil, signal: integer|nil, success: boolean, stdout: string, stderr: string, timed_out: boolean, cancelled: boolean, stop_unconfirmed?: boolean, background_left?: boolean, dropped: integer, spill_incomplete: boolean, spill_unfinished: boolean}|nil result, string|nil err, mare.TargetErrorCode|nil code
function TargetProc.run(opts) end
--- Resolve an executable on the target's `PATH`.
---@async
---@param name string
---@return string|nil path, string|nil err, mare.TargetErrorCode|nil code
function TargetProc.which(name) end
--- Return the target's shell configuration (`mare.ShellConfig` shape) from `TargetInfo.shell`.
---@async
---@param opts? {login?: boolean}
---@return mare.ShellConfig|nil shell, string|nil err, mare.TargetErrorCode|nil code
function TargetProc.shell(opts) end

---@class mare.Target
---@field fs mare.TargetFs `mare.fs` for `localhost()`, remote read subset for `connect()`
---@field proc mare.TargetProc `mare.proc` for `localhost()`, remote `run`/`which`/`shell` for `connect()`
local Target = {}
--- The environment id (`"local"` for `localhost()`).
---@return string
function Target:id() end
--- Whether this target refers to the local machine.
---@return boolean
function Target:is_local() end
--- Fingerprint of the declaration (`"local"` for `localhost()`); unchanged across reconnects.
---@return string
function Target:generation() end
--- Connection epoch (0 before the first remote connection; grows with each new executor process).
---@return integer
function Target:epoch() end
--- Open the connection (idempotent; concurrent opens share one attempt). On a remote target, the
--- launcher itself runs outside the sandbox on the controller, so `open()` is refused when the active
--- exec context has `deny_read` (same rule as `mare.mcp.connect`). Cancelling `opts.cancel` stops
--- waiting without cancelling the shared attempt.
---@async
---@param opts? {cancel?: mare.Token}
---@return mare.TargetInfo|nil info, string|nil err, mare.TargetErrorCode|nil code
function Target:open(opts) end
--- Cached `TargetInfo` while connected (`localhost()` always returns info).
---@return mare.TargetInfo|nil
function Target:info() end
--- Current target status and optional failure message.
---@return mare.TargetStatus status, string|nil err
function Target:status() end
--- Subscribe to subsequent status changes (`fn(status, err)`). Returns a disposer function.
---@param fn fun(status: mare.TargetStatus, err?: string)
---@return fun() dispose
function Target:on_status(fn) end
--- Release this caller-owned handle. The executor stops when the last handle for its
--- `(id, generation)` entry closes; closing one handle does not affect other VMs.
function Target:close() end

--- Generic execution target handles. Inside a tool call with an active sandbox policy, remote
--- `Target.fs` (except `resolve`) and `Target.proc` calls fail with `SANDBOX_UNAVAILABLE`
--- ("remote environment <id> cannot be confined") until remote sandboxing is available.
---@class mare.target
mare.target = {}
--- Return a target handle for this machine (`t.fs == mare.fs` and `t.proc == mare.proc`).
---@return mare.Target
function mare.target.localhost() end
--- Return a caller-owned handle on the process-wide `(id, generation)` registry entry.
--- Does not start the launcher until `:open()` or the first remote operation is called.
--- Call `:close()` from a `ctx:effect` cleanup so the handle does not survive `/reload`.
---@param id string remote id matching `[a-z0-9][a-z0-9-]{0,63}` (cannot be `"local"`)
---@param launch mare.TargetLaunch
---@return mare.Target
function mare.target.connect(id, launch) end
