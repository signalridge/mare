-- compact.stages.cut: cut points, turn starts and file tracking; part of the lazy `compact.stages` module (lua/compact/stages.lua),
-- loaded at the start of its factory, i.e. on the first compaction.
return function(D)
	local msg_tokens = D.msg_tokens

	-- ---- cut points ----------------------------------------------------------------------

	--- first kept index: keep about `keep` tokens verbatim; cut only at a user message (clean)
	--- or an assistant message (split turn), never at a tool result (it would orphan its call)
	local function cut_point(msgs, keep)
		local acc, cut = 0, nil
		for i = #msgs, 1, -1 do
			acc = acc + msg_tokens(msgs[i])
			local role = msgs[i].role
			if
				(role == "user" and not msgs[i].compaction and not msgs[i].preserved and not msgs[i].context_disclosure)
				or role == "assistant"
			then
				cut = i
			end
			if acc >= keep and cut then
				break
			end
		end
		return cut
	end
	local function turn_start(msgs, idx)
		for i = idx, 1, -1 do
			if
				msgs[i].role == "user"
				and not msgs[i].compaction
				and not msgs[i].preserved
				and not msgs[i].context_disclosure
			then
				return i
			end
		end
		return nil
	end

	--- cumulative file and selected deferred-tool tracking (+ lists carried by the previous summary),
	--- preserving recency order (oldest to newest) so rendered checkpoints can favour recent paths
	--- while retaining the complete lists in the compaction details record.
	local function track_files(msgs, prev)
		local access, is_modified, loaded = {}, {}, {}
		local seq = 0
		local function touch(path, modified)
			if type(path) == "string" and path ~= "" then
				seq = seq + 1
				access[path] = seq
				if modified then
					is_modified[path] = true
				end
			end
		end
		local function touch_patch_input(input)
			if type(input) ~= "string" then
				return
			end
			local parsed = mare.text.patch_paths(input)
			if type(parsed) == "table" then
				for _, hunk in ipairs(parsed) do
					touch(hunk.path, true)
					if hunk.move_to then
						touch(hunk.move_to, true)
					end
				end
			end
		end
		local function touch_partial_patch(res)
			if type(res) ~= "table" or type(res.details) ~= "table" then
				return
			end
			---@type table<string, any>
			local details = res.details
			local outcomes = type(details.outcomes) == "table" and details.outcomes or nil
			if not outcomes then
				return
			end
			local changes = type(details.changes) == "table" and details.changes or nil
			for i, o in ipairs(outcomes) do
				if type(o) == "table" and (o.status == "completed" or o.status == "unknown") then
					local ch = changes and changes[i]
					if type(ch) == "table" and ch.path then
						touch(ch.path, true)
						if ch.move_to then
							touch(ch.move_to, true)
						end
					elseif o.path then
						touch(o.path, true)
					end
				end
			end
		end
		for _, p in ipairs(prev and prev.read_files or {}) do
			touch(p, false)
		end
		for _, p in ipairs(prev and prev.modified_files or {}) do
			touch(p, true)
		end
		for _, name in ipairs(prev and prev.loaded_tools or {}) do
			if type(name) == "string" and name ~= "" then
				loaded[name] = true
			end
		end
		local results = {}
		for _, m in ipairs(msgs) do
			if m.role == "tool_result" and type(m.tool_call_id) == "string" and m.tool_call_id ~= "" then
				results[m.tool_call_id] = m
			end
		end
		for _, m in ipairs(msgs) do
			if m.role == "assistant" then
				for _, b in ipairs(m.content or {}) do
					if b.type == "tool_call" then
						local res = type(b.id) == "string" and results[b.id] or nil
						if res and not res.is_error then
							local a = b.arguments or {}
							if b.name == "read" and a.path then
								touch(a.path, false)
							elseif (b.name == "write" or b.name == "edit") and a.path then
								touch(a.path, true)
							elseif b.name == "apply_patch" then
								touch_patch_input(a.input)
							end
						elseif res and res.is_error and b.name == "apply_patch" then
							touch_partial_patch(res)
						end
					end
				end
			elseif (m.role == "tool_result" and not m.is_error) or m.compaction then
				local tools = type(m.details) == "table"
					and type(m.details.loaded_tools) == "table"
					and m.details.loaded_tools
				if tools then
					for _, name in ipairs(tools) do
						if type(name) == "string" and name ~= "" then
							loaded[name] = true
						end
					end
				end
			end
		end
		local function list(want_modified)
			local out = {}
			for p in pairs(access) do
				if (is_modified[p] == true) == want_modified then
					out[#out + 1] = p
				end
			end
			table.sort(out, function(a, b)
				if access[a] ~= access[b] then
					return access[a] < access[b]
				end
				return a < b
			end)
			return out
		end
		local loaded_tools = {}
		for name in pairs(loaded) do
			loaded_tools[#loaded_tools + 1] = name
		end
		table.sort(loaded_tools)
		return {
			read_files = list(false),
			modified_files = list(true),
			loaded_tools = #loaded_tools > 0 and loaded_tools or nil,
		}
	end

	return { cut_point = cut_point, turn_start = turn_start, track_files = track_files }
end
