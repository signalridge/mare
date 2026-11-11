-- agent.inputs: user / notification messages, the steer and follow-up queues; part of the `agent` plugin (plugins/agent.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, A = D.ctx, D.A

	local function text_msg(role, text)
		return { role = role, content = { { type = "text", text = text } }, timestamp = mare.task.now() }
	end

	--- queued inputs changed: listeners (the session) persist them so a crash doesn't lose
	--- what the user typed while the agent was busy (dsh inbox)
	local function queue_changed()
		local function texts(q)
			local out = {}
			for _, e in ipairs(q) do
				out[#out + 1] = type(e) == "table" and e.text or e
			end
			return out
		end
		ctx:emit("agent/queue", { steer = texts(A.steer), follow = texts(A.follow) })
	end

	local function drain(queue)
		local out = {}
		while #queue > 0 do
			out[#out + 1] = table.remove(queue, 1)
		end
		if (queue == A.steer or queue == A.follow) and #out > 0 then
			queue_changed()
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

	-- queued entries are strings or {text=, images=}
	local function build_queued(e)
		if type(e) == "table" then
			return build_user(e.text, e.images)
		end
		return build_user(e)
	end

	--- one user message carrying notifications (not user input: no input/transform)
	local function note_message(notes)
		local msg = text_msg("user", table.concat(notes, "\n\n"))
		msg.notification = true
		return msg
	end

	--- steer(text, opts?) / follow_up(text, opts?) — opts.images: image blocks
	local function entry(text, opts)
		if opts and opts.images and #opts.images > 0 then
			return { text = text, images = opts.images }
		end
		return text
	end

	return {
		text_msg = text_msg,
		queue_changed = queue_changed,
		drain = drain,
		build_user = build_user,
		build_queued = build_queued,
		note_message = note_message,
		entry = entry,
	}
end
