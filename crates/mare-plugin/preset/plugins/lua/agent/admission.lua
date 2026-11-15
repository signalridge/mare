-- Whole-run idle admission. No yields or events occur before the reservation.
-- Behavior reference: Codex session/turn_input.rs (`start_if_idle`); dsh goal-round-driver reservation fences.
return function(D)
	local function rejected(reason)
		return { status = "rejected", error = reason }
	end
	return function(_, _, text, expected, opts)
		if
			type(text) ~= "string"
			or type(expected) ~= "table"
			or type(expected.session_id) ~= "string"
			or type(expected.generation) ~= "string"
		then
			return rejected("nonempty text and session identity are required")
		end
		if opts ~= nil and type(opts) ~= "table" then
			return rejected("options must be a table")
		end
		opts = opts or {}
		for key, value in pairs(opts) do
			if key == "source" or key == "system" then
				if type(value) ~= "string" then
					return rejected(key .. " must be a string")
				end
			elseif key == "tools" or key == "images" or key == "content" then
				if type(value) ~= "table" then
					return rejected(key .. " must be an array")
				end
				for i, item in pairs(value) do
					if
						type(i) ~= "number"
						or i % 1 ~= 0
						or i < 1
						or i > #value
						or type(item) ~= (key == "tools" and "string" or "table")
					then
						return rejected(key .. " contains an invalid item")
					end
				end
			else
				return rejected("unsupported option: " .. tostring(key))
			end
		end
		local has_payload = text:find("%S") ~= nil
			or (type(opts.images) == "table" and #opts.images > 0)
			or (type(opts.content) == "table" and #opts.content > 0)
		if not has_payload then
			return rejected("nonempty text and session identity are required")
		end
		local media_err = D.check_media_support(opts)
		if media_err then
			return rejected(media_err)
		end
		local session = D.ctx:inject("session")
		local info = session and session:info()
		if not info or info.id ~= expected.session_id or info.generation ~= expected.generation then
			return { status = "stale" }
		end
		local A, failure = D.A, D.poison_reason()
		if
			failure
			or D.switching()
			or info.readonly
			or info.unstable
			or info.resume_error
			or A.persist_error
			or A.persist_inflight > 0
			or #A.pending > 0
		then
			return rejected(failure or "session is not writable and ready")
		end
		if A.busy or (D.compacting and D.compacting()) then
			return { status = "busy" }
		end
		if A.token and A.token:is_cancelled() then
			return rejected("automatic admission is blocked while cancellation settles")
		end
		-- Freeze caller-owned options before the asynchronous run observes them.
		local copied, owned = pcall(function()
			return mare.json.decode(mare.json.encode(opts))
		end)
		if not copied then
			return rejected("Options must be JSON-compatible")
		end
		local before = { run_id = A.run_id, token = A.token, turn_id = A.turn_id }
		local turn_id = D.claim(owned)
		local ok, err = pcall(function()
			D.ctx:spawn(function()
				D.finish(text, owned, turn_id)
			end)
		end)
		if not ok then
			A.busy, A.run_id, A.token, A.turn_id = false, before.run_id, before.token, before.turn_id
			return rejected(tostring(err))
		end
		return { status = "started", turn_id = turn_id }
	end
end
