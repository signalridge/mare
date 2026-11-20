-- agent.service_session: session revision, adoption, resume, queue, and state methods on the `agent` service.
return function(S)
	local ctx, cfg, A, persist, D, agent = S.ctx, S.cfg, S.A, S.persist, S.D, S.agent

	-- The token belongs to this provider instance. Snapshot the raw table graph because
	-- messages() exposes mutable tables, including nested message content.
	-- Identity and contents are both checked; cycles and shared tables are supported.
	local revisions = setmetatable({}, { __mode = "k" })
	local function roots()
		return {
			A.session_id,
			A.messages,
			A.tool_states,
			A.resume_request,
			A.steer,
			A.follow,
			A.pending,
			A.persist_error,
			A.persist_inflight,
		}
	end
	local table_revision = require("mare_lib.table_revision")
	function agent.session_revision(_, _)
		local current = roots()
		local token = {}
		revisions[token] = { roots = current, graph = table_revision.snapshot(current) }
		return token
	end
	function agent.check_session_revision(_, _, token)
		if #A.pending > 0 or A.persist_error or A.persist_inflight > 0 then
			return false
		end
		local revision = revisions[token]
		if not revision then
			return false
		end
		local current = roots()
		for i = 1, 9 do
			if not rawequal(current[i], revision.roots[i]) then
				return false
			end
		end
		return table_revision.unchanged(revision.graph)
	end
	-- Session publication: deliberately synchronous and event-free. The session plugin
	-- emits messages-replaced after its state and writer have been installed together.
	function agent.adopt_session(_, _, snapshot)
		if mare.exec.current() then
			error("agent session publication is unavailable inside a tool call", 0)
		end
		if
			type(snapshot) ~= "table"
			or type(snapshot.id) ~= "string"
			or type(snapshot.messages) ~= "table"
			or type(snapshot.tool_states) ~= "table"
		then
			error("invalid prepared agent session", 0)
		end
		local queue = snapshot.queue
		if queue ~= nil and type(queue) ~= "table" then
			error("invalid session queue", 0)
		end
		local steer, queued = queue and queue.steer or {}, queue and queue.follow or {}
		if type(steer) ~= "table" or type(queued) ~= "table" then
			error("invalid session queue", 0)
		end
		if not agent.check_session_revision(nil, nil, snapshot.revision) then
			require("mare_lib").fail("stale_session", "agent context changed during session preparation")
		end
		-- Build everything that can fail before the first mutation.
		local follow = mare.json.array()
		for _, t in ipairs(steer) do
			follow[#follow + 1] = t
		end
		for _, t in ipairs(queued) do
			follow[#follow + 1] = t
		end
		A.session_id = snapshot.id
		A.messages = snapshot.messages
		A.tool_states = snapshot.tool_states
		A.resume_request = nil
		A.steer, A.follow = mare.json.array(), follow
		A.next_turn, A.pending_custom = {}, {}
	end

	function agent.set_messages(_, _, msgs, opts)
		A.messages = msgs or {}
		A.next_turn, A.pending_custom = {}, {}
		if not (opts and opts.notify == false) then
			ctx.bus:emit("agent/messages-replaced", { messages = A.messages })
		end
	end
	--- restore recorded tool call states (session resume): orphan calls get their outcome
	function agent.set_tool_states(_, _, states)
		A.tool_states = states or {}
	end
	function agent.set_session_id(_, _, id)
		A.session_id = id
	end
	--- restore a request that never got a reply (session resume after a crash, SPEC §3.6 part
	--- four): record `aborted`, count the attempt and persist it first, then retry with backoff
	--- (TUI: automatically once idle; other frontends: on continue). Past `request_retries` it
	--- stays "request interrupted" for the user. Half-written tool calls / thinking were never
	--- stored, so nothing of it runs or is resent. opts.clean: the session was closed cleanly
	--- after the marker (shutdown mid-request) — not a crash, so the attempt isn't counted
	--- (pi durable counts only real crashes).
	function agent.set_pending_request(self, caller, rec, opts)
		if type(rec) ~= "table" or type(rec.request_id) ~= "string" then
			A.resume_request = nil
			return
		end
		local prev = math.floor(tonumber(rec.attempt) or 0)
		local clean = type(opts) == "table" and opts.clean == true
		local attempt = clean and prev or prev + 1
		local function notify_reset(ok, reset_path)
			if ok and reset_path then
				local note = ("crash guard state was corrupt and reset (backup: %s); crash counts were cleared"):format(
					tostring(reset_path)
				)
				mare.log("warn", note)
				if mare.ui and mare.ui.notify then
					mare.ui.notify(note, "warning")
				end
			end
		end
		if clean then
			-- the session closed cleanly: a crash-guard mark still left for this request is no
			-- crash (the next begin must not count one); earlier real crashes keep their count
			notify_reset(pcall(mare.crash.release, "req:" .. rec.request_id))
		end
		local ok, err = persist({
			kind = "request-aborted",
			durable = true,
			payload = { request_id = rec.request_id, attempt = prev },
		})
		if not ok then
			return nil, err
		end
		if attempt > cfg.request_retries then
			A.resume_request = nil
			notify_reset(pcall(mare.crash.finish, "req:" .. rec.request_id))
			ctx.bus:emit("notice", {
				level = "warning",
				text = ("the last request was interrupted %d times; not retried automatically — /continue or a new prompt"):format(
					prev
				),
			})
			return
		end
		ok, err =
			persist({ kind = "request", durable = true, payload = { request_id = rec.request_id, attempt = attempt } })
		if not ok then
			return nil, err
		end
		A.resume_request = { id = rec.request_id, attempt = attempt }
		ctx.bus:emit("agent/request-resumed", { request_id = rec.request_id, attempt = attempt, clean = clean or nil })
		if mare.mode == "tui" then
			local delay = math.min(cfg.request_retry_base_ms * 2 ^ (attempt - 1), cfg.request_retry_max_ms)
			ctx:spawn(function()
				mare.task.sleep(delay)
				if A.resume_request and not A.busy and agent.interrupted(self, caller) then
					agent.continue(self, caller)
				end
			end)
		end
	end
	function agent.pending_request(_, _)
		return A.resume_request
	end
	--- restore queued inputs (session resume after a crash): they run as follow-ups
	function agent.set_queued(_, _, q)
		D.inputs.restore(q)
	end

	local function queue_image_meta(img)
		local safe = mare.projection.project(img)
		local mime = (type(safe.mime) == "string" and safe.mime ~= "" and safe.mime)
			or (type(safe.mime_type) == "string" and safe.mime_type ~= "" and safe.mime_type)
			or "image/png"
		return {
			mime = mime,
			path = type(safe.path) == "string" and safe.path or nil,
			size = type(safe.size) == "number" and math.floor(safe.size) or nil,
		}
	end

	local function queue_view_content(blocks)
		if type(blocks) ~= "table" or #blocks == 0 then
			return nil
		end
		local out = {}
		for _, block in ipairs(blocks) do
			if type(block) == "table" then
				if block.type == "image" then
					local meta = queue_image_meta(block)
					meta.type = "image"
					out[#out + 1] = meta
				else
					out[#out + 1] = mare.projection.project(block)
				end
			end
		end
		return mare.json.array(out)
	end

	local function queue_view_item(delivery, item)
		local safe_text, safe_images =
			D.inputs.project_entry_fields(type(item.text) == "string" and item.text or "", item.images, nil)
		local images = {}
		for _, img in ipairs(safe_images or {}) do
			if type(img) == "table" then
				images[#images + 1] = queue_image_meta(img)
			end
		end
		return {
			input_id = tostring(item.id or ""),
			delivery = delivery,
			text = type(safe_text) == "string" and safe_text or "",
			content = queue_view_content(item.content),
			images = mare.json.array(images),
		}
	end

	local function queue_view_items(entries, deliveries)
		local items = {}
		for i, item in ipairs(entries) do
			items[#items + 1] = queue_view_item(deliveries[i], item)
		end
		return items
	end
	if type(D.inputs) == "table" then
		D.inputs.queue_view_items = queue_view_items
	end

	function agent.queued(_, _)
		return D.inputs.snapshot()
	end
	function agent.queue_list(_, _)
		local entries, deliveries = D.inputs.list_entries(D.inputs.snapshot())
		return { data = mare.json.array(queue_view_items(entries, deliveries)) }
	end
	function agent.delete_queued(_, _, input_id)
		local removed = D.inputs.mutate(function(q)
			local item, delivery = D.inputs.remove_entry(q, input_id)
			if item then
				return queue_view_item(delivery, item), true
			end
			return nil, false
		end)
		if not removed then
			require("mare_lib").fail("agent.unknown_input", "queue item not found: " .. tostring(input_id))
		end
		return removed
	end
	function agent.queue_clear(_, _)
		local cancelled = D.inputs.mutate(function(q)
			local entries, deliveries = D.inputs.drain_entries(q)
			local items = queue_view_items(entries, deliveries)
			return items, #items > 0
		end)
		return { cancelled = mare.json.array(cancelled) }
	end
	function agent.prepare_commit(_, _, q, messages, turn_id)
		return D.inputs.prepare(q, messages, turn_id)
	end
	function agent.edit_queued(_, _, id, text, images, image_markers)
		return D.inputs.mutate(function(q)
			if text == nil then
				local removed = D.inputs.remove_entry(q, id) ~= nil
				return removed, removed
			end
			local item = D.inputs.find_entry(q, id)
			if item then
				-- Project edited fields along the same path as `entry` before `session/commit-ready`
				-- or `queued()` observes them, and drop stale prebuilt `content`.
				item.text, item.images, item.image_markers = D.inputs.project_entry_fields(text, images, image_markers)
				item.content = nil
				return true
			end
			return false, false
		end)
	end
	function agent.move_queued(_, _, target)
		assert(target == "steer" or target == "follow", "invalid queue target")
		return D.inputs.mutate(function(q)
			local all = D.inputs.drain_entries(q)
			q[target] = all
		end)
	end
	--- the persistence fault (SPEC §3.6 part four): the error of the session write that
	--- failed, nil once the missing records are written again
	function agent.persist_error(_, _)
		return A.persist_error or (A.persist_inflight > 0 and "session persistence in progress" or nil)
	end
	function agent.state(_, _)
		local handled, routed = S.route_frontend("state")
		if handled then
			return routed
		end
		local m = ctx.llm:current()
		return {
			busy = A.busy,
			turn_id = A.busy and A.turn_id or nil,
			turn_cancelled = A.token ~= nil and A.token:is_cancelled() or false,
			model = m and m.ref,
			effort = ctx.llm:effort(),
			message_count = #A.messages,
			session_id = A.session_id,
			queued = #A.steer + #A.follow,
		}
	end
end
