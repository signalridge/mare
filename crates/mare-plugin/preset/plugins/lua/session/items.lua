-- session.items: the `session.list_items` query: the messages, tool calls, compactions and
-- requested custom records of a branch as one ordered, pageable list;
-- part of the `session` plugin (plugins/session.lua), loaded by session.queries.
return function(D)
	local ctx, S, session = D.ctx, D.S, D.session

	local ITEM_TYPES = {
		user_message = true,
		assistant_message = true,
		tool_call = true,
		custom = true,
		compaction = true,
		record = true,
	}
	local EXPECTED_TYPES = "user_message, assistant_message, tool_call, custom, compaction, or record"

	--- An optional array of strings as a set plus its canonical cursor-scope key.
	local function string_set(values, field, check)
		if values == nil then
			return nil, ""
		end
		if type(values) ~= "table" then
			require("mare_lib").fail("invalid_arguments", field .. " must be an array of strings")
		end
		local set, sorted = {}, {}
		for _, value in ipairs(values) do
			check(value)
			if not set[value] then
				set[value] = true
				sorted[#sorted + 1] = value
			end
		end
		table.sort(sorted)
		return set, table.concat(sorted, "\0")
	end

	--- The branch's journal entries in reading order. Records are not on the tree path, so on the
	--- current branch each requested one is placed right after the entry it was written at.
	local function ordered_entries(branch, kinds)
		if branch == "all" then
			return S.list
		end
		local path = S.leaf and D.history.path_to(S.leaf) or {}
		if not kinds then
			return path
		end
		local anchored = {}
		for _, e in ipairs(D.history.events_for(S.leaf)) do
			if e.type == "custom" and kinds[e.kind] then
				local at = anchored[e.at_entry_id] or {}
				at[#at + 1] = e
				anchored[e.at_entry_id] = at
			end
		end
		local out = {}
		local function push_anchored(entry_id)
			for _, e in ipairs(anchored[entry_id] or {}) do
				out[#out + 1] = e
			end
		end
		push_anchored(false) -- written before the first message
		for _, e in ipairs(path) do
			out[#out + 1] = e
			push_anchored(e.entry_id)
		end
		return out
	end

	local function compaction_item(e)
		return {
			item_id = e.entry_id,
			entry_id = e.entry_id,
			parent_entry_id = e.parent_entry_id,
			type = "compaction",
			summary = e.summary,
			tokens_before = e.tokens_before,
			tokens_after = e.tokens_after,
		}
	end

	local function record_item(e)
		return {
			item_id = e.entry_id,
			entry_id = e.entry_id,
			type = "record",
			kind = e.kind,
			data = e.data,
			at_entry_id = e.at_entry_id or nil,
		}
	end

	--- Entries as items, in entry order. Like a message, a record written without an entry id
	--- has nothing to be addressed by and is not an item.
	local function items_of(entries, kinds)
		local message_items = mare.store.project_items(mare.json.array(entries))
		local out, next_message = {}, 1
		for _, e in ipairs(entries) do
			if e.type == "message" then
				while message_items[next_message] and message_items[next_message].entry_id == e.entry_id do
					out[#out + 1] = message_items[next_message]
					next_message = next_message + 1
				end
			elseif e.type == "compaction" then
				out[#out + 1] = compaction_item(e)
			elseif e.type == "custom" and kinds and kinds[e.kind] and e.entry_id and D.record_listed(e) then
				out[#out + 1] = record_item(e)
			end
		end
		return out
	end

	function session.list_items(_, _, opts)
		local lib = require("mare_lib")
		if opts ~= nil and type(opts) ~= "table" then
			lib.fail("invalid_arguments", "session.list_items options must be a table")
		end
		opts = opts or {}
		local branch = opts.branch or "all"
		if branch ~= "current" and branch ~= "all" then
			lib.fail("invalid_arguments", "branch must be `current` or `all`")
		end
		local direction = opts.direction or "asc"
		if direction ~= "asc" and direction ~= "desc" then
			lib.fail("invalid_arguments", "direction must be `asc` or `desc`")
		end
		local types, types_key = string_set(opts.types, "types", function(t)
			if type(t) ~= "string" or not ITEM_TYPES[t] then
				lib.fail(
					"invalid_arguments",
					("invalid session item type `%s` (expected %s)"):format(tostring(t), EXPECTED_TYPES)
				)
			end
		end)
		local kinds, kinds_key = string_set(opts.record_kinds, "record_kinds", function(kind)
			if type(kind) ~= "string" or kind == "" then
				lib.fail("invalid_arguments", "record_kinds must hold non-empty strings")
			end
		end)
		D.history.ensure_full()
		local entries = mare.projection.project(
			ordered_entries(branch, kinds),
			{ preserve_invalid = true, schema = "journal_entry" }
		)
		local items = items_of(entries, kinds)
		local out = {}
		local start_i, stop_i, step_i = 1, #items, 1
		if direction == "desc" then
			start_i, stop_i, step_i = #items, 1, -1
		end
		for i = start_i, stop_i, step_i do
			local item = items[i]
			if not types or types[item.type] then
				out[#out + 1] = item
			end
		end
		local res = D.page(
			"session.list_items",
			opts,
			out,
			D.anchor_page_spec(
				{
					session_id = S.id or false,
					epoch = ctx.kernel:session_epoch(),
					branch = branch,
					direction = direction,
					types = types_key,
					record_kinds = kinds_key,
					-- Appends only add newer items, so what a desc cursor has left to read stays
					-- the same; a navigation that drops its anchor fails in find_start.
					leaf = (branch == "current" and direction == "asc") and (S.leaf or false) or false,
				},
				"item_id",
				function(row)
					return row.item_id
				end
			)
		)
		if type(S.leaf) == "string" and S.leaf ~= "" then
			res.leaf_entry_id = S.leaf
		end
		return res
	end
end
