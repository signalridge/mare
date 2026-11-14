-- agent.inputs: user / notification messages, the steer and follow-up queues; part of the `agent` plugin (plugins/agent.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, A = D.ctx, D.A

	local function text_msg(role, text)
		return { role = role, content = { { type = "text", text = text } }, timestamp = mare.task.now() }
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
	local function lock()
		rx:recv()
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
	local function prepare(q, messages)
		require("mare_lib").validate_inbox(q)
		q, messages = copy(q), copy(messages)
		local expected = revision
		local used = false
		return function()
			assert(not used and revision == expected, "input publication became stale")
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
			function()
				return revision == expected
			end,
			messages
	end
	local function commit(q, messages, cancel)
		local result, err = ctx.session:commit({ version = 1, inbox = q, messages = messages }, { cancel = cancel })
		if not result then
			error(err, 0)
		end
		return result
	end
	local function mutate(change)
		local result
		do
			local held <close> = lock()
			local q = snapshot()
			local changed
			result, changed = change(q)
			if changed ~= false then
				commit(q, {})
			end
		end
		ctx:emit("agent/queue", snapshot())
		return result
	end

	local function drain(queue)
		local out = {}
		while #queue > 0 do
			out[#out + 1] = table.remove(queue, 1)
		end
		return out
	end

	local function build_user(text, images)
		local msg = text_msg("user", text)
		for _, img in ipairs(images or {}) do
			table.insert(msg.content, img)
		end
		return ctx:waterfall("input/transform", msg) or msg
	end

	-- All queued inputs carry their stable durable identity.
	local function build_queued(e)
		local msg = build_user(e.text, e.images)
		msg._queue_id = e.id
		return msg
	end

	--- one user message carrying notifications (not user input: no input/transform)
	local function note_message(notes)
		local msg = text_msg("user", table.concat(notes, "\n\n"))
		msg.notification = true
		return msg
	end

	--- steer(text, opts?) / follow_up(text, opts?) — opts.images: image blocks
	local function entry(text, opts)
		return {
			id = mare.crypto.random_hex(16),
			text = text,
			images = opts and opts.images or nil,
			image_markers = opts and opts.image_markers or nil,
		}
	end

	local function consume(which, cancel)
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
			result = commit(q, messages, cancel)
		end
		ctx:emit("agent/queue", snapshot())
		for _, message in ipairs(result.messages) do
			ctx:emit("agent/message", { message = message })
		end
		return result.messages
	end

	return {
		text_msg = text_msg,
		restore = function(q)
			require("mare_lib").validate_inbox(q)
			q = copy(q)
			A.steer, A.follow = {}, {}
			for _, kind in ipairs({ "steer", "follow" }) do
				for _, entry in ipairs(q[kind] or {}) do
					A.follow[#A.follow + 1] = entry
				end
			end
			revision = revision + 1
		end,
		mutate = mutate,
		snapshot = snapshot,
		prepare = prepare,
		consume = consume,
		drain = drain,
		build_user = build_user,
		build_queued = build_queued,
		note_message = note_message,
		entry = entry,
	}
end
