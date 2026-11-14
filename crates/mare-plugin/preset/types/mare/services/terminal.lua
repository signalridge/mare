---@meta _

---@alias mare.TerminalSignal "SIGINT"|"SIGTERM"|"SIGKILL"|"SIGTSTP"|"SIGHUP"
---@alias mare.TerminalStatus "running"|"exited"

---@class mare.TerminalOpenOpts
---@field name? string Optional unique session name within this owner's active terminals.
---@field cmd? string Executable or shell to launch (defaults to user shell).
---@field args? string[] Arguments passed to `cmd`.
---@field cwd? string Working directory (defaults to `mare.cwd`).
---@field env? table<string, string> Extra environment variables.
---@field cols? integer Initial terminal columns (1..500, default 80).
---@field rows? integer Initial terminal rows (1..200, default 24).
---@field buffer_bytes? integer Bounded output ring buffer in bytes.
---@field scrollback_lines? integer Bounded VT scrollback line count.
---@field emulate? boolean Enable VT emulation (default true).

---@class mare.TerminalSendOpts
---@field session_id string Owned terminal session ID.
---@field text? string Input bytes/text to write (<= 16384 bytes).
---@field submit? boolean Append newline when true (default false).
---@field wait_ms? integer Optional bounded wait for output/exit (0..60000).
---@field max_bytes? integer Maximum output bytes to return.
---@field screen? boolean Include rendered VT screen text when true.

---@class mare.TerminalReadOpts
---@field session_id string Owned terminal session ID.
---@field offset? integer Line offset counting back from newest lines (VT page mode).
---@field count? integer Maximum lines to return (VT page mode).
---@field cursor? integer Monotonic byte offset from start of stream (incremental mode).
---@field max_bytes? integer Maximum bytes to return.
---@field screen? boolean Include rendered VT screen text when true.
---@field wait_ms? integer Optional bounded wait for output/exit (0..60000).

---@class mare.TerminalSignalOpts
---@field session_id string Owned terminal session ID.
---@field signal mare.TerminalSignal Signal to deliver to the verified foreground group.

---@class mare.TerminalResizeOpts
---@field session_id string Owned terminal session ID.
---@field cols integer New terminal columns.
---@field rows integer New terminal rows.

---@class mare.TerminalCloseOpts
---@field session_id string Owned terminal session ID.
---@field grace_ms? integer Graceful wait before escalating to SIGKILL.

---@class mare.TerminalSessionSnapshot
---@field session_id string
---@field name? string
---@field pid? integer
---@field cols integer
---@field rows integer
---@field status mare.TerminalStatus
---@field exit_code? integer
---@field exit_signal? integer
---@field command_exit_code? integer
---@field cursor integer
---@field truncated boolean
---@field screen? string
---@field view_truncated? boolean
---@field alternate_screen? boolean
---@field prompt_generation? integer

---@class mare.TerminalSendResult: mare.TerminalSessionSnapshot
---@field output string
---@field next_cursor integer
---@field timed_out boolean

---@class mare.TerminalReadResult: mare.TerminalSessionSnapshot
---@field text string
---@field total_lines integer
---@field line_begin integer
---@field line_end integer
---@field next_cursor integer

---@class mare.TerminalSignalResult
---@field session_id string
---@field signal mare.TerminalSignal
---@field target_pgid integer
---@field delivered boolean

---@class mare.TerminalResizeResult
---@field session_id string
---@field cols integer
---@field rows integer
---@field ok boolean

---@class mare.TerminalCloseResult
---@field session_id string
---@field stopped boolean
---@field stop_unconfirmed boolean
---@field exit_code? integer
---@field exit_signal? integer

---@class mare.TerminalService
local Terminal = {}

---@param opts? mare.TerminalOpenOpts
---@return mare.TerminalSessionSnapshot
function Terminal:open(opts) end

---@async
---@param opts mare.TerminalSendOpts
---@return mare.TerminalSendResult
function Terminal:send(opts) end

---@async
---@param opts mare.TerminalReadOpts
---@return mare.TerminalReadResult
function Terminal:read(opts) end

---@param opts mare.TerminalSignalOpts
---@return mare.TerminalSignalResult
function Terminal:signal(opts) end

---@param opts mare.TerminalResizeOpts
---@return mare.TerminalResizeResult
function Terminal:resize(opts) end

---@async
---@param opts mare.TerminalCloseOpts
---@return mare.TerminalCloseResult
function Terminal:close(opts) end

---@return mare.TerminalSessionSnapshot[]
function Terminal:list() end
