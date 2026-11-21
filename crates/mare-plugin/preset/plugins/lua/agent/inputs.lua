-- agent.inputs: user / notification messages, the steer and follow-up queues; part of the `agent` plugin (plugins/agent.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, A = D.ctx, D.A

	local function text_msg(role, text)
		return {
			role = role,
			content = mare.json.array({ { type = "text", text = text } }),
			timestamp = mare.task.now(),
		}
	end

	local revision = 0
	local tx, rx = mare.task.channel()
	tx:send(true)
	local function copy(value)
		if type(value) ~= "table" then
			return value
		end
		local result = {}
		for key, item in pairs(value) do
			result[key] = copy(item)
		end
		if mare.json.is_array(value) then
			mare.json.array(result)
		end
		return result
	end
	local function array_copy(value)
		if value == nil then
			return nil
		end
		return mare.json.array(copy(value))
	end
	local function normalize(q)
		for _, kind in ipairs({ "steer", "follow" }) do
			for _, entry in ipairs(q[kind] or {}) do
				if entry.images then
					mare.json.array(entry.images)
				end
				if entry.content then
					mare.json.array(entry.content)
				end
				if entry.image_markers then
					mare.json.array(entry.image_markers)
				end
			end
		end
	end
	local function lock(cancel)
		if cancel then
			if cancel:is_cancelled() then
				error("cancelled", 0)
			end
			local winner = mare.task.select(function()
				rx:recv()
				return true
			end, function()
				cancel:wait()
				return false
			end)
			if winner == 2 then
				error("cancelled", 0)
			end
		else
			rx:recv()
		end
		A.persist_inflight = A.persist_inflight + 1
		return setmetatable({}, {
			__close = function()
				A.persist_inflight = A.persist_inflight - 1
				tx:send(true)
			end,
		})
	end
	local function snapshot()
		return { steer = copy(A.steer), follow = copy(A.follow) }
	end
	local function prepare(q, messages, turn_id)
		require("mare_lib").validate_inbox(q)
		q, messages = copy(q), copy(messages)
		normalize(q)
		local expected = revision
		local used = false
		local function valid()
			return revision == expected and (not turn_id or (A.busy and A.turn_id == turn_id))
		end
		return function()
			assert(not used and valid(), "input publication became stale")
			used = true
			A.steer, A.follow = q.steer, q.follow
			revision = revision + 1
			for _, message in ipairs(messages) do
				A.messages[#A.messages + 1] = message
				if A.run_msgs then
					A.run_msgs[#A.run_msgs + 1] = message
				end
			end
		end,
			valid,
			messages
	end
	local function owner(turn_id)
		local info = D.follow.session():info()
		return { session_id = info.id, generation = info.generation, turn_id = turn_id }
	end
	local function try_commit(q, messages, cancel, expected, operation)
		expected.cancel = cancel
		local result, err =
			D.follow.session():commit({ version = 1, inbox = q, messages = messages, operation = operation }, expected)
		if result and D.ctx and D.ctx.host_internal and D.ctx.host_internal.mark_committed then
			D.ctx.host_internal:mark_committed()
		end
		return result, err
	end
	local function commit(q, messages, cancel, expected, operation)
		local result, err = try_commit(q, messages, cancel, expected, operation)
		if not result then
			error(err, 0)
		end
		return result
	end
	local pub_queue = {}
	local publishing = false
	local function build_queue_items(q)
		local out = mare.json.array()
		for _, lane in ipairs({ "steer", "follow" }) do
			for _, entry in ipairs(q[lane] or {}) do
				out[#out + 1] = {
					id = entry.id,
					lane = lane,
					text = entry.text,
				}
			end
		end
		return out
	end
	local function project_lane(items, kind)
		items = items or {}
		if D.inputs and D.inputs.queue_view_items then
			local deliveries = {}
			for i = 1, #items do
				deliveries[i] = kind
			end
			return mare.json.array(D.inputs.queue_view_items(items, deliveries))
		end
		return array_copy(items)
	end
	local function enqueue_pub(queue_snapshot, messages, ids, action)
		pub_queue[#pub_queue + 1] = { queue = queue_snapshot, messages = messages, ids = ids, action = action }
	end
	local function flush_pub()
		if publishing then
			return
		end
		publishing = true
		local guard <close> = setmetatable({}, {
			__close = function()
				publishing = false
			end,
		})
		while #pub_queue > 0 do
			local batch = table.remove(pub_queue, 1)
			if batch.queue ~= nil then
				local q = batch.queue
				local payload = mare.projection.project({
					items = build_queue_items(q),
					steer = project_lane(q.steer, "steer"),
					follow = project_lane(q.follow, "follow"),
					action = batch.action,
				})
				ctx.bus:emit("queue/changed", payload)
			end
			if batch.messages then
				local turn_id = A.busy and A.turn_id or nil
				for idx, message in ipairs(batch.messages) do
					local entry_id = batch.ids and batch.ids[idx] or nil
					local item_id = entry_id or mare.crypto.random_hex(8)
					local item_type = (message.role == "user" and "user_message")
						or (message.role == "assistant" and "assistant_message")
						or "custom"
					local item = {
						id = item_id,
						type = item_type,
						entry_id = entry_id,
						message = message,
					}
					ctx.bus:emit("item/started", { turn_id = turn_id, item_id = item_id, item = item })
					ctx.bus:emit("item/completed", {
						turn_id = turn_id,
						item_id = item_id,
						status = "completed",
						item = item,
					})
				end
			end
		end
	end
	local function mutate(change, turn_id, on_commit, cancel)
		if cancel and cancel:is_cancelled() then
			error("cancelled", 0)
		end
		local expected = owner(turn_id)
		local result, did_commit = nil, false
		do
			local held <close> = lock(cancel)
			if cancel and cancel:is_cancelled() then
				error("cancelled", 0)
			end
			local current = owner()
			if current.session_id ~= expected.session_id or current.generation ~= expected.generation then
				error("input owner changed before queue admission", 0)
			end
			local q = snapshot()
			local prev_count = #q.steer + #q.follow
			local changed, operation, messages
			result, changed, operation, messages = change(q)
			messages = messages or {}
			local published_messages, published_ids
			if changed ~= false or operation ~= nil or #messages > 0 then
				local committed = commit(q, messages, cancel, expected, operation)
				published_messages = #messages > 0 and committed.messages or nil
				published_ids = #messages > 0 and committed.ids or nil
				did_commit = true
				if changed ~= false or published_messages then
					local after_q = changed ~= false and snapshot() or nil
					local action = nil
					if after_q then
						local next_count = #after_q.steer + #after_q.follow
						action = (next_count > prev_count and "enqueued")
							or (next_count == 0 and "cleared")
							or "removed"
					end
					enqueue_pub(after_q, published_messages, published_ids, action)
				end
			end
		end
		if did_commit and on_commit then
			on_commit()
		end
		flush_pub()
		return result
	end

	local function drain(queue)
		local out = {}
		while #queue > 0 do
			out[#out + 1] = table.remove(queue, 1)
		end
		return out
	end

	local QUEUE_KINDS = {
		{ key = "steer", delivery = "steer" },
		{ key = "follow", delivery = "follow_up" },
	}

	local function find_entry(q, id)
		for _, kind in ipairs(QUEUE_KINDS) do
			for i, item in ipairs(q[kind.key] or {}) do
				if item.id == id then
					return item, kind, i
				end
			end
		end
		return nil
	end

	local function list_entries(q, clear)
		local entries, deliveries = {}, {}
		for _, kind in ipairs(QUEUE_KINDS) do
			for _, item in ipairs(q[kind.key] or {}) do
				entries[#entries + 1] = item
				deliveries[#deliveries + 1] = kind.delivery
			end
			if clear then
				q[kind.key] = mare.json.array()
			end
		end
		return entries, deliveries
	end

	local function drain_entries(q)
		return list_entries(q, true)
	end

	local function drain_in_memory()
		local q = snapshot()
		local entries, deliveries = drain_entries(q)
		if #entries > 0 then
			A.steer, A.follow = q.steer, q.follow
			revision = revision + 1
			enqueue_pub(snapshot())
			flush_pub()
		end
		return entries, deliveries
	end

	local function remove_entry(q, id)
		local item, kind, i = find_entry(q, id)
		if item then
			table.remove(q[kind.key], i)
			return item, kind.delivery
		end
		return nil
	end

	local function build_user(text, images, content, source, peer_message)
		local msg
		if type(content) == "table" and #content > 0 then
			msg = {
				role = "user",
				content = array_copy(content),
				timestamp = os.time(),
			}
		else
			msg = text_msg("user", text)
			for _, img in ipairs(images or {}) do
				table.insert(msg.content, img)
			end
		end
		-- the host's control fields are attached after the content is projected: they are its
		-- classification, not user data a registered value may rewrite
		msg = mare.projection.project(msg)
		if type(source) == "string" and source ~= "" then
			msg.source = source
		end
		if peer_message == true then
			msg.peer_message = true
		end
		return ctx.bus:waterfall("input/transform", msg) or msg
	end

	-- All queued inputs carry their stable durable identity.
	local function build_queued(e)
		if type(e.custom_message) == "table" then
			local msg = mare.projection.project(copy(e.custom_message))
			msg.timestamp = mare.task.now()
			msg._queue_id = e.id
			return msg
		end
		local msg = build_user(e.text, e.images, e.content, e.source, e.peer_message)
		msg._queue_id = e.id
		return msg
	end

	--- one user message carrying notifications (not user input: no input/transform)
	local function note_message(notes)
		local msg = text_msg("user", table.concat(notes, "\n\n"))
		msg.notification = true
		return msg
	end

	--- Project all queued entry fields and align `image_markers` offsets with the projected text.
	local function project_entry_fields(text, images, image_markers, content, custom_message)
		local safe_text, safe_markers = require("mare_lib").project_text_and_markers(text, image_markers, array_copy)
		return safe_text,
			array_copy(images and mare.projection.project(images)),
			safe_markers,
			array_copy(content and mare.projection.project(content)),
			custom_message and mare.projection.project(copy(custom_message)) or nil
	end

	--- steer(text, opts?) / follow_up(text, opts?) — opts.images: image blocks
	local function entry(text, opts)
		local safe_text, safe_images, safe_markers, safe_content, safe_custom = project_entry_fields(
			text,
			opts and opts.images,
			opts and opts.image_markers,
			opts and opts.content,
			opts and opts.custom_message
		)
		return {
			id = mare.crypto.random_hex(16),
			text = safe_text,
			images = safe_images,
			content = safe_content,
			image_markers = safe_markers,
			source = opts and opts.source or nil,
			peer_message = opts and opts.peer_message == true or nil,
			custom_message = safe_custom,
		}
	end

	local function consume(which, cancel)
		local expected = owner(A.turn_id)
		local result
		do
			local held <close> = lock()
			local q, selected = snapshot(), {}
			for _, kind in ipairs({ "steer", "follow" }) do
				if which == kind or which == "all" then
					for _, entry in ipairs(q[kind]) do
						selected[#selected + 1] = entry
					end
					q[kind] = {}
				end
			end
			if #selected == 0 then
				return {}
			end
			local messages = {}
			for _, entry in ipairs(selected) do
				messages[#messages + 1] = build_queued(entry)
			end
			if cancel:is_cancelled() then
				return nil, "aborted"
			end
			local err
			result, err = try_commit(q, messages, cancel, expected)
			if not result then
				if cancel:is_cancelled() then
					return nil, "aborted"
				end
				error(err, 0)
			end
			enqueue_pub(snapshot(), result.messages, result.ids, "consumed")
		end
		flush_pub()
		return result.messages
	end

	return {
		text_msg = text_msg,
		restore = function(q)
			require("mare_lib").validate_inbox(q)
			q = copy(q)
			normalize(q)
			A.steer, A.follow = mare.json.array(), list_entries(q)
			revision = revision + 1
		end,
		mutate = mutate,
		snapshot = snapshot,
		prepare = prepare,
		consume = consume,
		drain = drain,
		find_entry = find_entry,
		list_entries = list_entries,
		drain_entries = drain_entries,
		drain_in_memory = drain_in_memory,
		remove_entry = remove_entry,
		build_user = build_user,
		build_queued = build_queued,
		note_message = note_message,
		entry = entry,
		project_entry_fields = project_entry_fields,
	}
end
