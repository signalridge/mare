-- tools.pipeline: validation, result truncation and the guarded execution pipeline
-- (tools.execute); part of the `tools` plugin (plugins/tools.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local protected_call = pcall
	local MAX_LINES, MAX_BYTES = cfg.max_lines, cfg.max_bytes
	local policy_binding = require("mare_lib").policy_binding
	local tools, registry = D.registry.tools, D.registry.registry
	local policy_version, snapshot_hash = D.approval.policy_version, D.approval.snapshot_hash
	local approve, granted, denied_text = D.approval.approve, D.approval.granted, D.approval.denied_text

	--- SPEC §5.5 / pi truncate.ts: 2000 lines or 50KB, keep head and tail, mark the omission.
	local function truncate_text(text, max_lines, max_bytes, line_chars)
		local out, info = mare.text.truncate(text, {
			max_lines = max_lines,
			max_bytes = max_bytes,
			keep = "middle",
			max_line_chars = line_chars or 0,
		})
		if info.truncated then
			-- say exactly which lines are shown (the bash notice adds the full-output file)
			local h, t, n = info.head_lines or 0, info.tail_lines or 0, info.total_lines
			local which = t > 0 and h > 0 and ("lines 1-%d and %d-%d"):format(h, n - t + 1, n)
				or t > 0 and ("lines %d-%d"):format(n - t + 1, n)
				or ("lines 1-%d"):format(h)
			out = out .. ("\n[output truncated: showing %s of %d]"):format(which, n)
		end
		return out, info.truncated
	end

	--- Every result goes through the same budget (SPEC §5.5–5.6): plain strings and
	--- structured content blocks alike; text blocks share one line/byte budget.
	local function truncate_result(res)
		if type(res.output_notice) == "string" and type(res.content) == "string" then
			res.content = mare.text.retain(
				res.content,
				{ max_bytes = MAX_BYTES, max_lines = MAX_LINES, suffix = res.output_notice }
			)
			return res
		end
		if res.no_truncate then
			return res
		end
		if type(res.content) == "string" then
			local text, cut = truncate_text(res.content, MAX_LINES, MAX_BYTES, res.max_line_chars)
			res.content = text
			res.truncated = cut or nil
		elseif type(res.content) == "table" then
			local lines_left, bytes_left = MAX_LINES, MAX_BYTES
			for _, b in ipairs(res.content) do
				if type(b) == "table" and b.type == "text" and type(b.text) == "string" then
					if lines_left <= 0 or bytes_left <= 0 then
						b.text = "[output truncated]"
						res.truncated = true
					else
						local text, cut = truncate_text(b.text, lines_left, bytes_left, res.max_line_chars)
						b.text = text
						res.truncated = res.truncated or cut or nil
						local _, nl = string.gsub(text, "\n", "")
						lines_left = lines_left - nl - 1
						bytes_left = bytes_left - #text
					end
				end
			end
		end
		return res
	end

	--- The guarded pipeline every tool call takes (SPEC §3.2 / §3.6; Codex hook_runtime →
	--- exec_policy → orchestrator, dsh pipeline.ts argument freezing). It lives here, in the
	--- built-in Lua tools service, so an agent using this service takes the same checks:
	---   1. `tool/rewrite` (strict chain) → schema validation;
	---   2. freeze a snapshot {arguments, cwd, sandbox requirement, policy version, tool
	---      definition version} + hash;
	---   3. `tool/before` votes on the snapshot (votes can't rewrite); `ask` → approval bound to
	---      the snapshot hash;
	---   4. right before running, re-check hash, cwd, policy version and tool definition; any
	---      change voids the approval and the call starts over at step 1 (at most 3 times);
	---   5. `on_state("started")` must be persisted, then the tool runs in a core execution
	---      context with the voted sandbox (capability matching happens there).
	--- Returns (result, frozen call, sandbox). Errors refused before running carry `refused`.
	local function definition_current(def)
		local check = def.is_current or def._is_current
		if not check then
			return true
		end
		local ok, current = pcall(check)
		return ok and current == true
	end

	local function metadata_current(def, info)
		return rawget(info, "side_effect") == def.side_effect
			and rawget(info, "idempotent") == def.idempotent
			and rawget(info, "unconfined") == def.unconfined
			and rawget(info, "permission_request") == (def.permission_request == true)
			and rawget(info, "command_tool") == (def.command_tool == true)
	end

	local function guarded(call, opts, def, info)
		if not definition_current(def) then
			return { content = "Tool call blocked: tool definition changed", is_error = true, refused = true }
		end
		local token = opts.declarations and opts.declarations[call.name] or nil
		local record = token and D.registry.resolve_binding(token) or nil
		if opts.declarations and (not record or record.definition ~= def or record.version ~= def._version) then
			return {
				content = "Tool call blocked: tool was not declared in this request or its definition changed",
				is_error = true,
				refused = true,
			}
		end
		local schema = record and record.schema or def._schema
		if not schema then
			return {
				content = "Tool call blocked: dynamic schema requires a request declaration",
				is_error = true,
				refused = true,
			}
		end
		local schema_fingerprint = schema:fingerprint()
		-- freeze by value: nobody holding the caller's table (or the voted copy) can change what runs
		local function clone(v)
			return mare.json.decode_lossless(mare.json.encode_strict(v))
		end
		local args = call.arguments
		local pristine = clone(args)
		local requested = opts.sandbox
		for _ = 1, 3 do
			do
				if not definition_current(def) then
					return { content = "Tool call blocked: tool definition changed", is_error = true, refused = true }
				end
				local rewritten, rerr =
					ctx:rewrite("tool/rewrite", { id = call.id, name = call.name, arguments = clone(pristine) })
				if rerr then
					return { content = "Tool call blocked: " .. tostring(rerr), is_error = true, refused = true }
				end
				local valid, verr = pcall(schema.validate, schema, rewritten)
				if not valid then
					return { content = "Invalid arguments: " .. tostring(verr), is_error = true, refused = true }
				end
				local snap = {
					id = call.id,
					name = call.name,
					arguments = clone(rewritten), -- what runs: never handed to listeners
					cwd = def.uses_shell_cwd and tools.cwd() or mare.cwd,
					sandbox = requested,
					policy_version = policy_version(),
					tool_version = def._version,
					schema = schema_fingerprint,
				}
				snap.hash = snapshot_hash(snap)
				-- the same call independent of policy changes: a sub-agent's approved escalation
				-- (answered by the parent) is recorded against it by the host (SPEC §5.9 part six)
				local approval_key = snapshot_hash({
					name = snap.name,
					arguments = snap.arguments,
					cwd = snap.cwd,
					sandbox = snap.sandbox,
					policy_version = "",
					tool_version = snap.tool_version,
					schema = schema_fingerprint,
				})
				-- the frozen call: one table for the vote, the approval and its result event
				local frozen = {
					id = call.id,
					name = call.name,
					arguments = clone(snap.arguments),
					snapshot = snap.hash,
					approval_key = approval_key,
					schema = schema:value(),
					cwd = snap.cwd, -- permission rules with a `cwd` limit check this directory
				}
				if not definition_current(def) then
					return { content = "Tool call blocked: tool definition changed", is_error = true, refused = true },
						frozen
				end
				local function frame_current()
					return rawget(frozen, "id") == snap.id
						and call.id == snap.id
						and rawget(frozen, "name") == snap.name
						and rawget(frozen, "cwd") == snap.cwd
						and rawget(frozen, "snapshot") == snap.hash
						and rawget(frozen, "approval_key") == approval_key
				end
				local expected_binding
				if info.permission_request or snap.arguments.additional_permissions ~= nil then
					expected_binding = policy_binding({
						id = snap.id,
						name = snap.name,
						cwd = snap.cwd,
						arguments = snap.arguments,
						snapshot = snap.hash,
						approval_key = approval_key,
					}, {
						side_effect = def.side_effect,
						idempotent = def.idempotent,
						unconfined = def.unconfined,
						permission_request = def.permission_request == true,
					})
				end
				local verdict = ctx:policy("tool/before", frozen, info)
				if not metadata_current(def, info) or not frame_current() then
					return {
						content = "Tool call blocked: tool metadata changed during policy evaluation",
						is_error = true,
						refused = true,
					},
						frozen
				end
				if not definition_current(def) then
					return { content = "Tool call blocked: tool definition changed", is_error = true, refused = true },
						frozen
				end
				-- Approval callbacks see `verdict`; keep the effective grant detached from it.
				local sandbox = verdict.sandbox_grant ~= nil and clone(verdict.sandbox_grant) or nil
				for _, constraint in ipairs(verdict.sandboxes or {}) do
					sandbox = mare.proc.sandbox.intersect(sandbox, constraint) or sandbox
				end
				if requested ~= nil then
					-- a caller can only narrow what the vote decided (nil = the session's current
					-- policy); "off" never wins an intersection
					sandbox = mare.proc.sandbox.intersect(sandbox, requested) or sandbox
				end
				local permission_constraints, permission_scope, effective_permissions, approval_constraints, approval_sandbox
				if verdict.decision == "ask" then
					local service = ctx:inject("permissions")
					if service and service.describe_request then
						verdict.requested_permissions, verdict.permission_scope =
							service:describe_request(frozen, expected_binding)
					end
					local a =
						approve(frozen, info, verdict, opts.approve, opts.cancel, snap.policy_version, schema:value())
					if a.decision == "retry" then
						goto retry
					end
					if snap.arguments.additional_permissions ~= nil or snap.arguments.sandbox_permissions ~= nil then
						if a.unavailable ~= nil then
							assert(type(a.unavailable) == "boolean", "invalid approval unavailable flag")
							if a.unavailable then
								a.decision = "unavailable"
							end
						end
						if a.abort ~= nil then
							assert(type(a.abort) == "boolean", "invalid approval abort flag")
							if a.abort then
								a.decision = "abort"
							end
						end
						if a.grant ~= nil then
							assert(a.decision == "allow" and granted(a.grant), "invalid approval grant")
							a.decision = a.grant
						end
						local fields = {
							decision = true,
							grant = true,
							abort = true,
							unavailable = true,
							reason = true,
							source = true,
							amendment = true,
							sandbox = true,
							sandbox_constraints = true,
							permissions = true,
							permission_constraints = true,
							scope = true,
							outcome = true,
						}
						for key in pairs(a) do
							assert(fields[key], "unknown permission approval field: " .. tostring(key))
						end
					end
					approval_constraints = a.sandbox_constraints and clone(a.sandbox_constraints) or nil
					approval_sandbox = a.sandbox ~= nil and clone(a.sandbox) or nil
					permission_constraints = a.permission_constraints and clone(a.permission_constraints) or nil
					if a.permissions then
						permission_constraints = permission_constraints or {}
						table.insert(permission_constraints, clone(a.permissions))
					end
					permission_scope = a.scope
						or ((a.decision == "allow_session" or a.decision == "allow_amend") and "session" or nil)
						or (
							snap.arguments.additional_permissions ~= nil
								and (info.permission_request or snap.arguments.scope ~= nil)
								and "turn"
							or nil
						)
					local permission_service = ctx:inject("permissions")
					local constrained_permissions = a.permissions ~= nil
						or (
							a.permission_constraints ~= nil
							and (type(a.permission_constraints) ~= "table" or next(a.permission_constraints) ~= nil)
						)
					assert(
						not (constrained_permissions and def.unconfined),
						"partial permission constraints cannot confine an unconfined tool"
					)
					if constrained_permissions or info.permission_request then
						assert(
							permission_service and permission_service.resolve_request,
							"permission resolver unavailable; refusing structured grant"
						)
					end
					if granted(a.decision) and permission_service and permission_service.resolve_request then
						local _sandbox, resolved_scope
						effective_permissions, _sandbox, resolved_scope = permission_service:resolve_request(
							frozen,
							permission_constraints,
							permission_scope,
							expected_binding
						)
						if effective_permissions then
							permission_scope = resolved_scope
						end
						if constrained_permissions or info.permission_request then
							assert(effective_permissions, "permission approval requires a frozen permission request")
						end
					end
					if
						permission_scope == "turn" and (a.decision == "allow_session" or a.decision == "allow_amend")
					then
						a.decision, a.amendment = "allow", nil
					end
					ctx:emit("tool/approval-result", {
						call = frozen,
						info = info,
						decision = a.decision,
						outcome = a.outcome,
						amendment = a.amendment,
						source = a.source,
						reason = a.reason,
						snapshot = snap.hash,
						permissions = (effective_permissions or a.permissions) and clone(
							effective_permissions or a.permissions
						) or nil,
						permission_constraints = permission_constraints and clone(permission_constraints) or nil,
						scope = permission_scope,
					})
					if a.decision == "unavailable" then
						local session = ctx:inject("session")
						if session then
							pcall(session.record, session, "approval/unavailable", {
								call_id = call.id,
								tool = call.name,
								arguments = snap.arguments,
								reason = a.reason,
							})
						end
					end
					if a.decision == "abort" and opts.cancel then
						opts.cancel:cancel()
					end
					if not granted(a.decision) then
						return {
							content = denied_text(a.reason or verdict.reason),
							is_error = true,
							refused = true,
						},
							frozen
					end
					if approval_sandbox ~= nil then
						sandbox = mare.proc.sandbox.intersect(sandbox, approval_sandbox) or sandbox
					end
					for _, constraint in ipairs(approval_constraints or {}) do
						sandbox = mare.proc.sandbox.intersect(sandbox, constraint) or sandbox
					end
				elseif verdict.decision ~= "allow" then
					if verdict.abort and opts.cancel then
						opts.cancel:cancel()
					end
					return {
						content = "Tool call blocked: "
							.. tostring(verdict.reason or verdict.block or "denied by policy"),
						is_error = true,
						refused = true,
					},
						frozen
				elseif sandbox ~= nil and mare.agent and mare.agent.rule_lift then
					-- a sub-agent: a call its parent's rules allow escalates past the inherited
					-- ceiling, like the main agent's (decided host-side, SPEC §5.9 part six)
					mare.agent.rule_lift(frozen, info)
				end
				local permissions = ctx:inject("permissions")
				if info.permission_request then
					assert(
						permissions and permissions.resolve_request,
						"permission resolver unavailable; refusing structured grant"
					)
				end
				if permissions and permissions.resolve_request then
					local narrowed
					effective_permissions, narrowed, permission_scope =
						permissions:resolve_request(frozen, permission_constraints, permission_scope, expected_binding)
					if info.permission_request then
						assert(effective_permissions, "permission grant requires a frozen permission request")
					end
					if effective_permissions then
						sandbox = narrowed
						for _, constraint in ipairs(verdict.sandboxes or {}) do
							sandbox = mare.proc.sandbox.intersect(sandbox, constraint) or sandbox
						end
						if approval_sandbox ~= nil then
							sandbox = mare.proc.sandbox.intersect(sandbox, approval_sandbox) or sandbox
						end
						for _, constraint in ipairs(approval_constraints or {}) do
							sandbox = mare.proc.sandbox.intersect(sandbox, constraint) or sandbox
						end
						if requested ~= nil then
							sandbox = mare.proc.sandbox.intersect(sandbox, requested) or sandbox
						end
					end
				end
				-- re-check right before running: an approval binds this exact snapshot
				local cur = {
					name = call.name,
					arguments = frozen.arguments, -- a listener that mutated the table changes the hash
					cwd = def.uses_shell_cwd and tools.cwd() or mare.cwd,
					sandbox = requested,
					policy_version = policy_version(),
					tool_version = registry[call.name] and registry[call.name]._version,
					schema = schema_fingerprint,
				}
				if
					snapshot_hash(cur) == snap.hash
					and registry[call.name] == def
					and definition_current(def)
					and metadata_current(def, info)
					and frame_current()
				then
					if opts.cancel and opts.cancel:is_cancelled() then
						return { content = "Tool call cancelled", is_error = true, refused = true }, frozen
					end
					return nil,
						frozen,
						sandbox,
						snap.arguments,
						snap.hash,
						approval_key,
						schema_fingerprint,
						effective_permissions,
						permission_scope
				end
				if registry[call.name] ~= def or not definition_current(def) then
					return {
						content = "Tool call blocked: declared tool definition changed",
						is_error = true,
						refused = true,
					},
						frozen
				end
				-- something changed while voting / waiting for approval: start over from the rewrite
				ctx:emit("tool/snapshot-void", { call = frozen, reason = "the call changed before it ran" })
			end
			::retry::
		end
		return {
			content = "Tool call blocked: its arguments, working directory or permission policy kept changing before it could run",
			is_error = true,
			refused = true,
		}
	end

	--- A coded refusal from the sandbox layer (`SANDBOX_INVALID_ROOT`, `SANDBOX_INSUFFICIENT`,
	--- `SANDBOX_UNAVAILABLE`, …) raised while a tool ran: an expected outcome, not a crash. The
	--- result is the code and its one-line reason (which names the fix), without the
	--- "runtime error:" prefix or the Lua traceback; error_code is the code in lower case.
	--- Any other error is left as it is.
	local function coded_failure(err)
		local code, why = tostring(err):match("(SANDBOX_%u[%u_]*):[ \t]*([^\r\n]*)")
		if not code then
			return nil
		end
		why = why:gsub("%s+$", "")
		return { content = code .. ": " .. why, is_error = true, error_code = code:lower() }
	end

	--- execute(call, opts) -> result, frozen_call. The built-in tools service's entry (SPEC
	--- §3.6 part one): rewrite, policy vote, approval, snapshot re-check, persistence hooks and
	--- controlled execution all happen here. opts:
	---   cancel (token) · on_update(partial) · sandbox (can only narrow the voted policy) ·
	---   on_state(call, state, info) -> ok, err: persistence of `prepared` / `started` (a
	---     failure refuses the call with error_code = "persist_failed") ·
	---   approve(call, info, verdict) -> {decision, ...}: replaces the built-in approval UI.
	--- The tool runs inside a core execution context: every mare.fs / proc / http / net call
	--- it makes is checked against the sandbox policy.
	function tools.execute(_, _, call, opts)
		opts = opts or {}
		-- A normal session must not silently skip the prepared/started persistence barrier
		-- when a replacement agent calls this service directly. Ephemeral sessions (including
		-- child mode) have no durable session log and intentionally allow an omitted callback.
		if
			(opts.on_state ~= nil and type(opts.on_state) ~= "function")
			or (opts.on_state == nil and not ((mare.args and mare.args.no_session) or mare.mode == "child"))
		then
			return {
				content = "Not run: persistent sessions require an on_state persistence callback for tool execution.",
				is_error = true,
				error_code = "persist_failed",
				refused = true,
			},
				call
		end
		local def = registry[call.name]
		if not def or (tools.is_disabled and tools.is_disabled(tools, ctx, call.name)) then
			return { content = "Unknown tool: " .. tostring(call.name), is_error = true }
		end
		-- a plugin reload in progress finishes first (the tool may be being replaced)
		ctx:reload_barrier()
		def = registry[call.name]
		if not def then
			return { content = "Unknown tool: " .. tostring(call.name), is_error = true }
		end
		local info = {
			side_effect = def.side_effect,
			idempotent = def.idempotent,
			unconfined = def.unconfined,
			permission_request = def.permission_request == true,
			command_tool = def.command_tool == true,
		}
		local function persisted(state, c)
			if not opts.on_state then
				return true
			end
			local ok, err = opts.on_state(c, state, info)
			if ok then
				return true
			end
			return false,
				{
					content = "Not run: the session can't be saved ("
						.. tostring(err)
						.. "); no tool runs until session writes work again.",
					is_error = true,
					error_code = "persist_failed",
					refused = true,
				}
		end
		local pok, perr = persisted("prepared", call)
		if not pok then
			return perr, call
		end
		local ok, refused, frozen, sandbox, args, approved_hash, approval_key, schema_fingerprint, effective_permissions, permission_scope =
			pcall(guarded, call, opts, def, info)
		if not ok then
			return { content = "Invalid arguments: " .. tostring(refused), is_error = true, refused = true }, call
		end
		if refused then
			return refused, frozen or call
		end
		if opts.cancel and opts.cancel:is_cancelled() then
			return { content = "Tool call cancelled", is_error = true, cancelled = true }, frozen
		end
		def = registry[call.name]
		local execute = def.execute
		if type(execute) ~= "function" then
			return { content = "Tool call blocked: tool implementation is unavailable", is_error = true, refused = true },
				frozen
		end
		-- `started` must be on disk before the call runs (crash recovery must know it may have run)
		local state_ok, sok, serr = pcall(persisted, "started", frozen)
		if not state_ok then
			error(sok)
		end
		if not sok then
			return serr, frozen
		end
		local approved_id, approved_name, approved_cwd = frozen.id, frozen.name, frozen.cwd
		local function approval_current()
			return registry[call.name] == def
				and rawget(frozen, "id") == approved_id
				and call.id == approved_id
				and rawget(frozen, "name") == approved_name
				and rawget(frozen, "cwd") == approved_cwd
				and rawget(frozen, "snapshot") == approved_hash
				and rawget(frozen, "approval_key") == approval_key
				and metadata_current(def, info)
				and definition_current(def)
				and def.execute == execute
				and snapshot_hash({
						name = call.name,
						arguments = frozen.arguments,
						cwd = def.uses_shell_cwd and tools.cwd() or mare.cwd,
						sandbox = opts.sandbox,
						policy_version = policy_version(),
						tool_version = registry[call.name] and registry[call.name]._version,
						schema = schema_fingerprint,
					})
					== approved_hash
		end
		local function changed_refusal()
			return {
				content = "Tool call blocked: its approval changed before execution",
				is_error = true,
				refused = true,
			}
		end
		if not approval_current() then
			return changed_refusal(), frozen
		end
		-- per-call token: cancelled by the caller (Esc) or by the tool's owner being disposed
		if mare.agent and mare.agent.permission_lift then
			mare.agent.permission_lift(frozen)
		end
		local tok = opts.cancel and opts.cancel:child() or mare.task.token()
		local run_cancel = opts.run_cancel or opts.cancel
		-- the call id doubles as an idempotency key (dsh exec.callId): with --no-session there is
		-- no crash recovery, so tools that can dedupe external effects should key on it (SPEC §5.1)
		local tctx = {
			cancel = tok,
			run_cancel = run_cancel,
			update = opts.on_update,
			cwd = mare.cwd,
			call_id = call.id,
			idempotency_key = call.id,
			permissions = effective_permissions,
			permission_scope = permission_scope,
		}
		local running = def._running
		if running then
			running[tok] = true
		end
		local timeout = def.timeout_ms or cfg.timeout_ms
		local permissions = ctx:inject("permissions")
		local scope_grants = permissions and permissions.grants and permissions:grants() or {}
		local ectx = {
			tool = call.name,
			call_id = call.id,
			approval_key = approval_key,
			approval_snapshot = approved_hash,
			cwd = mare.cwd,
			sandbox = sandbox,
			read_grants = effective_permissions and effective_permissions.read or scope_grants.read,
			unconfined = def.unconfined,
		}
		-- dsh timeout-policy: on timeout the call's token is cancelled first, so cooperative tools
		-- (bash: kill the job, return the output so far) stop on their own within the grace
		-- period; a tool that ignores its token is cut off after that
		local timed_out = false
		local deny_read_partial = false
		local function report_partial(res)
			if not deny_read_partial then
				return res
			end
			local note = "[sandbox: PARTIAL; unavailable: fs_deny_read]"
			if type(res.content) == "string" then
				if not res.content:find(note, 1, true) then
					res.content = res.content .. "\n" .. note
				end
			elseif type(res.content) == "table" then
				local has_note = false
				for _, block in ipairs(res.content) do
					if type(block) == "table" and type(block.text) == "string" and block.text:find(note, 1, true) then
						has_note = true
					end
				end
				if not has_note then
					table.insert(res.content, 1, { type = "text", text = note })
				end
			else
				res.content = note
			end
			return res
		end
		-- the host admits a call only once its `started` record is durable in the session
		-- journal (SPEC §3.6; `EXEC_NOT_DURABLE`): whatever on_state claimed, it never ran
		local not_durable
		local which, ok, res = mare.task.select(function()
			local entered, a, b = pcall(mare.exec.run, ectx, function()
				if not approval_current() then
					return true, changed_refusal()
				end
				if tok:is_cancelled() then
					return true, { content = "Tool call cancelled", is_error = true, cancelled = true }
				end
				if effective_permissions then
					if permissions and permissions.commit_request and permissions:commit_request(frozen) == false then
						return true, changed_refusal()
					end
					if mare.agent and mare.agent.permission_commit then
						mare.agent.permission_commit(frozen, effective_permissions, permission_scope)
					end
					ctx:emit(
						"tool/authorized",
						{ call = frozen, permissions = effective_permissions, scope = permission_scope }
					)
				end
				local effective = mare.exec.current()
				local policy = effective and effective.sandbox
				deny_read_partial = type(policy) == "table" and #(policy.deny_read or {}) > 0
				local success, result = protected_call(execute, args, tctx)
				if not success then
					result = coded_failure(result) or { content = tostring(result), is_error = true }
				elseif type(result) == "string" then
					result = { content = result }
				end
				result = result or { content = "" }
				local max_bytes = MAX_BYTES
				local llm = ctx:inject("llm")
				local model = llm and llm:current()
				local trunc = model and model.truncation
				if trunc and trunc.limit then
					max_bytes = math.min(max_bytes, trunc.mode == "tokens" and trunc.limit * 4 or trunc.limit)
				end
				local session = ctx:inject("session")
				local sinfo = session and session:info()
				local wf_ok, wf_res = pcall(ctx.waterfall_checked, ctx, "tool/result", result, frozen, {
					max_bytes = max_bytes,
					max_lines = MAX_LINES,
					session_id = sinfo and sinfo.id,
				})
				if not wf_ok then
					return true,
						{
							content = ("Tool result post-processing failed: %s"):format(tostring(wf_res)),
							is_error = true,
							error_code = "tool_result_failed",
						}
				end
				result = wf_res or result
				return true, result
			end)
			if entered then
				return a, b
			end
			not_durable = tostring(a):match("EXEC_NOT_DURABLE:[ \t]*([^\r\n]*)")
			if not not_durable then
				error(a, 0)
			end
		end, function()
			if def.timeout_policy == "managed" then
				tok:wait()
			elseif mare.task.sleep(timeout, tok) then
				timed_out = true
				tok:cancel()
			end
			mare.task.sleep(cfg.cancel_grace_ms)
		end)
		if running then
			running[tok] = nil
		end
		if not_durable then
			return {
				content = "Not run: the session can't be saved ("
					.. not_durable
					.. "); no tool runs until session writes work again.",
				is_error = true,
				error_code = "persist_failed",
				refused = true,
			},
				frozen
		end
		if which == 2 then
			if timed_out then
				return report_partial({
					content = ("Tool timed out after %d ms"):format(timeout),
					is_error = true,
					error_code = "tool_timeout",
				})
			end
			return report_partial({ content = "Tool call cancelled", is_error = true, cancelled = true })
		end
		if not ok then
			res = coded_failure(res) or { content = tostring(res), is_error = true }
		elseif type(res) == "string" then
			res = { content = res }
		end
		res = res or { content = "" }
		if timed_out then
			-- stopped by its own token after the timeout: still a timeout to the caller
			res.is_error = true
			res.error_code = "tool_timeout"
		end
		-- refusals recorded by the core policy layer: reliable evidence for targeted hints
		if ectx.denials then
			res.sandbox_denials = ectx.denials
		end
		return report_partial(truncate_result(res))
	end

	return { coded_failure = coded_failure }
end
