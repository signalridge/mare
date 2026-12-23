-- agent.receipts: `request_id` idempotency for the `agent` service: in-memory request receipts and
-- claims, atomic session operation receipts, and the queue admission that commits them;
-- part of the `agent` plugin, stateless (callers pass the service state `s` and receipt stores).
local load_typed_err = require("mare_lib").lazy(function()
	return require("agent.typed_err")
end)

local function typed_err(...)
	return load_typed_err()(...)
end

local function enqueue(s, queue, text, opts, operation, on_commit, expected_owner, sess_override)
	local kind = queue == s.A.steer and "steer" or "follow_up"
	local entry = s.entry(text, opts)
	local ok, err = pcall(
		s.D.inputs.mutate,
		function(q)
			q[kind][#q[kind] + 1] = entry
			local op
			if type(operation) == "function" then
				op = operation(entry.input_id)
			elseif operation ~= nil then
				op = operation
			else
				op = opts and opts.operation or nil
			end
			return true, true, op
		end,
		kind == "steer" and s.A.turn_id or nil,
		function()
			if on_commit then
				on_commit(entry.input_id)
			end
			if opts and opts.turn_id then
				pcall(s.ctx.bus.emit, s.ctx.bus, "agent/commit", { turn_id = opts.turn_id, kind = "queued" })
			end
		end,
		opts and opts.cancel,
		expected_owner,
		sess_override
	)
	if not ok then
		return nil, err, entry.input_id
	end
	return entry.input_id
end

local function copy_result(val)
	if type(val) ~= "table" then
		return val
	end
	local out = {}
	for k, v in pairs(val) do
		out[k] = copy_result(v)
	end
	if mare.json.is_array(val) then
		return mare.json.array(out)
	end
	return out
end

local function session_receipt_key(s)
	local session = s.D.follow.session()
	local info = session and session:info()
	if info then
		return tostring(info.session_id or "")
	end
	return tostring(s.A.session_id or "")
end

local function op_cancel_token(opts)
	if opts and type(opts.cancel) == "userdata" then
		return opts.cancel
	end
	return mare.task.token()
end

local function valid_receipt_result(receipt, rid, kind, fp)
	if type(receipt) ~= "table" then
		return false
	end
	if receipt.request_id ~= rid or receipt.kind ~= kind or receipt.fingerprint ~= fp then
		return false
	end
	local res = receipt.result
	if type(res) ~= "table" then
		return false
	end
	if kind == "agent.enqueue" and (type(res.input_id) ~= "string" or res.input_id == "") then
		return false
	end
	return true
end

local function replay_result_table(receipt_res)
	local dup = copy_result(receipt_res or {})
	if type(dup) == "table" then
		dup.duplicate = true
		if type(dup.removed) == "table" then
			mare.json.array(dup.removed)
		end
	end
	return dup
end

local function begin_session_op(s, rid, kind, fp, opts, on_error, expected_owner, sess_override)
	if not rid then
		return nil, false
	end
	local session = sess_override or s.D.follow.session()
	if not (session and type(session.claim_operation) == "function") then
		if opts and (opts.require_claim or opts.return_typed_error) then
			local msg = "session provider does not support atomic idempotency receipts"
			if opts.return_typed_error then
				return nil, false, typed_err("rejected", msg, "pre_commit")
			end
			if on_error then
				on_error(msg)
			end
			error(msg, 0)
		end
		return nil, false
	end
	local identity = {
		request_id = rid,
		kind = kind,
		fingerprint = fp,
		owner = expected_owner and expected_owner.owner or nil,
	}
	local claim, claim_err, claim_code = session:claim_operation(identity, op_cancel_token(opts))
	if not claim then
		local lib = require("mare_lib")
		local err_str = tostring(claim_err)
		if claim_code == "conflict" or (claim_code == nil and err_str:find("conflict", 1, true)) then
			local _, err_obj = pcall(
				lib.fail,
				"request_id_conflict",
				("request_id %q was already used for a different payload"):format(rid)
			)
			if on_error then
				on_error(err_obj)
			end
			error(err_obj, 0)
		end
		if opts and opts.return_typed_error then
			return nil, false, typed_err(claim_code or "rejected", claim_err, "pre_commit")
		end
		if on_error then
			on_error(claim_err)
		end
		error(claim_err, 0)
	end
	if claim.status == "replayed" then
		if not valid_receipt_result(claim.receipt, rid, kind, fp) then
			local msg = "session provider returned an invalid operation receipt"
			if opts and opts.return_typed_error then
				return nil, false, typed_err("invalid_operation_receipt", msg, "pre_commit")
			end
			if on_error then
				on_error(msg)
			end
			error(msg, 0)
		end
		return copy_result(claim.receipt.result), true
	end
	local state = { committed = false }
	local guard = setmetatable({}, {
		__close = function()
			if not state.committed and session.release_operation then
				pcall(session.release_operation, session, claim, "aborted before commit")
			end
		end,
	})
	return {
		claim = claim,
		identity = identity,
		session = session,
		state = state,
		guard = guard,
	}, false
end

local function build_session_op(session_op, result)
	if not session_op then
		return nil
	end
	return {
		request_id = session_op.identity.request_id,
		kind = session_op.identity.kind,
		fingerprint = session_op.identity.fingerprint,
		claim_id = session_op.claim.claim_id,
		result = result,
	}
end

local function validate_request_id(opts)
	if not opts or opts.request_id == nil then
		return nil
	end
	local rid = opts.request_id
	if type(rid) ~= "string" or #rid == 0 or #rid > 512 then
		require("mare_lib").fail("invalid_arguments", "request_id must be a non-empty string up to 512 bytes")
	end
	return rid
end

local function settled_receipt(store, skey, rid, fp)
	local by_req = store[skey]
	local rec = by_req and by_req[rid]
	if not rec then
		return nil
	end
	if rec.fingerprint ~= fp then
		require("mare_lib").fail(
			"request_id_conflict",
			("request_id %q was already used for a different payload"):format(rid)
		)
	end
	local dup = copy_result(rec.result)
	if type(dup) == "table" then
		dup.duplicate = true
	end
	return dup
end

local function record_receipt(store, skey, rid, fp, result)
	if not rid then
		return
	end
	local by_req = store[skey]
	if not by_req then
		by_req = {}
		store[skey] = by_req
	end
	by_req[rid] = { fingerprint = fp, result = copy_result(result) }
end

local function replay_of(settled)
	if settled.err ~= nil then
		error(settled.err, 0)
	end
	local dup = copy_result(settled.result)
	if type(dup) == "table" then
		dup.duplicate = true
	end
	return dup
end

-- In-memory `request_id` idempotency shared by `agent.prompt` and `agent.steer`, checked before
-- anything else runs (frontend routing included). A settled receipt replays with
-- `duplicate = true`; a resend while the first request is still in flight waits for its outcome;
-- a different payload under the same id is `request_id_conflict`. Returns `nil, replay` for a
-- resend, else a claim: `claim.ok(result)` records the receipt, `claim.err(err)` hands the error
-- to waiting resends (first outcome wins), and closing `claim.guard` unsettled fails them.
local function claim_request(receipts, pending, skey, rid, fp, what)
	local replayed = settled_receipt(receipts, skey, rid, fp)
	if replayed then
		return nil, replayed
	end
	local by_pending = pending[skey]
	local inflight = by_pending and by_pending[rid]
	if inflight then
		if inflight.fingerprint ~= fp then
			require("mare_lib").fail(
				"request_id_conflict",
				("request_id %q was already used for a different %s"):format(rid, what)
			)
		end
		if inflight.settled ~= nil then
			return nil, replay_of(inflight.settled)
		end
		local tx, rx = mare.task.channel()
		inflight.waiters[#inflight.waiters + 1] = tx
		return nil, replay_of(rx:recv())
	end
	if not by_pending then
		by_pending = {}
		pending[skey] = by_pending
	end
	local entry = { fingerprint = fp, waiters = {}, settled = nil }
	by_pending[rid] = entry
	local function publish(msg)
		if entry.settled ~= nil then
			return
		end
		entry.settled = msg
		for _, w in ipairs(entry.waiters) do
			w:send(msg)
		end
	end
	local claim = {}
	function claim.ok(result)
		if entry.settled == nil then
			record_receipt(receipts, skey, rid, fp, result)
		end
		publish({ result = copy_result(result) })
	end
	function claim.err(err_val)
		publish({ err = err_val })
	end
	claim.guard = setmetatable({}, {
		__close = function()
			if pending[skey] and pending[skey][rid] == entry then
				pending[skey][rid] = nil
			end
			publish({ err = what .. " cancelled before completion" })
		end,
	})
	return claim
end

return {
	enqueue = enqueue,
	copy_result = copy_result,
	session_receipt_key = session_receipt_key,
	valid_receipt_result = valid_receipt_result,
	replay_result_table = replay_result_table,
	begin_session_op = begin_session_op,
	build_session_op = build_session_op,
	validate_request_id = validate_request_id,
	settled_receipt = settled_receipt,
	record_receipt = record_receipt,
	claim_request = claim_request,
}
