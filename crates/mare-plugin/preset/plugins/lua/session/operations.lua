-- Generic stable operation results. Claims coordinate callers; only session:commit records
-- receipts, in the same native journal batch as the operation's state change. Neither a
-- claim nor a receipt is an authorization grant.
return function(D)
	local ctx, S, session = D.ctx, D.S, D.session
	local claims = {}
	local function copy(value)
		return mare.json.decode(mare.json.encode(value))
	end
	local function identity(value)
		assert(type(value) == "table", "invalid operation identity")
		local id, kind, fingerprint = value.request_id, value.kind, value.fingerprint
		assert(type(id) == "string" and id ~= "" and #id <= 512, "invalid operation request_id")
		assert(type(kind) == "string" and kind ~= "" and #kind <= 128, "invalid operation kind")
		assert(
			type(fingerprint) == "string" and #fingerprint == 64 and fingerprint:match("^[a-f0-9]+$"),
			"invalid operation fingerprint"
		)
		if value.session_id and value.session_id ~= S.id then
			error("operation owner changed", 0)
		end
		if value.generation and value.generation ~= S.generation then
			error("operation owner changed", 0)
		end
		return { request_id = id, kind = kind, fingerprint = fingerprint, session_id = S.id }
	end
	local function same(a, b)
		return a.kind == b.kind and a.fingerprint == b.fingerprint
	end
	local function key(sid, id)
		return sid .. "\0" .. id
	end
	local function receipt_for(id)
		local receipt = (S.operations or {})[id.request_id]
		if receipt and receipt.session_id == id.session_id then
			if not same(receipt, id) then
				return nil, "operation request_id conflicts with its committed input"
			end
			return receipt
		end
	end
	local function finish(claim, receipt, err)
		if claims[claim.key] ~= claim then
			return
		end
		claims[claim.key] = nil
		claim.finished:cancel()
		for _, waiter in pairs(claim.waiters) do
			waiter:send({ receipt = receipt, error = err })
		end
	end

	function session.claim_operation(_, _, value, cancel)
		local id = identity(value)
		local receipt, err = receipt_for(id)
		if err then
			return nil, err
		end
		if receipt then
			return { status = "replayed", receipt = copy(receipt) }
		end
		assert(type(cancel) == "userdata", "operation claims require their caller cancellation token")
		if cancel:is_cancelled() then
			return nil, "operation caller was cancelled"
		end
		local k = key(id.session_id, id.request_id)
		local pending = claims[k]
		if pending then
			if not same(pending.identity, id) then
				return nil, "operation request_id conflicts with its pending input"
			end
			local tx, rx = mare.task.channel()
			local waiter = {}
			pending.waiters[waiter] = tx
			local cleanup <close> = setmetatable({}, {
				__close = function()
					pending.waiters[waiter] = nil
				end,
			})
			local selected, result = mare.task.select(function()
				return rx:recv()
			end, function()
				cancel:wait()
			end)
			if selected ~= 1 then
				return nil, "operation caller was cancelled"
			end
			if not result or result.error then
				return nil, (result and result.error) or "operation owner was released"
			end
			return { status = "replayed", receipt = copy(result.receipt) }
		end
		local claim = {
			identity = id,
			key = k,
			generation = S.generation,
			claim_id = mare.crypto.random_hex(16),
			waiters = {},
			finished = mare.task.token(),
			cancel = cancel,
		}
		claims[k] = claim
		local watching, watch_error = pcall(ctx.spawn, ctx, function()
			local selected = mare.task.select(function()
				cancel:wait()
			end, function()
				claim.finished:wait()
			end)
			if selected == 1 then
				finish(claim, nil, "operation caller was cancelled before commit")
			end
		end)
		if not watching then
			finish(claim, nil, tostring(watch_error))
			return nil, tostring(watch_error)
		end
		return {
			status = "claimed",
			request_id = id.request_id,
			session_id = id.session_id,
			generation = claim.generation,
			claim_id = claim.claim_id,
		}
	end

	function session.release_operation(_, _, value, reason)
		if type(value) ~= "table" then
			return false
		end
		local claim = claims[key(value.session_id or S.id, value.request_id or "")]
		if not claim or claim.claim_id ~= value.claim_id then
			return false
		end
		finish(claim, nil, tostring(reason or "operation ended before commit"))
		return true
	end

	local function prepare(value)
		local id = identity(value)
		local known, err = receipt_for(id)
		if err then
			return nil, err
		end
		if known then
			return nil, "operation is already committed; claim its recorded result"
		end
		local claim = claims[key(id.session_id, id.request_id)]
		if not claim or claim.claim_id ~= value.claim_id or claim.generation ~= S.generation then
			return nil, "operation claim became stale"
		end
		if value.result == nil then
			return nil, "operation commit requires its complete result"
		end
		local receipt = copy({
			version = 1,
			session_id = id.session_id,
			request_id = id.request_id,
			kind = id.kind,
			fingerprint = id.fingerprint,
			result = value.result,
		})
		local function valid()
			return claims[claim.key] == claim
				and S.id == id.session_id
				and S.generation == claim.generation
				and not claim.cancel:is_cancelled()
		end
		return {
			entry = { type = "custom", kind = "session/operation", data = receipt, timestamp = mare.task.now() },
			receipt = receipt,
			valid = valid,
			install = function()
				S.operations = S.operations or {}
				S.operations[id.request_id] = copy(receipt)
			end,
			complete = function()
				finish(claim, receipt)
			end,
		}
	end
	ctx:effect(function()
		return function()
			for _, claim in pairs(claims) do
				finish(claim, nil, "session operation owner was disposed")
			end
		end
	end, "session operation claims")
	return { prepare = prepare }
end
