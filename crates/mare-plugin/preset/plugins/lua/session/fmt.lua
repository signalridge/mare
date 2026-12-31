-- session.fmt: display-width alignment and English passthrough for non-interactive calls
-- in the `session` plugin.
local T = mare.i18n.bind("session")

local M = {}

function M.en_t(text, vars)
	if not vars then
		return text
	end
	return (
		string.gsub(text, "{(%w+)}", function(name)
			local v = vars[name]
			return v ~= nil and tostring(v) or ("{" .. name .. "}")
		end)
	)
end

function M.translator(connected)
	return connected and T or M.en_t
end

function M.active_translated(connected)
	return connected == true and mare.i18n ~= nil and mare.i18n.locale ~= nil and mare.i18n.locale() ~= "en"
end

--- Translate fixed session service refusal messages for interactive UI display only.
--- Returns the translated string and `true` if a fixed message matched, else `msg, false`.
function M.translate_error(T, err)
	local msg = type(err) == "table" and (err --[[@as table]]).message or tostring(err or "")
	if type(msg) ~= "string" then
		return tostring(msg), false
	end
	local bare = msg:match("^session%.fork failed: (.+)$") or msg
	local exact = {
		["Cannot fork: source has no recorded completed turn"] = T(
			"Cannot fork: source has no recorded completed turn"
		),
		["fork target session has no persisted file"] = T("fork target session has no persisted file"),
		["Cannot fork a damaged read-only view; back up or repair the source first"] = T(
			"Cannot fork a damaged read-only view; back up or repair the source first"
		),
		["Cannot fork safely: invalid base64 image data"] = T("Cannot fork safely: invalid base64 image data"),
		["Cannot fork safely: a source attachment was read from an unbound path"] = T(
			"Cannot fork safely: a source attachment was read from an unbound path"
		),
		["Cannot fork safely: the in-memory image no longer matches its source attachment"] = T(
			"Cannot fork safely: the in-memory image no longer matches its source attachment"
		),
		["Cannot fork safely: verified attachment digest mismatch"] = T(
			"Cannot fork safely: verified attachment digest mismatch"
		),
		["session switch cancelled"] = T("session switch cancelled"),
		["active session changed before switch"] = T("active session changed before switch"),
		["a child agent doesn't resume sessions"] = T("a child agent doesn't resume sessions"),
		["Cannot switch sessions: side requests cannot be cancelled"] = T(
			"Cannot switch sessions: side requests cannot be cancelled"
		),
		["Cannot switch sessions: compaction cannot be cancelled"] = T(
			"Cannot switch sessions: compaction cannot be cancelled"
		),
		["Cannot switch sessions: requests are still stopping; try again"] = T(
			"Cannot switch sessions: requests are still stopping; try again"
		),
		["Cannot switch sessions: side requests did not stop in time"] = T(
			"Cannot switch sessions: side requests did not stop in time"
		),
		["Could not start a new session: the active session changed"] = T(
			"Could not start a new session: the active session changed"
		),
		["Could not start a new session: the previous turn did not stop in time"] = T(
			"Could not start a new session: the previous turn did not stop in time"
		),
	}
	if exact[bare] then
		return exact[bare], true
	end
	local sid = bare:match("^source session `([^`\r\n]+)` has no persisted file$")
	if sid then
		return T("source session `{id}` has no persisted file", { id = sid }), true
	end
	local item = bare:match("^Cannot fork: item is absent from the observed source: (.+)$")
	if item then
		return T("Cannot fork: item is absent from the observed source: {id}", { id = item }), true
	end
	local inv_id = bare:match("^Cannot fork: invalid source identity in (.+)$")
	if inv_id then
		return T("Cannot fork: invalid source identity in {path}", { path = inv_id }), true
	end
	local dup_hdr = bare:match("^Cannot fork: duplicate session header in (.+)$")
	if dup_hdr then
		return T("Cannot fork: duplicate session header in {path}", { path = dup_hdr }), true
	end
	local dup_ent = bare:match("^Cannot fork: duplicate entry in (.+)$")
	if dup_ent then
		return T("Cannot fork: duplicate entry in {path}", { path = dup_ent }), true
	end
	local miss_anc = bare:match("^Cannot fork: missing ancestor in (.+)$")
	if miss_anc then
		return T("Cannot fork: missing ancestor in {path}", { path = miss_anc }), true
	end
	local inv_turn = bare:match("^Cannot fork: invalid completed turn in (.+)$")
	if inv_turn then
		return T("Cannot fork: invalid completed turn in {path}", { path = inv_turn }), true
	end
	local att = bare:match("^Cannot fork safely: missing or invalid attachment (.+)$")
	if att then
		return T("Cannot fork safely: missing or invalid attachment {path}", { path = att }), true
	end
	local fork_rest = bare:match("^Cannot fork: (.+)$")
	if fork_rest then
		return T("Cannot fork: {err}", { err = fork_rest }), true
	end
	return msg, false
end

function M.notify_translated(err, level)
	ui.notify(M.translate_error(M.translator(true), err), level or "warning")
end

--- Pad `s` on the right with spaces to display width `col_w`, keeping at least `min_gap` spaces.
function M.pad_col(s, col_w, min_gap)
	local text = tostring(s or "")
	local w = mare.text.width(text)
	return text .. string.rep(" ", math.max(min_gap or 1, col_w - w))
end

return M
