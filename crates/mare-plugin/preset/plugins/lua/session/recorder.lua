-- session.recorder: what the agent and plugins write into the session (name, plugin
-- records, tool states, messages, request markers, queued inputs);
-- part of the `session` plugin (plugins/session.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, S, session = D.ctx, D.S, D.session
	local new_id, add = D.store.new_id, D.store.add
	local index_update = D.history.index_update

	--- set_name(name) -> true | nil, err. Written before it takes effect; a session without a
	--- file yet keeps it for the first write (naming alone never creates a session).
	function session.set_name(_, _, name)
		name = mare.projection.project(name)
		local ok, err = add({ type = "name", name = name }, S.file ~= nil)
		if not ok then
			return nil, "session write failed: " .. tostring(err)
		end
		S.name = name
		S.name_revision = (S.name_revision or 0) + 1
		index_update()
		ctx.bus:emit("session/named", { name = name })
		return true
	end
	local TRUSTED_FILTERED_KINDS = {
		["permission/preset"] = true,
		["sandbox/mode"] = true,
		["session/transition-initial"] = true,
	}

	--- record(kind, data, opts?) -> true | nil, err: a plugin's own entry outside the message
	--- tree. By default recording alone never creates a session; opts.persist or opts.sync creates it.
	function session.record(_, _, kind, data, opts)
		if type(kind) ~= "string" then
			return nil, "session record kind must be a string"
		end
		local ext_id
		if opts ~= nil then
			if type(opts) ~= "table" then
				return nil, "session record options must be a table"
			end
			for key, value in pairs(opts) do
				if key == "session_id" or key == "generation" then
					if type(value) ~= "string" then
						return nil, "session identity must be strings"
					end
				elseif key == "id" then
					ext_id = value
				elseif (key ~= "persist" and key ~= "sync") or type(value) ~= "boolean" then
					return nil, "session record options accept boolean persist/sync and string id/session_id/generation"
				end
			end
		end
		local ok_id, err_id = D.store.check_new_id(ext_id)
		if not ok_id then
			return nil, err_id
		end
		local owner, owner_err = D.store.check_owner(opts or {}, false)
		if not owner then
			return nil, owner_err
		end
		-- approval records pass the unified redactor before they're written (SPEC §3.3.1)
		if type(kind) == "string" and (kind:find("^permission/") or kind:find("^approval/")) then
			data = mare.text.redact(data)
		end
		data = D.store.copy_from_tool(data)
		local sync = type(opts) == "table" and opts.sync == true
		if sync and (D.disabled or S.readonly or S.unstable) then
			return nil, "durable session writes are unavailable (disabled, read-only or unstable session)"
		end
		local persist = sync or S.file ~= nil or (type(opts) == "table" and opts.persist == true)
		local committed_entry
		local ok, err = D.store.run_host(function(valid)
			if sync and (D.disabled or S.readonly or S.unstable) then
				return nil, "durable session writes are unavailable (disabled, read-only or unstable session)"
			end
			local e = {
				type = "custom",
				kind = kind,
				data = data,
				id = ext_id,
				at = S.leaf or false,
				timestamp = mare.task.now(),
			}
			if D.store.is_reserved_record_kind(kind) then
				e.provenance = "session-host"
			end
			committed_entry = e
			return add(e, persist, sync, valid)
		end, owner)
		if ok and not S.preview then
			local item_id = (type(committed_entry.id) == "string" and committed_entry.id ~= "" and committed_entry.id)
				or mare.crypto.random_hex(8)
			local item = {
				id = item_id,
				type = "custom",
				kind = committed_entry.kind,
				entry_id = committed_entry.id,
				data = committed_entry.data,
				entry = committed_entry,
			}
			ctx.bus:emit("item/started", { item_id = item_id, item = item })
			ctx.bus:emit("item/completed", { item_id = item_id, status = "completed", item = item })
		end
		return ok, err
	end
	function session.add_record(_, _, kind, data, opts)
		local lib = require("mare_lib")
		if type(kind) ~= "string" or kind == "" then
			lib.fail("invalid_arguments", "record kind must be a non-empty string")
		end
		if D.store.is_reserved_record_kind(kind) then
			lib.fail("invalid_arguments", "session.add_record cannot write reserved internal kind: " .. kind)
		end
		if opts ~= nil and type(opts) ~= "table" then
			lib.fail("invalid_arguments", "session.add_record options must be a table")
		end
		opts = opts or {}
		local sync = opts.sync == true
		local persist = opts.persist == true
		local item_id = D.store.new_id()
		local ok, err = session.record(session, ctx, kind, data, {
			id = item_id,
			sync = sync,
			persist = persist,
			session_id = S.id,
			generation = S.generation,
		})
		if not ok then
			lib.fail("persist_failed", tostring(err or "session record write failed"))
		end
		return { item_id = item_id, durable = sync }
	end
	--- Commit model-step state and already validated disclosure messages atomically.
	function session.commit_step(_, _, record, messages, opts)
		if type(opts) ~= "table" or not mare.task.is_token(opts.cancel) then
			return nil, "step commit requires cancellation and session ownership"
		end
		for key in pairs(opts) do
			if key ~= "cancel" and key ~= "session_id" and key ~= "generation" and key ~= "persist" then
				return nil, "unknown step commit option"
			end
		end
		if opts.session_id ~= S.id or opts.generation ~= S.generation then
			return nil, "stale step commit owner"
		end
		if type(opts.persist) ~= "boolean" then
			return nil, "step persist must be boolean"
		end
		if D.disabled and opts.persist then
			return nil, "durable session disabled"
		end
		if S.readonly and opts.persist then
			return nil, "session is read-only"
		end
		local original_messages = messages
		local valid, captured = pcall(mare.activity.capture, function()
			assert(
				type(record) == "table"
					and record.version == 1
					and type(record.id) == "string"
					and type(record.turn_id) == "string"
					and type(record.step) == "number"
					and record.step >= 1
					and record.step % 1 == 0
					and type(record.states) == "table",
				"invalid step record"
			)
			for key in pairs(record) do
				assert(
					key == "version" or key == "id" or key == "turn_id" or key == "step" or key == "states",
					"unknown step record field"
				)
			end
			assert(type(messages) == "table" and #messages <= 128, "invalid disclosure batch")
			for key, message in pairs(messages) do
				assert(
					type(key) == "number" and key >= 1 and key <= #messages and key % 1 == 0,
					"disclosures must be an array"
				)
				assert(
					type(message) == "table" and message.role == "user" and message.notification == true,
					"invalid disclosure message"
				)
				local source = message.context_disclosure
				assert(
					type(source) == "table"
						and type(source.namespace) == "string"
						and #source.namespace <= 128
						and type(source.source) == "string"
						and #source.source <= 128
						and source.step_id == record.id
						and source.state ~= nil
						and message.input_source == source.source,
					"invalid disclosure source"
				)
				assert(type(message.content) == "table" and #message.content >= 1, "invalid disclosure content")
				for _, block in ipairs(message.content) do
					assert(
						type(block) == "table" and block.type == "text" and type(block.text) == "string",
						"disclosure content must be text blocks"
					)
				end
			end
			return { record = record, messages = messages }
		end)
		if not valid then
			return nil, tostring(captured)
		end
		record, messages = captured.record, captured.messages
		local ok_proj, proj_err = pcall(function()
			record = mare.projection.project(record, { preserve_invalid = true })
			for i, message in ipairs(messages) do
				messages[i] = mare.projection.project(message, { preserve_invalid = true })
			end
		end)
		if not ok_proj then
			return nil, tostring(proj_err)
		end
		local owner, generation, leaf = S.id, S.generation, S.leaf
		return D.store.run_host(function(active)
			local entries, ids, next_leaf = {}, {}, leaf
			for i, message in ipairs(messages) do
				local id = new_id()
				ids[i] = id
				entries[#entries + 1] = {
					type = "message",
					id = id,
					parent = next_leaf,
					message = message,
					timestamp = mare.task.now(),
				}
				next_leaf = id
			end
			entries[#entries + 1] = {
				type = "custom",
				kind = "agent/step-state",
				data = record,
				timestamp = mare.task.now(),
			}
			local function check()
				return (not active or active())
					and S.id == owner
					and S.generation == generation
					and (#messages == 0 or S.leaf == leaf)
					and not opts.cancel:is_cancelled()
			end
			local ok, err = D.store.add_batch(entries, check, function()
				if #messages > 0 then
					S.leaf = next_leaf
				end
				for i, message in ipairs(messages) do
					S.ids[message] = ids[i]
					if original_messages[i] then
						S.ids[original_messages[i]] = ids[i]
					end
				end
				S.msg_count = S.msg_count + #messages
			end, { persist = opts.persist, sync = opts.persist, allow_readonly = not opts.persist })
			if not ok then
				return nil, "step commit failed: " .. tostring(err)
			end
			for i, message in ipairs(messages) do
				original_messages[i] = message
			end
			return true
		end, { id = owner, generation = generation })
	end
	--- records(kind, opts?) -> data list of this kind among the loaded entries (file order)
	function session.records(_, _, kind, opts)
		local current = false
		if opts ~= nil then
			if type(opts) ~= "table" then
				return nil, "record read options must be a table"
			end
			local has_owner = opts.session_id ~= nil or opts.generation ~= nil
			for key, value in pairs(opts) do
				if key == "current" then
					if type(value) ~= "boolean" then
						return nil, "invalid record read current option"
					end
					current = value
				elseif (key ~= "session_id" and key ~= "generation") or type(value) ~= "string" then
					return nil, "invalid record read owner"
				end
			end
			if has_owner and (opts.session_id ~= S.id or opts.generation ~= S.generation) then
				return nil, "stale session record owner"
			end
		end
		if current then
			D.history.ensure_full()
		end
		local out = mare.json.array({})
		local entries = current and D.history.events_for(S.leaf) or S.list
		for _, e in ipairs(entries) do
			if e.type == "custom" and e.kind == kind then
				if not TRUSTED_FILTERED_KINDS[kind] or e.provenance == "session-host" then
					out[#out + 1] = e.data
				end
			end
		end
		return out
	end
	function session.list_records(_, _, kind, opts)
		local lib = require("mare_lib")
		if type(kind) ~= "string" or kind == "" then
			lib.fail("invalid_arguments", "record kind must be a non-empty string")
		end
		if opts ~= nil and type(opts) ~= "table" then
			lib.fail("invalid_arguments", "session.list_records options must be a table")
		end
		local branch = opts and opts.branch or nil
		if branch ~= nil and branch ~= "current" and branch ~= "all" then
			lib.fail("invalid_arguments", "branch must be `current` or `all`")
		end
		local rows, err = session.records(session, ctx, kind, { current = branch == "current" })
		if not rows then
			lib.fail("invalid_arguments", tostring(err))
		end
		local projected = mare.projection.project(rows, { preserve_invalid = true })
		return { data = mare.json.array(projected) }
	end
	-- persist every agent message on the current branch
	-- persistence barrier (SPEC §5.1): the agent asks before acting on a message (model
	-- request / tool run) and stops when the write fails — notifications can't fail
	local lib = require("mare_lib")
	local function wrong_owner(ev)
		local owner = ev._session_owner
		if owner and (owner.id ~= S.id or owner.generation ~= S.generation) then
			return { error = "session changed before the agent record could be persisted" }
		end
	end
	local function write_failure(err, qpath, qerr, quarantined_current, quarantined_initial_model)
		return {
			error = "session write failed: " .. tostring(err),
			quarantine_path = qpath,
			quarantine_error = qerr,
			quarantined_current = quarantined_current == true,
			quarantined_initial_model = quarantined_initial_model == true,
		}
	end
	local function has_model_entry()
		for _, entry in ipairs(S.list) do
			if entry.type == "model" then
				return true
			end
		end
		return false
	end
	local function initial_model_entry()
		if S.initial_model_recorded or has_model_entry() then
			return nil, true
		end
		local model = D.follow.llm() and D.follow.llm():current()
		if not model then
			return nil, false
		end
		return { type = "model", model = model.ref, effort = D.follow.llm():raw_effort(), at = false }, true
	end
	function session.persist_message(_, _, ev)
		if type(ev) ~= "table" or type(ev.message) ~= "table" then
			lib.fail("invalid_arguments", "persist_message requires { message = table }")
		end
		local owner = D.store.check_owner(ev, true)
		D.store.check_new_id(ev.id, true)
		local ext_id = ev.id
		local readonly = S.readonly == true
		if not S.initial_model_recorded then
			local entry, recorded = initial_model_entry()
			if entry then
				local ok, err, qpath, qerr, err_code = add(
					entry,
					not readonly and S.file ~= nil,
					nil,
					nil,
					nil,
					ev._skip_initial_model_quarantine and { skip_quarantine = true } or nil
				)
				if not ok then
					D.store.fail_spi(err, qpath, qerr, false, qpath ~= nil, err_code)
				end
			end
			S.initial_model_recorded = recorded
		end
		local id
		local ok, err, qpath, qerr, err_code = D.store.run_host(function(valid)
			if valid and not valid() then
				return D.store.stale_result()
			end
			id = ext_id or new_id()
			local e = {
				type = "message",
				id = id,
				parent = S.leaf,
				message = ev.message,
				queue_id = ev.message._queue_id,
				transition_id = ev.message._transition_id,
				timestamp = mare.task.now(),
			}
			local persist_flag
			if readonly then
				persist_flag = false
			end
			local added, aerr, qp, qe, acode = add(e, persist_flag, not readonly and ev.durable, valid, function()
				S.ids[ev.message] = id
				S.leaf = id
				S.msg_count = S.msg_count + 1
				if not S.preview and ev.message.role == "user" and not ev.message.compaction then
					for _, block in ipairs(ev.message.content or {}) do
						if block.type == "text" then
							S.preview = block.text
							break
						end
					end
				end
			end, ev._skip_quarantine and { skip_quarantine = true } or nil)
			if not added then
				return nil, aerr, qp, qe, acode
			end
			return true
		end, owner)
		if not ok then
			D.store.fail_spi(err, qpath, qerr, qpath ~= nil, false, err_code)
		end
		if readonly then
			return { status = "read_only", id = id }
		end
		-- the index follows the session from its first message (not only at agent/end), so a
		-- crash mid-run still leaves it resumable from /resume
		if ev.message.role == "user" and not ev.message.notification then
			index_update()
		end
		return id
	end
	local function write_request_marker(kind, ev)
		if type(ev) ~= "table" or type(ev.request_id) ~= "string" or ev.request_id == "" then
			lib.fail("invalid_arguments", kind .. " requires nonempty request_id")
		end
		local owner = D.store.check_owner(ev, true)
		D.store.check_new_id(ev.id, true)
		local id = ev.id or new_id()
		if S.readonly then
			return { status = "read_only", id = id }
		end
		local data = { request_id = ev.request_id, attempt = ev.attempt }
		local ok, err, qpath, qerr, err_code = D.store.run_host(function(valid)
			if valid and not valid() then
				return D.store.stale_result()
			end
			local added, aerr, qp, qe, acode = add(
				{ type = "custom", kind = kind, id = id, data = data, timestamp = mare.task.now() },
				S.file ~= nil,
				ev.durable,
				valid,
				nil,
				ev._skip_quarantine and { skip_quarantine = true } or nil
			)
			if not added and S.file then
				return nil, aerr, qp, qe, acode
			end
			return true
		end, owner)
		if not ok then
			D.store.fail_spi(err, qpath, qerr, qpath ~= nil, false, err_code)
		end
		return id
	end
	function session.record_request(_, _, ev)
		return write_request_marker("agent/request", ev)
	end
	function session.record_request_end(_, _, ev)
		return write_request_marker("agent/request-end", ev)
	end
	function session.record_request_aborted(_, _, ev)
		return write_request_marker("agent/request-aborted", ev)
	end
	ctx:on("step/started", function()
		S.step_boundary = #S.list
	end)
	ctx:on("turn/completed", function()
		S.step_boundary = nil
		index_update()
	end)
	-- A successful run is a fork boundary only after its final leaf is durable.
	ctx:on("agent/run-end", function(ev)
		local failure = wrong_owner(ev)
		if failure then
			return failure
		end
		if not S.leaf then
			return true
		end
		local ok, err, qpath, qerr = add({
			type = "custom",
			kind = "agent/run-end",
			data = { session_id = S.id, run_id = ev.run_id, leaf = S.leaf },
			timestamp = mare.task.now(),
		}, nil, true, nil, nil, ev._skip_quarantine and { skip_quarantine = true } or nil)
		if not ok then
			return write_failure(err, qpath, qerr, qpath ~= nil)
		end
		return true
	end)
	-- The canonical input transaction commits accepted messages and the remaining inbox in
	-- one native batch, then publishes both together. Queue notifications are observations.
	function session.commit(_, _, batch, opts)
		opts = opts or {}
		batch = mare.json.decode(mare.json.encode(batch))
		if type(batch) ~= "table" or batch.version ~= 1 or type(batch.messages) ~= "table" then
			return nil, "invalid input commit"
		end
		if type(batch.inbox) == "table" then
			-- Re-project the entire inbox so secrets registered after enqueue never leak into `session/commit-ready`.
			batch.inbox = require("mare_lib").project_inbox(batch.inbox)
		end
		if S.readonly then
			return nil, "cannot durably queue input in a read-only session"
		end
		local owner, generation, leaf = S.id, S.generation, S.leaf
		if (opts.session_id and opts.session_id ~= owner) or (opts.generation and opts.generation ~= generation) then
			return nil, "input owner changed before commit"
		end
		return D.store.run_host(function(active)
			local operation
			if batch.operation then
				local err
				operation, err = D.operations.prepare(batch.operation)
				if not operation then
					return nil, err
				end
			end
			local vote = ctx.policy:decide(
				"session/commit-ready",
				table.pack({ inbox = batch.inbox, messages = batch.messages })
			)
			if not vote or vote.decision ~= "allow" then
				return nil, (vote and vote.reason) or "input commit refused"
			end
			local publication, current, messages = ctx.agent:prepare_commit(batch.inbox, batch.messages, opts.turn_id)
			local entries, ids, next_leaf = {}, {}, leaf
			local initial_model, recorded_initial_model
			if #messages > 0 then
				initial_model, recorded_initial_model = initial_model_entry()
				if initial_model then
					entries[#entries + 1] = initial_model
				end
			end
			for i, message in ipairs(messages) do
				local id = new_id()
				ids[i] = id
				entries[#entries + 1] = {
					type = "message",
					id = id,
					parent = next_leaf,
					message = message,
					queue_id = message._queue_id,
					timestamp = mare.task.now(),
				}
				next_leaf = id
			end
			entries[#entries + 1] = {
				type = "custom",
				kind = "agent/queue",
				data = batch.inbox,
				provenance = "session-host",
				timestamp = mare.task.now(),
			}
			if operation then
				entries[#entries + 1] = operation.entry
			end
			local function valid()
				return (not operation or operation.valid())
					and (not active or active())
					and S.id == owner
					and S.generation == generation
					and (#messages == 0 or S.leaf == leaf)
					and current()
					and (not opts.cancel or not opts.cancel:is_cancelled())
			end
			local ok, err = D.store.add_batch(entries, valid, function()
				S.queue = batch.inbox
				if recorded_initial_model then
					S.initial_model_recorded = true
				end
				if #messages > 0 then
					S.leaf = next_leaf
				end
				for i, message in ipairs(messages) do
					S.ids[message] = ids[i]
					if message.role == "user" then
						S.turn_id = ids[i]
					end
				end
				S.msg_count = S.msg_count + #messages
				if operation then
					operation.install()
				end
				publication()
				if operation then
					operation.complete()
				end
			end)
			if not ok then
				return nil, "input commit failed: " .. tostring(err)
			end
			return {
				messages = messages,
				ids = ids,
				inbox = batch.inbox,
				operation = operation and operation.receipt or nil,
			}
		end, { id = owner, generation = generation })
	end
end
