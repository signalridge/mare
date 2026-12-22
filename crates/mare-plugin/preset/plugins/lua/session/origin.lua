-- session.origin: what created a session, recorded once in its header (`origin`), and which
-- origins the interactive UI continues and lists by default. Codex likewise records each
-- session's source and limits TUI resume / `--last` to some sources unless asked
-- (codex-rs/tui/src/lib.rs:763-771, 925-940), while `codex exec resume` matches every source
-- (codex-rs/exec/src/lib.rs:2443-2450). Codex also counts its IDE extension as interactive; the
-- mare TUI keeps only its own sessions, so editor clients (`mare acp`) and RPC clients (including
-- `mare --web`) are hidden too (issue #1164). Part of the `session` plugin.
local M = {}

local BY_MODE = { tui = "tui", print = "headless", json = "headless", rpc = "rpc", acp = "acp" }

--- the `origin` a new session's header records: the frontend of this process (nil in a child
--- agent, whose session is told apart by where it is stored)
function M.current()
	return BY_MODE[mare.mode]
end

--- the `origin` filter of an index listing: the interactive UI shows sessions started there
--- (and older ones that recorded no origin) unless `all` asks for every origin; other
--- frontends match every origin (nil)
function M.filter(all)
	if mare.mode == "tui" and not all then
		return { "tui", "" }
	end
	return nil
end

--- whether a session header passes `M.filter(all)`: the same test without the index
function M.listed(header, all)
	local o = type(header) == "table" and header.origin or nil
	return M.filter(all) == nil or o == nil or o == "tui"
end

return M
