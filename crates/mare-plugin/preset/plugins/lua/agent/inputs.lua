-- agent.inputs: user / notification messages, the steer and follow-up queues; part of the `agent` plugin (plugins/agent.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, A = D.ctx, D.A

	local function text_msg(role, text)
		return { role = role, content = { { type = "text", text = text } }, timestamp = mare.task.now() }
	end

	--- queued inputs changed: listeners (the session) persist them so a crash doesn't lose
	--- what the user typed while the agent was busy (dsh inbox)
	A.claimed = {}
	A.claim_order = {}
	local function queue_changed()
		A.persist_inflight = (A.persist_inflight or 0) + 1
		local held <close> = setmetatable({}, {
			__close = function()
				A.persist_inflight = A.persist_inflight - 1
			end,
		})
		local q = { steer = {}, follow = {} }
		local live_claims, seen = {}, {}
		for _, claim in ipairs(A.claim_order) do
			local e = A.claimed[claim.id]
			if e and not seen[claim.id] then
				seen[claim.id] = true
				q[claim.target][#q[claim.target] + 1] = e
				live_claims[#live_claims + 1] = claim
			end
		end
		A.claim_order = live_claims
		for _, target in ipairs({ "steer", "follow" }) do
			for _, e in ipairs(A[target]) do
				q[target][#q[target] + 1] = e
			end
		end
		local r = ctx:bail("agent/queue", q)
		if type(r) == "table" and r.error then
			error(r.error, 0)
		end
		if r ~= true and not ((mare.args and mare.args.no_session) or mare.mode == "child") then
			error("queue persistence was not acknowledged", 0)
		end
	end

	local function drain(queue)
		local out = {}
		while #queue > 0 do
			local e = table.remove(queue, 1)
			if queue == A.steer or queue == A.follow then
				if type(e) == "string" then
					e = { id = mare.crypto.random_hex(16), text = e }
				end
				e.id = e.id or mare.crypto.random_hex(16)
				A.claimed[e.id] = e
				A.claim_order[#A.claim_order + 1] = { id = e.id, target = queue == A.steer and "steer" or "follow" }
			end
			out[#out + 1] = e
		end

		if (queue == A.steer or queue == A.follow) and #out > 0 then
			local ok, err = pcall(queue_changed)
			if not ok then
				for i = #out, 1, -1 do
					A.claimed[out[i].id] = nil
					table.insert(queue, 1, out[i])
				end
				error(err, 0)
			end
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
			local msg = build_user(e.text, e.images)
			msg._queue_id = e.id
			return msg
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
		return { id = mare.crypto.random_hex(16), text = text, images = opts and opts.images or nil }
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
