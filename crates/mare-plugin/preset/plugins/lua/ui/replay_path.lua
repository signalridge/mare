-- ui.replay_path: which session entries lie on the current branch, for the `session/loaded`
-- replay; part of the `ui` plugin (plugins/ui.lua), loaded at the start of its apply.
-- The unexpanded entry list holds every branch (/tree and /rewind abandon a branch, they do
-- not delete it). Custom and ui/card records name the tree entry they followed
-- (`at_entry_id` / `after_entry_id`); one that followed an off-path entry belongs to an
-- abandoned branch and is not redrawn. Same parent walk as session.history `path_to`; this
-- does not call `session:path_to`, which forces `ensure_full()` (a full expand) on every resume.
-- Change both walks together.
local TREE = { message = true, compaction = true, branch_summary = true }

---@param entries table[] session:entries({ expand = false })
---@param leaf string|nil session:leaf()
return function(entries, leaf)
	local by_id = {}
	for _, e in ipairs(entries) do
		if TREE[e.type] and e.entry_id then
			by_id[e.entry_id] = e
		end
	end
	local on_path, seen = {}, {}
	local cur = leaf and by_id[leaf]
	while cur and not seen[cur] do
		seen[cur] = true
		on_path[cur.entry_id] = true
		cur = cur.parent_entry_id and by_id[cur.parent_entry_id]
	end
	return {
		on_path = function(id)
			return id ~= nil and on_path[id] == true
		end,
		-- false/nil (before the first message) or an id this list does not hold stays visible
		visible = function(id)
			return not (id and by_id[id]) or on_path[id] == true
		end,
	}
end
