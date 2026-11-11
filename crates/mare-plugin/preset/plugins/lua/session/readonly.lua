-- Read-only view of a session (SPEC §3.6): chosen when the file is locked by another process or
-- damaged. Nothing is written — the conversation goes on in memory only — and tools with side
-- effects are refused with a result that names /fork. Loaded the first time a view is opened.
return function()
	local M = {}

	--- the one notice when a view opens (the status bar keeps a `read-only` badge meanwhile)
	M.notice = "read-only view — nothing is saved; tools with side effects won't run; "
		.. "/fork to continue in a new session"

	local refusal = "this session is open as a read-only view (nothing is saved), so tools with side effects "
		.. "don't run here; the user can /fork to continue in a new session where they do"

	--- tool/before vote: deny a call that isn't side-effect free (read-only tools still run)
	function M.vote(info)
		if (info and info.side_effect or "external") ~= "read" then
			return { decision = "deny", reason = refusal }
		end
		return nil
	end

	return M
end
