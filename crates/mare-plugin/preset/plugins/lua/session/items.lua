-- session.items: the `session.list_items` query: the semantic items of a branch as one
-- ordered, pageable list;
-- part of the `session` plugin (plugins/session.lua), loaded by session.queries.
return function(D)
	local ctx, S, session = D.ctx, D.S, D.session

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
		local VALID_ITEM_TYPES = {
			user_message = true,
			assistant_message = true,
			tool_call = true,
			custom = true,
		}
		local types_set
		if opts.types ~= nil then
			if type(opts.types) ~= "table" then
				lib.fail("invalid_arguments", "types must be an array of strings")
			end
			types_set = {}
			for _, t in ipairs(opts.types) do
				if type(t) ~= "string" or not VALID_ITEM_TYPES[t] then
					lib.fail(
						"invalid_arguments",
						("invalid session item type `%s` (expected user_message, assistant_message, tool_call, or custom)"):format(
							tostring(t)
						)
					)
				end
				types_set[t] = true
			end
		end
		D.history.ensure_full()
		local types = nil
		local types_key = ""
		if types_set then
			types = mare.json.array({})
			for kind in pairs(types_set) do
				types[#types + 1] = kind
			end
			table.sort(types)
			types_key = table.concat(types, "\0")
		end
		local source = branch == "current" and (S.leaf and D.history.path_to(S.leaf) or {}) or S.list
		local entries = mare.projection.project(source, { preserve_invalid = true, schema = "journal_entry" })
		local items = mare.store.project_items(mare.json.array(entries))
		local out = {}
		local n = #items
		local start_i, stop_i, step_i = 1, n, 1
		if direction == "desc" then
			start_i, stop_i, step_i = n, 1, -1
		end
		for i = start_i, stop_i, step_i do
			local item = items[i]
			if not types_set or types_set[item.type] then
				out[#out + 1] = item
			end
		end
		local epoch = ctx.kernel:session_epoch()
		local res = D.page(
			"session.list_items",
			opts,
			out,
			D.anchor_page_spec(
				{
					session_id = S.id or false,
					epoch = epoch,
					branch = branch,
					direction = direction,
					types = types_key,
					leaf = (branch == "current") and (S.leaf or false) or false,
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
