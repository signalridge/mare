-- tools.pipeline: validation, result truncation and the guarded execution pipeline
-- (tools.execute); part of the `tools` plugin (plugins/tools.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local protected_call = pcall
	local projection = require("tools.projection")
	projection.observe(ctx)
	local policy_binding = require("mare_lib").policy_binding
	local clone, coded_failure = D.results.clone, D.results.coded_failure
	local tools, registry = D.registry.tools, D.registry.registry
	local policy_version, snapshot_hash = D.approval.policy_version, D.approval.snapshot_hash
	local approve, granted, denied_text = D.approval.approve, D.approval.granted, D.approval.denied_text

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
		if def._removed then
			return false
		end
		local check = def.is_current or def._is_current
		if not check then
			return true
		end
		local ok, current = pcall(check)
		return ok and current == true
	end

	local function metadata_current(def, info)
		return info.side_effect == def.side_effect
			and info.idempotent == def.idempotent
			and info.unconfined == def.unconfined
			and info.permission_request == (def.permission_request == true)
			and info.command_tool == (def.command_tool == true)
	end

	local function admission_context_for(call, opts)
		local token = opts.declarations and opts.declarations[call.name] or nil
		local record = token and D.registry.resolve_binding(token) or nil
		local admit_model = opts.model or (record and record.model)
		local admit_mode = record and record.edit_mode
		local admit_opts = {
			step_id = opts.step_id ~= nil and opts.step_id or (record and record.step_id),
			session_id = record and record.session_id,
			session_generation = record and record.session_generation,
		}
		return record, admit_model, admit_mode, admit_opts
	end

	local function guarded(call, opts, def, info, run_cancel, execution_id, session, route_desc, route_snapshot)
		if registry[call.name] ~= def or not definition_current(def) then
			return { content = "Tool call blocked: tool definition changed", is_error = true, refused = true }
		end
		local record, admit_model, admit_mode, admit_opts = admission_context_for(call, opts)
		if opts.declarations and (not record or record.definition ~= def or record.version ~= def._version) then
			return {
				content = "Tool call blocked: tool was not declared in this request or its definition changed",
				is_error = true,
				refused = true,
			}
		end
		if not D.registry.is_admitted(def, admit_model, admit_mode, admit_opts) then
			return { content = "Tool call blocked: tool is not admitted", is_error = true, refused = true }
		end
		local schema = record and record.schema or def._schema
		if not schema then
			return {
				content = "Tool call blocked: dynamic schema requires a request declaration",
				is_error = true,
				refused = true,
			}
		end
		local schema_fingerprint = mare.json.encode_strict(mare.projection.project(schema:value()))
		-- freeze by value: nobody holding the caller's table (or the voted copy) can change what runs
		local args = call.arguments
		local pristine = clone(args)
		local requested = opts.sandbox
		for attempt = 1, 3 do
			do
				if registry[call.name] ~= def or not definition_current(def) then
					return { content = "Tool call blocked: tool definition changed", is_error = true, refused = true }
				end
				local rewritten, rerr =
					ctx:rewrite("tool/rewrite", { id = call.id, name = call.name, arguments = clone(pristine) })
				if rerr then
					return { content = "Tool call blocked: " .. tostring(rerr), is_error = true, refused = true }
				end
				rewritten = mare.projection.project(rewritten)
				local protected = mare.projection.contains(rewritten)
				local permitted, reason = projection.check(rewritten, def.sensitive_inputs)
				if not permitted then
					return { content = reason, is_error = true, refused = true }
				end

				local valid, verr = pcall(schema.validate_projected, schema, rewritten, mare.projection.revision())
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
					projection_version = mare.projection.revision(),
					input_policy = clone(def.sensitive_inputs or {}),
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
					projection_version = snap.projection_version,
					input_policy = snap.input_policy,
				})
				-- the frozen call: one table for the vote, the approval and its result event
				local frozen = {
					id = call.id,
					execution_id = execution_id,
					name = call.name,
					arguments = clone(snap.arguments),
					snapshot = snap.hash,
					attempt = attempt,
					approval_key = approval_key,
					schema = schema:value(),
					projection_version = snap.projection_version,
					protected_arguments = protected,
					cwd = snap.cwd, -- permission rules with a `cwd` limit check this directory
				}
				if registry[call.name] ~= def or not definition_current(def) then
					return { content = "Tool call blocked: tool definition changed", is_error = true, refused = true },
						frozen
				end
				local function frame_current()
					return frozen.id == snap.id
						and call.id == snap.id
						and frozen.name == snap.name
						and frozen.cwd == snap.cwd
						and frozen.snapshot == snap.hash
						and frozen.approval_key == approval_key
						and frozen.protected_arguments == protected
				end
				---@type table<string, any>
				local snap_args = snap.arguments
				local expected_binding
				if info.permission_request or snap_args.additional_permissions ~= nil then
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
				local before_info = table.copy(info)
				before_info.model = admit_model
				before_info.step_id = admit_opts.step_id
				before_info.execution_id = execution_id
				before_info.session_id = session.id
				before_info.session_generation = session.generation
				before_info.snapshot = snap.hash
				before_info.attempt = attempt
				before_info.call_id = call.id
				before_info.cwd = snap.cwd
				before_info.route = route_desc and table.copy(route_desc) or nil
				before_info.route_snapshot = route_snapshot
				local verdict = ctx:policy("tool/before", frozen, before_info)
				if not metadata_current(def, info) or not frame_current() then
					return {
						content = "Tool call blocked: tool metadata changed during policy evaluation",
						is_error = true,
						refused = true,
					},
						frozen
				end
				-- Literal rule matches cannot authorize an unseen substitution. A deny still wins.
				if protected and verdict.decision ~= "deny" then
					verdict.decision = "ask"
					verdict.reason = (verdict.reason and (verdict.reason .. "; ") or "")
						.. "Registered hidden values will be restored; explicit approval is required for this call"
					verdict.amendment = nil
				end
				if registry[call.name] ~= def or not definition_current(def) then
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
				local permission_constraints, permission_scope, effective_permissions, approval_constraints, approval_sandbox, projection_authorization
				if verdict.decision == "ask" then
					local service = ctx:inject("permissions")
					if service and service.describe_request then
						verdict.requested_permissions, verdict.permission_scope =
							service:describe_request(frozen, expected_binding)
					end
					local a, human_receipt =
						approve(frozen, info, verdict, opts.approve, opts.cancel, snap.policy_version, schema:value())
					if registry[call.name] ~= def or not definition_current(def) then
						return {
							content = "Tool call blocked: declared tool definition changed",
							is_error = true,
							refused = true,
						},
							frozen
					end
					if a.decision ~= "retry" and policy_version() ~= snap.policy_version and granted(a.decision) then
						local recheck =
							ctx:policy("tool/approval", clone(frozen), clone(info), clone(verdict), opts.cancel)
						if recheck.decision == "deny" then
							a = {
								decision = recheck.abort and "abort" or "deny",
								reason = recheck.reason or "denied by policy",
								source = recheck.source or "policy",
							}
						else
							a = { decision = "retry", voided = true }
						end
					end
					-- Every answer, including opts.approve and child replies, meets here. Source
					-- labels are display data; only native evidence can authorize hidden inputs.
					local human, authorization
					if human_receipt and human_receipt.binding.snapshot == snap.hash then
						human, authorization = mare.approvals.consume_human(
							human_receipt.token,
							human_receipt.binding,
							snap.arguments,
							protected and snap.projection_version or nil,
							human_receipt.decision
						)
					end
					if granted(a.decision) and protected then
						if not human or not authorization then
							a = {
								decision = "deny",
								reason = "hidden values require human approval for this exact action",
								source = "approval-policy",
							}
						else
							projection_authorization = authorization
							a.decision = "allow"
							a.amendment = nil
							if a.scope == "session" then
								a.scope = "turn"
							end
						end
					end
					if a.source == "user" and not human then
						a.source = "policy"
					end
					if a.decision == "retry" then
						if a.voided then
							-- an approval was given under the old policy: it is void, start over
							ctx:emit_local(
								"tool/snapshot-void",
								{ call = frozen, reason = "the permission policy changed before it ran" }
							)
							ctx:emit("tool/snapshot-void", {
								call = { id = frozen.id, name = frozen.name },
								reason = "the permission policy changed before it ran",
							})
						end
						goto retry
					end
					if a.unavailable ~= nil then
						assert(type(a.unavailable) == "boolean", "invalid approval unavailable flag")
						if a.unavailable then
							assert(not granted(a.decision), "contradictory approval unavailable flag")
							a.decision = "unavailable"
						end
					end
					if a.abort ~= nil then
						assert(type(a.abort) == "boolean", "invalid approval abort flag")
						if a.abort then
							assert(not granted(a.decision), "contradictory approval abort flag")
							a.decision = "abort"
						end
					end
					if a.grant ~= nil then
						assert(a.decision == "allow" and granted(a.grant), "invalid approval grant")
						a.decision = a.grant
					end
					if snap_args.additional_permissions ~= nil or snap_args.sandbox_permissions ~= nil then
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
							snap_args.additional_permissions ~= nil
								and (info.permission_request or snap_args.scope ~= nil)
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
						(permission_scope == "turn" and (a.decision == "allow_session" or a.decision == "allow_amend"))
						or (protected and granted(a.decision))
					then
						a.decision, a.amendment = "allow", nil
					end
					local approval_event = {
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
					}
					ctx:emit_local("tool/approval-result", approval_event)
					ctx:emit("tool/approval-result", mare.approvals.public_result(approval_event))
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
					if a.decision == "abort" and (run_cancel or opts.cancel) then
						(run_cancel or opts.cancel):cancel()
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
					if verdict.abort and (run_cancel or opts.cancel) then
						(run_cancel or opts.cancel):cancel()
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
					projection_version = mare.projection.revision(),
					input_policy = def.sensitive_inputs or {},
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
						permission_scope,
						admit_model,
						admit_opts,
						projection_authorization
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
				ctx:emit_local("tool/snapshot-void", { call = frozen, reason = "the call changed before it ran" })
				ctx:emit(
					"tool/snapshot-void",
					{ call = { id = frozen.id, name = frozen.name }, reason = "the call changed before it ran" }
				)
			end
			::retry::
		end
		return {
			content = "Tool call blocked: its arguments, working directory or permission policy kept changing before it could run",
			is_error = true,
			refused = true,
		}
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
		opts = table.copy(opts or {})
		local execution_id = mare.crypto.uuid()
		local route_ok, route_or_err, route_snapshot = D.results.validate_route_and_state(opts, call)
		if not route_ok then
			return route_or_err, call
		end
		local route_desc = route_or_err
		local session_svc = ctx:inject("session")
		local session = session_svc and session_svc:info() or {}
		local retention_max_bytes = cfg.max_bytes
		local llm_svc = ctx:inject("llm")
		local model = llm_svc and llm_svc:current()
		local model_policy = model and model.truncation
		if model_policy and model_policy.limit then
			retention_max_bytes = math.min(
				retention_max_bytes,
				model_policy.mode == "tokens" and model_policy.limit * 4 or model_policy.limit
			)
		end
		local supplied_cancel = opts.cancel
		local tok = supplied_cancel and supplied_cancel:child() or mare.task.token()
		local run_cancel = opts.run_cancel or supplied_cancel or tok
		opts.cancel = tok
		local scope_watcher
		if opts.run_cancel then
			scope_watcher = mare.task.spawn(function()
				run_cancel:wait()
				tok:cancel()
			end)
		end
		local running
		local _invocation_guard <close> = setmetatable({}, {
			__close = function()
				if scope_watcher then
					scope_watcher:abort()
				end
				tok:cancel()
				if running then
					running[tok] = nil
				end
			end,
		})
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
		-- per-call token: track from guarded execution (including pending approval waits)
		-- so revoking/unregistering the tool cancels pending approvals immediately
		running = def._running
		if running then
			running[tok] = true
		end
		local info = {
			side_effect = def.side_effect,
			idempotent = def.idempotent,
			unconfined = def.unconfined,
			permission_request = def.permission_request == true,
			command_tool = def.command_tool == true,
		}
		local function persisted(state, c)
			return D.results.persist_state(opts.on_state, info, state, c)
		end
		local pok, perr = persisted("prepared", call)
		if not pok then
			return perr, call
		end
		local ok, refused, frozen, sandbox, args, approved_hash, approval_key, schema_fingerprint, effective_permissions, permission_scope, admit_model, admit_opts, projection_authorization =
			pcall(guarded, call, opts, def, info, run_cancel, execution_id, session, route_desc, route_snapshot)
		if not ok then
			return { content = "Invalid arguments: " .. tostring(refused), is_error = true, refused = true }, call
		end
		if refused then
			return refused, frozen or call
		end
		if not frozen then
			return { content = "Tool call blocked: missing frozen call state", is_error = true, refused = true }, call
		end
		if opts.cancel:is_cancelled() or run_cancel:is_cancelled() then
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
				and frozen.id == approved_id
				and call.id == approved_id
				and frozen.name == approved_name
				and frozen.cwd == approved_cwd
				and frozen.snapshot == approved_hash
				and frozen.approval_key == approval_key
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
						projection_version = mare.projection.revision(),
						input_policy = def.sensitive_inputs or {},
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
		if mare.agent and mare.agent.permission_lift then
			mare.agent.permission_lift(frozen)
		end
		local tctx = {
			cancel = tok,
			run_cancel = run_cancel,
			update = opts.on_update,
			cwd = mare.cwd,
			call_id = call.id,
			execution_id = execution_id,
			idempotency_key = call.id,
			permissions = effective_permissions,
			permission_scope = permission_scope,
			model = admit_model,
			step_id = admit_opts.step_id,
		}
		local close_nested = D.nested.attach(tctx, call, {
			declarations = opts.declarations,
			route_snapshot = route_snapshot,
			model = admit_model,
			step_id = admit_opts.step_id,
		})
		local _nested_guard <close> = setmetatable({}, { __close = close_nested })
		local timeout = def.timeout_ms
		if timeout == nil then
			timeout = cfg.timeout_ms
		end
		local permissions = ctx:inject("permissions")
		local scope_grants = permissions and permissions.grants and permissions:grants() or {}
		local ectx = {
			session_id = session.id,
			session_generation = session.generation,
			lifetime = opts.lifetime,
			cancel = tok,
			run_cancel = run_cancel,
			tool = call.name,
			execution_id = execution_id,
			call_id = call.id,
			approval_key = approval_key,
			approval_snapshot = approved_hash,
			projection_version = frozen.projection_version,
			projection_authorization = projection_authorization,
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
		-- the host admits a call only once its `started` record is durable in the session
		-- journal (SPEC §3.6; `EXEC_NOT_DURABLE`): whatever on_state claimed, it never ran
		if opts.on_prepared then
			opts.on_prepared(mare.json.decode_lossless(mare.json.encode_strict(frozen)), table.copy(info))
		end
		local program_value
		local not_durable
		local which, ok, res = mare.task.select(function()
			local entered, a, b = pcall(mare.exec.run, ectx, function()
				if not approval_current() then
					return true, changed_refusal()
				end
				if tok:is_cancelled() or run_cancel:is_cancelled() then
					return true, { content = "Tool call cancelled", is_error = true, cancelled = true }
				end
				if effective_permissions then
					if permissions and permissions.commit_request and permissions:commit_request(frozen) == false then
						return true, changed_refusal()
					end
					if mare.agent and mare.agent.permission_commit then
						mare.agent.permission_commit(frozen, effective_permissions, permission_scope)
					end
					ctx:emit_local(
						"tool/authorized",
						{ call = frozen, permissions = effective_permissions, scope = permission_scope }
					)
				end
				local effective = mare.exec.current()
				local policy = effective and effective.sandbox
				deny_read_partial = type(policy) == "table" and #(policy.deny_read or {}) > 0
				if tok:is_cancelled() then
					return true, { content = "Tool call cancelled", is_error = true, cancelled = true }
				end
				local restored = args
				if projection_authorization then
					restored = mare.projection.restore(args, frozen.projection_version)
				elseif mare.projection.contains(args) then
					error("PROJECTION_CONTEXT: hidden arguments lack native human authorization")
				end
				local binding = opts.declarations and D.registry.resolve_binding(opts.declarations[call.name])
				local schema = binding and binding.schema or def._schema
				schema:validate(restored)
				local success, result = protected_call(execute, restored, tctx)
				if not success then
					result = coded_failure(result) or { content = tostring(result), is_error = true }
				elseif type(result) == "string" then
					result = { content = result }
				end
				-- Keep raw bytes from the tool (main's behavior: postprocessing and the session
				-- writer handle them); a projection failure becomes a controlled result so the
				-- completion is still recorded.
				local projected_ok, projected =
					pcall(mare.projection.project, result or { content = "" }, { preserve_invalid = true })
				result = projected_ok and projected
					or {
						content = "Tool result could not be projected; completed effects were not rolled back: "
							.. tostring(projected),
						is_error = true,
						error_code = "postprocessing_failed",
					}
				if type(result) == "table" and ectx.denials then
					result.sandbox_denials = mare.json.decode_lossless(mare.json.encode_strict(ectx.denials))
				end
				local captured
				if opts.audience == "program" then
					local pok, value = pcall(D.results.program, result)
					captured = pok and value
						or { content = "Invalid tool program value: " .. tostring(value), is_error = true }
				end
				if opts.on_settled then
					opts.on_settled(mare.json.decode_lossless(mare.json.encode_strict(frozen)), table.copy(info))
				end
				local route = route_desc and table.copy(route_desc) or nil
				if route == nil and llm_svc and model then
					route = llm_svc.route_of and llm_svc:route_of(model) or model.route
				end
				local finished, display, canonical = pcall(D.results.finish, result, captured, def, frozen, opts, {
					max_bytes = retention_max_bytes,
					cancel = tok,
					run_cancel = run_cancel,
					execution_id = execution_id,
					session_id = session.id,
					session_generation = session.generation,
					snapshot = frozen.snapshot,
					attempt = frozen.attempt,
					call_id = frozen.id,
					cwd = frozen.cwd,
					route = route,
					route_snapshot = route_snapshot,
				})
				if not finished then
					display = {
						content = "Tool postprocessing failed; completed effects were not rolled back: "
							.. tostring(display),
						is_error = true,
						error_code = "postprocessing_failed",
					}
					canonical = display
				end
				program_value = canonical
				return true, display
			end)
			if entered then
				return a, b
			end
			not_durable = tostring(a):match("EXEC_NOT_DURABLE:[ \t]*([^\r\n]*)")
			if not not_durable then
				error(a, 0)
			end
		end, function()
			if def.timeout_policy == "managed" or timeout == false then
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
				return D.results.report_partial({
					content = ("Tool timed out after %d ms"):format(timeout),
					is_error = true,
					error_code = "tool_timeout",
				}, deny_read_partial)
			end
			return D.results.report_partial(
				{ content = "Tool call cancelled", is_error = true, cancelled = true },
				deny_read_partial
			)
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
		local program_out = opts.audience == "program" and program_value ~= nil and clone(program_value) or nil
		local function project_result(value)
			if not mare.projection.active() then
				return value
			end
			local out, lossy = mare.projection.project(value, { lossy = true })
			if lossy and mare.ui and mare.ui.notify then
				mare.ui.notify("tool result contained non-UTF-8 bytes; replaced lossily with U+FFFD", "warning")
			end
			return out
		end
		return D.results.report_partial(project_result(res), deny_read_partial), frozen, program_out
	end

	-- One public service boundary covers refusals, errors and results alike. Partial chunks
	-- are withheld while values are registered: replacements on independent chunks leak splits.
	local execute_guarded = tools.execute
	function tools.execute(self, caller, call, opts)
		local safe = mare.projection.project(call)
		local options = table.copy(opts or {})
		local update = options.on_update
		options.on_update = function(partial)
			if update and not mare.projection.active() then
				update(partial)
			end
		end
		local ok, result, frozen, program_out = pcall(execute_guarded, self, caller, safe, options)
		if not ok then
			error(mare.projection.project(tostring(result)), 0)
		end
		local final_result = result
		if mare.projection.active() then
			local out, lossy = mare.projection.project(result, { lossy = true })
			if lossy and mare.ui and mare.ui.notify then
				mare.ui.notify("tool result contained non-UTF-8 bytes; replaced lossily with U+FFFD", "warning")
			end
			final_result = out
		end
		return final_result,
			mare.projection.project(frozen or safe),
			program_out ~= nil and mare.projection.project(program_out) or nil
	end

	return { coded_failure = coded_failure }
end
