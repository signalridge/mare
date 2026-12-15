-- Tool-result `error_code` spellings owned by the `tools` service.
-- Exported `mare.ToolResult.error_code` stays unqualified (`"binary_file"`), while trace
-- metadata emitted through `mare.exec.record` qualifies owned codes as `"tools.<code...>"`.
local ENTRIES = {
	FS_GUARD = "fs_guard",
	BINARY_FILE = "binary_file",
	NOT_TEXT = "not_text",
	AMBIGUOUS_EDIT = "ambiguous_edit",
	EDIT_NOT_FOUND = "edit_not_found",
	EDIT_EMPTY_OLD = "edit_empty_old",
	EDIT_NO_CHANGE = "edit_no_change",
	EDIT_WHITESPACE_ONLY = "edit_whitespace_only",
	TOOL_TIMEOUT = "tool_timeout",
	PRESENTATION_FAILED = "presentation_failed",
	TOOL_RESULT_FAILED = "tool_result_failed",
	POSTPROCESSING_FAILED = "postprocessing_failed",
	EXECUTION_ERROR = "execution_error",
}

local OWNED = {}
local M = {}
for key, code in pairs(ENTRIES) do
	M[key] = code
	OWNED[code] = true
end

function M.is_owned(code)
	return type(code) == "string" and OWNED[code] == true
end

function M.table()
	local copy = {}
	for key, code in pairs(ENTRIES) do
		copy[key] = code
	end
	return copy
end

function M.qualify(code)
	if type(code) ~= "string" then
		return nil
	end
	if OWNED[code] then
		return "tools." .. code
	end
	return code
end

return M
