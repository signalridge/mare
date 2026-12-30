-- agent.media_request: single inline-media budget (images + audio + video), sticky per-session
-- clip drops across turns/compactions/reloads, and image-limit/image-unsupported retry handling;
-- part of the `agent` plugin (plugins/agent.lua), loaded by agent/loop_request.lua.
local DROPPED_KEY = "agent.media_budget_dropped"
local ORDER_KEY = "agent.media_budget_dropped_order"
local MAX_TRACKED_SESSIONS = 64

return function(D)
	local ctx, cfg, A = D.ctx, D.cfg, D.A
	local lib = require("mare_lib")

	local local_dropped = {}
	local function read_dropped(session_id)
		if type(session_id) ~= "string" or session_id == "" then
			return local_dropped
		end
		local map = mare.g[DROPPED_KEY]
		local set = type(map) == "table" and map[session_id] or nil
		return type(set) == "table" and set or {}
	end

	-- `mare.g` returns snapshot copies on read, so write the updated map back explicitly.
	local function save_dropped(session_id, set)
		if type(session_id) ~= "string" or session_id == "" then
			local_dropped = set
			return
		end
		local map = mare.g[DROPPED_KEY]
		if type(map) ~= "table" then
			map = {}
		end
		local order = mare.g[ORDER_KEY]
		if type(order) ~= "table" then
			order = {}
		end
		if map[session_id] == nil then
			order[#order + 1] = session_id
		end
		map[session_id] = set
		while #order > MAX_TRACKED_SESSIONS do
			local evicted = table.remove(order, 1)
			map[evicted] = nil
		end
		mare.g[DROPPED_KEY] = map
		mare.g[ORDER_KEY] = order
	end

	-- Reset sticky drops only when a session is permanently deleted (not on /reload or compaction).
	ctx:on("session/deleted", function(ev)
		local sid = type(ev) == "table" and ev.session_id
		if type(sid) ~= "string" then
			return
		end
		local map = mare.g[DROPPED_KEY]
		if type(map) == "table" and map[sid] ~= nil then
			map[sid] = nil
			mare.g[DROPPED_KEY] = map
		end
		local order = mare.g[ORDER_KEY]
		if type(order) == "table" then
			for i = #order, 1, -1 do
				if order[i] == sid then
					table.remove(order, i)
				end
			end
			mare.g[ORDER_KEY] = order
		end
	end)

	local function media_wire_bytes(b)
		if type(b.size) == "number" and b.size >= 0 then
			return 4 * math.ceil(b.size / 3)
		end
		if type(b.data) == "string" then
			return #b.data
		end
		return 0
	end

	local function image_wire_bytes(data)
		local padding = data:match("(=*)$") or ""
		local bytes = math.max(0, math.floor(#data * 3 / 4) - #padding)
		return math.max(#data, 4 * math.ceil(bytes / 3))
	end

	local function accepts_media(model, cache)
		local function check(kind)
			if cache[kind] ~= nil then
				return cache[kind]
			end
			local ok, allowed = pcall(function()
				return ctx.llm.accepts and ctx.llm:accepts(kind, { model = model }) == true
			end)
			local res = ok and allowed == true
			cache[kind] = res
			return res
		end
		return check
	end

	-- Count each occurrence in the prepared message tree: images use their base64 wire size;
	-- audio/video clips count only when the target model accepts them and they are not already dropped.
	local function media_bytes(value, accepts, dropped, stack)
		if type(value) ~= "table" or stack[value] then
			return 0
		end
		stack[value] = true
		local total = 0
		if value.type == "image" and type(value.data) == "string" then
			total = image_wire_bytes(value.data)
		elseif (value.type == "audio" or value.type == "video") and value.role == nil then
			if accepts(value.type) and not (type(value.sha256) == "string" and dropped[value.sha256]) then
				total = media_wire_bytes(value)
			end
		else
			for _, child in pairs(value) do
				total = total + media_bytes(child, accepts, dropped, stack)
			end
		end
		stack[value] = nil
		return total
	end

	-- Collect non-dropped eligible audio/video clips in chronological message order, grouping
	-- total bytes by sha256 so dropping a key removes every occurrence of that clip.
	local function collect_clips(messages, accepts, dropped)
		local order, by_key = {}, {}
		local function visit(node, stack)
			if type(node) ~= "table" or stack[node] or node.role == "assistant" then
				return
			end
			stack[node] = true
			if
				(node.type == "audio" or node.type == "video")
				and type(node.sha256) == "string"
				and node.sha256 ~= ""
			then
				if accepts(node.type) and not dropped[node.sha256] then
					local bytes = media_wire_bytes(node)
					if bytes > 0 then
						local entry = by_key[node.sha256]
						if not entry then
							entry = { key = node.sha256, bytes = 0 }
							by_key[node.sha256] = entry
							order[#order + 1] = entry
						end
						entry.bytes = entry.bytes + bytes
					end
				end
			else
				local n = #node
				if n > 0 then
					for i = 1, n do
						visit(node[i], stack)
					end
				else
					for _, child in pairs(node) do
						visit(child, stack)
					end
				end
			end
			stack[node] = nil
		end
		for i = 1, #(messages or {}) do
			visit(messages[i], {})
		end
		return order
	end

	local function replace_images(value, replacements, stack)
		if type(value) ~= "table" or stack[value] or value.role == "assistant" then
			return
		end
		stack[value] = true
		for key, child in pairs(value) do
			if
				type(child) == "table"
				and child.type == "image"
				and type(child.data) == "string"
				and replacements[child.data]
			then
				value[key] = lib.copy_deep(replacements[child.data])
			else
				replace_images(child, replacements, stack)
			end
		end
		stack[value] = nil
	end

	local function copy_omit_map(dropped)
		local out
		for k, v in pairs(dropped) do
			if v then
				out = out or {}
				out[k] = type(v) == "string" and v or "budget"
			end
		end
		return out
	end

	local function preflight(prepared)
		local limit = tonumber(prepared.model.max_image_wire_bytes) or cfg.max_image_wire_bytes or 20 * 1024 * 1024
		local sid = prepared.session_id or A.session_id
		local dropped = read_dropped(sid)
		if limit <= 0 then
			prepared.media_omit = copy_omit_map(dropped)
			return nil
		end
		local accepts = accepts_media(prepared.model, {})
		local total = media_bytes(prepared.messages, accepts, dropped, {})
		if total > limit then
			local low = math.floor(limit / 2)
			local clips = collect_clips(prepared.messages, accepts, dropped)
			local changed = false
			for _, clip in ipairs(clips) do
				if total <= low then
					break
				end
				dropped[clip.key] = "budget"
				total = total - clip.bytes
				changed = true
			end
			if changed then
				save_dropped(sid, dropped)
			end
		end
		prepared.media_omit = copy_omit_map(dropped)
		if total <= limit then
			return nil
		end
		local compact = D.follow.compact()
		if not compact or not lib.callable(compact.offload_images) then
			return nil
		end
		local before = lib.copy_deep(A.messages)
		local n, err = compact:offload_images({ keep = 0 })
		if not n or n <= 0 then
			ctx.bus:emit("host/notice", {
				level = "warning",
				text = "Image preflight could not offload images: " .. tostring(err or "nothing to offload"),
			})
			return nil
		end
		local replacements = {}
		for i, old in ipairs(before) do
			local new = A.messages[i]
			for j, block in ipairs(old.content or {}) do
				local replacement = new and new.content and new.content[j]
				if
					type(block) == "table"
					and block.type == "image"
					and type(block.data) == "string"
					and type(replacement) == "table"
					and replacement.type == "text"
				then
					replacements[block.data] = replacement
				end
			end
		end
		replace_images(prepared.messages, replacements, {})
		return replacements
	end

	-- too many / too large / unsupported images: drop the failed reply, offload images to
	-- files (or text references if compact is unavailable) and send again; for payload_too_large,
	-- fall back to context compaction if no inline images could be offloaded.
	local function try_image_recovery(S, msg)
		local is_image_err = msg.stop_reason == "error"
			and (msg.error_kind == "image_limit" or msg.error_kind == "payload_too_large")
			and S.image_rounds < 2
		local image_unsupported = is_image_err
			and msg.error_kind == "image_limit"
			and type(msg.error_data) == "table"
			and msg.error_data.image_unsupported == true
		local KI = is_image_err and D.follow.compact() or nil
		if KI and KI.offload_images ~= nil and not lib.callable(KI.offload_images) then
			ctx.bus:emit(
				"host/notice",
				{ level = "warning", text = "compact.offload_images must be a function when provided" }
			)
		elseif KI and KI.offload_images then
			local n = 0
			while S.image_rounds < 2 and n == 0 do
				S.image_rounds = S.image_rounds + 1
				local keep = (image_unsupported or S.image_rounds > 1) and 0 or nil
				n = KI:offload_images({ keep = keep }) or 0
				if image_unsupported then
					break
				end
			end
			if n > 0 then
				ctx.bus:emit("host/notice", {
					level = "info",
					text = ("the provider refused the images (%s); %d moved to files, sending again"):format(
						tostring(msg.error),
						n
					),
				})
				S.turns = S.turns - 1
				return "retry"
			end
		end
		if image_unsupported and not S.no_images then
			local has_images = false
			for _, m in ipairs(A.messages or {}) do
				if m.role ~= "assistant" then
					for _, b in ipairs(m.content or {}) do
						if type(b) == "table" and b.type == "image" then
							has_images = true
							break
						end
					end
				end
				if has_images then
					break
				end
			end
			if has_images then
				S.no_images = true
				S.image_rounds = S.image_rounds + 1
				ctx.bus:emit("host/notice", {
					level = "info",
					text = ("the provider refused the images (%s); replacing inline images with text references and sending again"):format(
						tostring(msg.error)
					),
				})
				S.turns = S.turns - 1
				return "retry"
			end
		end
		return nil
	end

	return {
		preflight = preflight,
		replace_images = replace_images,
		try_image_recovery = try_image_recovery,
	}
end
