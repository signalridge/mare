-- agent.media_request: single inline-media budget (images + audio + video), sticky per-session
-- clip drops across turns/compactions/reloads, persistent media refusal records (`media/rejected-v1`),
-- and image-limit/image-unsupported retry handling; part of the `agent` plugin (plugins/agent.lua),
-- loaded by agent/loop_request.lua.
local DROPPED_KEY = "agent.media_budget_dropped"
local ORDER_KEY = "agent.media_budget_dropped_order"
local REJECTED_KIND = "media/rejected-v1"
local MAX_TRACKED_SESSIONS = 64

return function(D)
	local ctx, cfg, A = D.ctx, D.cfg, D.A
	local lib = require("mare_lib")

	-- Occurrence key for budget drops and refusal records: `spill_id` when present so a new
	-- `read` of the same file gets a fresh occurrence, falling back to `sha256` otherwise.
	local function media_block_key(b)
		if type(b) ~= "table" then
			return nil
		end
		if type(b.spill_id) == "string" and b.spill_id ~= "" then
			return b.spill_id
		end
		if type(b.sha256) == "string" and b.sha256 ~= "" then
			return b.sha256
		end
		return nil
	end

	local local_dropped = {}
	local local_rejected = {}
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
		local_rejected[sid] = nil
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

	local function read_rejected(session_id, provider)
		local out = {}
		local function add_rec(rec)
			if type(rec) ~= "table" or type(rec.key) ~= "string" or rec.key == "" then
				return
			end
			if rec.provider ~= nil and rec.provider ~= provider then
				return
			end
			out[rec.key] = "refused"
		end
		local session = D.follow.session and D.follow.session()
		if session and session.list_records then
			local ok, recs = pcall(lib.all_records, session, REJECTED_KIND, { branch = "current" })
			if ok and type(recs) == "table" then
				for _, rec in ipairs(recs) do
					add_rec(rec)
				end
			end
		end
		local mem = local_rejected[session_id or ""]
		if type(mem) == "table" then
			for _, rec in ipairs(mem) do
				add_rec(rec)
			end
		end
		return out
	end

	local function record_rejection(session_id, rec)
		local session = D.follow.session and D.follow.session()
		if session and session.add_record then
			local ok, err = pcall(session.add_record, session, REJECTED_KIND, rec, { persist = true })
			if ok then
				return
			end
			mare.log("warn", "media rejection record was not persisted: " .. tostring(err))
		end
		local bucket = session_id or ""
		local mem = local_rejected[bucket]
		if not mem then
			mem = {}
			local_rejected[bucket] = mem
		end
		mem[#mem + 1] = rec
	end

	-- Count each occurrence in the prepared message tree: images use their base64 wire size;
	-- audio/video clips count only when the target model accepts them and they are not already omitted.
	local function media_bytes(value, accepts, omitted, stack)
		if type(value) ~= "table" or stack[value] then
			return 0
		end
		stack[value] = true
		local total = 0
		if value.type == "image" and type(value.data) == "string" then
			total = image_wire_bytes(value.data)
		elseif (value.type == "audio" or value.type == "video") and value.role == nil then
			local key = media_block_key(value)
			if accepts(value.type) and not (key and omitted[key]) then
				total = media_wire_bytes(value)
			end
		else
			for _, child in pairs(value) do
				total = total + media_bytes(child, accepts, omitted, stack)
			end
		end
		stack[value] = nil
		return total
	end

	-- Collect non-omitted eligible audio/video clips in chronological message order, keyed by
	-- occurrence (`spill_id`, or `sha256` when no `spill_id` is present) so a fresh `read` of a
	-- previously budget-dropped file can be sent while the earlier occurrence stays dropped.
	local function collect_clips(messages, accepts, omitted)
		local order, by_key = {}, {}
		local function visit(node, stack)
			if type(node) ~= "table" or stack[node] or node.role == "assistant" then
				return
			end
			stack[node] = true
			if (node.type == "audio" or node.type == "video") and node.role == nil then
				local key = media_block_key(node)
				if key and accepts(node.type) and not omitted[key] then
					local bytes = media_wire_bytes(node)
					if bytes > 0 then
						local entry = by_key[key]
						if not entry then
							entry = { key = key, bytes = 0 }
							by_key[key] = entry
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

	local function merge_omit_maps(dropped, rejected)
		local out
		for k, v in pairs(dropped) do
			if v then
				out = out or {}
				out[k] = type(v) == "string" and v or "budget"
			end
		end
		for k, v in pairs(rejected) do
			if v then
				out = out or {}
				out[k] = "refused"
			end
		end
		return out
	end

	local function preflight(prepared)
		local limit = tonumber(prepared.model.max_image_wire_bytes) or cfg.max_image_wire_bytes or 20 * 1024 * 1024
		local sid = prepared.session_id or A.session_id
		local provider = prepared.model and prepared.model.provider or nil
		local dropped = read_dropped(sid)
		local rejected = read_rejected(sid, provider)
		local omitted = merge_omit_maps(dropped, rejected) or {}
		if limit <= 0 then
			prepared.media_omit = next(omitted) and omitted or nil
			return nil
		end
		local accepts = accepts_media(prepared.model, {})
		local total = media_bytes(prepared.messages, accepts, omitted, {})
		if total > limit then
			local low = math.floor(limit / 2)
			local clips = collect_clips(prepared.messages, accepts, omitted)
			local changed = false
			for i, clip in ipairs(clips) do
				if total <= low then
					break
				end
				-- Never drop the newest clip when it fits within the limit on its own;
				-- if images are what pushed the total over, offload images below.
				if i == #clips and clip.bytes <= limit then
					break
				end
				dropped[clip.key] = "budget"
				omitted[clip.key] = "budget"
				total = total - clip.bytes
				changed = true
			end
			if changed then
				save_dropped(sid, dropped)
			end
		end
		prepared.media_omit = next(omitted) and omitted or nil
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

	local function normalize_mime(mime)
		if type(mime) ~= "string" then
			return nil
		end
		local base = mime:match("^[^;]*")
		if not base then
			return nil
		end
		base = base:match("^%s*(.-)%s*$"):lower()
		return base ~= "" and base or nil
	end

	local function mentioned_mimes(reason, kind)
		local found = {}
		local lower = string.lower(tostring(reason or ""))
		for m in lower:gmatch(kind .. "/[%w%+%.%-]+") do
			local mime = m:gsub("%.+$", "")
			if mime ~= "" then
				found[mime] = true
			end
		end
		return next(found) and found or nil
	end

	-- Find audio/video blocks of `refused_kind` that first appeared after the last successful
	-- assistant reply from `refusing_provider` and were not already omitted on this request.
	local function find_media_suspects(messages, refused_kind, refusing_provider, omitted, accepts)
		local last_ok = 0
		for i = #(messages or {}), 1, -1 do
			local m = messages[i]
			if
				type(m) == "table"
				and m.role == "assistant"
				and m.stop_reason ~= "error"
				and m.stop_reason ~= "aborted"
				and (m.provider_id == nil or refusing_provider == nil or m.provider_id == refusing_provider)
			then
				last_ok = i
				break
			end
		end
		local suspects, seen = {}, {}
		local function visit(node, stack)
			if type(node) ~= "table" or stack[node] or node.role == "assistant" then
				return
			end
			stack[node] = true
			if node.type == refused_kind and node.role == nil then
				local key = media_block_key(node)
				if key and not omitted[key] and not seen[key] and accepts(node.type) then
					seen[key] = true
					suspects[#suspects + 1] = {
						key = key,
						sha256 = type(node.sha256) == "string" and node.sha256 or nil,
						mime = normalize_mime(node.mime),
						kind = refused_kind,
						provider = refusing_provider,
						name = node.path or node.name or refused_kind,
					}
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
		for i = last_ok + 1, #(messages or {}) do
			visit(messages[i], {})
		end
		return suspects
	end

	-- Provider refused an audio/video clip (`error_data.media_unsupported`): persist a
	-- `media/rejected-v1` record for each unaccepted suspect block and retry once with placeholders.
	local function try_media_recovery(S, msg, req)
		if
			msg.stop_reason ~= "error"
			or (S.token and S.token:is_cancelled())
			or (S.media_refusal_rounds or 0) >= 1
			or type(msg.error_data) ~= "table"
		then
			return nil
		end
		local refused_kind = msg.error_data.media_unsupported
		if refused_kind ~= "audio" and refused_kind ~= "video" then
			return nil
		end
		local sid = (req and req.session_id) or A.session_id
		local refusing_provider = (type(msg.provider_id) == "string" and msg.provider_id ~= "" and msg.provider_id)
			or (req and req.model and req.model.provider)
			or nil
		local target_model = (
			type(msg.provider_id) == "string"
			and type(msg.model_id) == "string"
			and ctx.llm:resolve(msg.provider_id .. "/" .. msg.model_id)
		)
			or (req and req.model)
			or ctx.llm:current()
		local accepts = target_model and accepts_media(target_model, {}) or function()
			return true
		end
		local omitted = {}
		if req and type(req.media_omit) == "table" then
			for k, v in pairs(req.media_omit) do
				if v then
					omitted[k] = v
				end
			end
		end
		for k, v in pairs(read_rejected(sid, refusing_provider)) do
			omitted[k] = v
		end
		local suspects = find_media_suspects(A.messages, refused_kind, refusing_provider, omitted, accepts)
		if #suspects == 0 then
			return nil
		end
		local reason = tostring(msg.error or ("unsupported " .. refused_kind))
		local named = mentioned_mimes(reason, refused_kind)
		local matched
		if named then
			matched = {}
			for _, s in ipairs(suspects) do
				if s.mime and named[s.mime] then
					matched[#matched + 1] = s
				end
			end
		end
		local block_reread
		if matched and #matched > 0 then
			suspects = matched
			block_reread = true
		else
			block_reread = #suspects == 1
		end
		local names = {}
		for _, s in ipairs(suspects) do
			record_rejection(sid, {
				key = s.key,
				sha256 = s.sha256,
				kind = s.kind,
				provider = s.provider,
				reason = reason,
				name = s.name,
				block_reread = block_reread,
			})
			names[#names + 1] = tostring(s.name)
		end
		S.media_refusal_rounds = (S.media_refusal_rounds or 0) + 1
		ctx.bus:emit("host/notice", {
			level = "info",
			text = ("the provider refused %s (%s); replaced with placeholder(s) and sending again"):format(
				table.concat(names, ", "),
				reason
			),
		})
		S.turns = S.turns - 1
		return "retry"
	end

	return {
		preflight = preflight,
		replace_images = replace_images,
		try_image_recovery = try_image_recovery,
		try_media_recovery = try_media_recovery,
	}
end
