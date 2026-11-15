-- tools.approval: policy version, snapshot hashing and the one-at-a-time approval prompt;
-- part of the `tools` plugin (plugins/tools.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local registry = D.registry.registry

	-- bumped whenever the effective permission policy may have changed (preset switch, rule
	-- edits): approvals given under an older policy are void (SPEC §3.2)
	local policy_gen = 0
	ctx:on("approval/changed", function()
		policy_gen = policy_gen + 1
	end)
	ctx:on("permission/changed", function()
		policy_gen = policy_gen + 1
	end)

	--- the policy version: policy, sandbox, and host config/plugin reload state
	local function policy_version()
		local reload = mare.reload_version and mare.reload_version() or ""
		local permissions = ctx:inject("permissions")
		local revision = permissions and permissions.policy_revision and permissions:policy_revision() or 0
		local approvals = ctx:inject("approvals")
		local approval_version = approvals and approvals:version() or "disabled"
		return tostring(policy_gen)
			.. ":"
			.. tostring(revision)
			.. ":"
			.. approval_version
			.. ":"
			.. tostring(mare.proc.sandbox.generation())
			.. ":"
			.. reload
	end

	--- canonical serialization for hashing: sorted keys, exact numbers. Not mare.json.encode
	--- (which sorts keys too): encode turns NaN/±inf into `null` (so they'd hash like nil) and
	--- rewrites `properties` next to an `x-mare-order` key, dropping the hint — a change made
	--- after approval in either place would go unnoticed. This keeps every value distinct.
	local function canon(v, out)
		local t = type(v)
		if t == "table" then
			local n = #v
			local keys = {}
			for k in pairs(v) do
				keys[#keys + 1] = k
			end
			if n > 0 and #keys == n then
				out[#out + 1] = "["
				for i = 1, n do
					canon(v[i], out)
					out[#out + 1] = ","
				end
				out[#out + 1] = "]"
			else
				table.sort(keys, function(a, b)
					return tostring(a) < tostring(b)
				end)
				out[#out + 1] = "{"
				for _, k in ipairs(keys) do
					out[#out + 1] = ("%q:"):format(tostring(k))
					canon(v[k], out)
					out[#out + 1] = ","
				end
				out[#out + 1] = "}"
			end
		elseif t == "string" then
			out[#out + 1] = ("%q"):format(v)
		elseif t == "number" then
			out[#out + 1] = math.type(v) == "integer" and tostring(v) or ("%.17g"):format(v)
		else
			out[#out + 1] = tostring(v)
		end
		return out
	end
	local function snapshot_hash(snap)
		return mare.crypto.sha256(table.concat(canon({
			name = snap.name,
			arguments = mare.json.encode_strict(snap.arguments),
			cwd = snap.cwd,
			sandbox = snap.sandbox or false,
			policy = snap.policy_version,
			tool = snap.tool_version,
			schema = snap.schema,
		}, {})))
	end

	--- approval for an `ask` verdict (SPEC §5.9). Decisions (Codex ReviewDecision):
	---   allow (once) · allow_session · allow_amend (+ `amendment`, a rule the permissions
	---   plugin persists) · deny · abort (deny and end the turn).
	--- tool/approval listeners vote (policy; an RPC host answers via `approval.request`);
	--- without any, an interactive UI asks the user; otherwise (headless) it's `unavailable`.
	local function approve_now(call, info, verdict, cancel)
		if ctx:has_listeners("tool/approval") then
			local v =
				ctx:policy_with("tool/approval", { require_explicit_approval = true }, call, info, verdict, cancel)
			if v.unavailable then
				return { decision = "unavailable", reason = v.reason, source = "policy" }
			end
			if v.decision == "allow" then
				return {
					decision = v.grant or "allow",
					amendment = v.amendment,
					sandbox_constraints = v.sandboxes,
					permission_constraints = v.permission_constraints,
					scope = v.scope,
					source = "policy",
				}
			end
			return {
				decision = v.abort and "abort" or "deny",
				reason = v.reason or (v.decision == "ask" and "nobody approved the request" or nil),
				source = "policy",
			}
		end
		if mare.ui.connected() then
			local what = info.unconfined and " (runs outside the local sandbox)" or ""
			-- the answer keys are on the items (the hint bar keeps Ctrl+C / Esc in view)
			local scoped = info.permission_request or verdict.permission_scope ~= nil
			local session_allowed = not scoped or verdict.permission_scope == "session"
			local items = { scoped and "Allow requested access for this turn (y)" or "Allow once (y)" }
			local choices = { "allow" }
			if session_allowed then
				items[#items + 1] = scoped and "Allow requested access for this session (a)"
					or "Allow for this session (a)"
				choices[#choices + 1] = "allow_session"
			end
			if verdict.amendment then
				items[#items + 1] = "Allow and remember (A): " .. tostring(verdict.amendment.description or "this rule")
				choices[#choices + 1] = "allow_amend"
			end
			items[#items + 1] = "Deny, and tell the model why (n)"
			choices[#choices + 1] = "deny"
			items[#items + 1] = "Deny and stop this turn (ctrl+c)"
			choices[#choices + 1] = "abort"
			-- what the call would change (Claude Code shows the diff in the dialog): a tool's
			-- `preview(arguments) -> node` is shown next to (or under) the choices
			local def = registry[call.name]
			local pok, pv = false, nil
			if def and def.preview then
				pok, pv = pcall(def.preview, call.arguments or {})
			end
			---@type (string|{label: string, preview: any})[]
			local select_items = items
			if pok and pv then
				select_items = {}
				for n, label in ipairs(items) do
					select_items[n] = { label = label, preview = pv }
				end
			end
			-- one key per answer (Codex approval_overlay.rs: y / a / n): y once, a this session,
			-- A remember the rule, n deny (then say why); SPEC §6.8.1 row 5: Esc denies this
			-- call and the turn goes on, Ctrl+C denies and stops the turn (Claude Code; Codex)
			local keys = {
				{ key = "ctrl+c", label = "deny and stop" },
				{ key = "y", label = scoped and "this turn" or "allow once" },
			}
			local by_key = { y = "allow", n = "deny", ["ctrl+c"] = "abort" }
			if session_allowed then
				keys[#keys + 1] = { key = "a", label = "this session" }
				by_key.a = "allow_session"
			end
			if verdict.amendment then
				keys[#keys + 1] = {
					key = "A",
					label = "remember",
				}
				by_key.A = "allow_amend"
			end
			keys[#keys + 1] = { key = "n", label = "deny" }
			local i, _, key = mare.ui.select({
				wait_kind = "approval", -- ui/wait-start {kind = "approval"} (status, notify, herdr)
				title = ("Allow %s%s?%s"):format(
					call.name,
					what,
					verdict.reason and ("  " .. tostring(verdict.reason)) or ""
				),
				items = select_items,
				keys = keys,
			})
			local d = (key and by_key[key]) or (i and choices[i]) or "deny"
			local reason = (d == "deny" or d == "abort") and "declined by the user" or nil
			-- an explicit Deny (not Esc, not Ctrl+C) asks why: the model reads the answer in the
			-- tool result and can change course (Claude Code "No, and tell Claude what to do
			-- differently"); Enter on an empty line or Esc skips it
			if d == "deny" and (i or key) then
				local why = mare.ui.input({
					title = "Tell the model why (optional — Enter to skip)",
					placeholder = "e.g. use the staging database instead",
				})
				why = type(why) == "string" and mare.text.sanitize(why):match("^%s*(.-)%s*$") or ""
				if why ~= "" then
					reason = "declined by the user: " .. why
				end
			end
			return {
				decision = d,
				amendment = d == "allow_amend" and verdict.amendment or nil,
				reason = reason,
				source = "user",
			}
		end
		-- SPEC §3.2: nobody can answer → `unavailable`, treated as deny and recorded
		return {
			decision = "unavailable",
			reason = "approval required but nobody can answer (headless)",
			source = "none",
		}
	end
	-- one approval at a time: concurrent calls never stack prompts
	local approval_tx, approval_rx = mare.task.channel()
	approval_tx:send(true)
	local function approve(call, info, verdict, custom, cancel, version, declaration)
		if cancel then
			while not approval_rx:try_recv() do
				if not mare.task.sleep(25, cancel) then
					return { decision = "deny", reason = "approval cancelled", source = "cancelled" }
				end
			end
		else
			approval_rx:recv()
		end
		local released, owned = false, true
		local function release()
			if not released then
				released = true
				approval_tx:send(true)
			end
		end
		-- A cancelled Lua task closes this variable, even if the approval callback was yielding.
		local lease <close> = setmetatable({}, {
			__close = function()
				if owned then
					release()
				end
			end,
		})
		if cancel and cancel:is_cancelled() then
			return { decision = "deny", reason = "approval cancelled", source = "cancelled" }
		end
		if version and policy_version() ~= version then
			return { decision = "retry" }
		end
		local ok, a = pcall(function()
			local copy = require("mare_lib").copy_deep
			-- The compiled declaration is private to the execution pipeline. Policy observers
			-- receive their own call.schema copy and cannot rewrite what the reviewer sees.
			local review_call = copy(call)
			review_call.schema = copy(declaration)
			local service = ctx:inject("approvals")
			local answer = function()
				-- Forward the authoritative schema through ordinary user/RPC/child answerers too.
				call.schema = copy(declaration)
				return (custom or approve_now)(call, info, verdict, cancel)
			end
			if not service then
				return answer()
			end
			return service:request("tool", {
				call = review_call,
				info = info,
				verdict = verdict,
				schema = copy(declaration),
				history = ctx:inject("agent") and ctx:inject("agent"):messages() or {},
			}, answer, cancel)
		end)
		if cancel and cancel:is_cancelled() then
			return { decision = "deny", reason = "approval cancelled", source = "cancelled" }
		end
		if not ok then
			return { decision = "deny", reason = tostring(a), source = "error" }
		end
		return a
	end
	local function granted(d)
		return d == "allow" or d == "allow_session" or d == "allow_amend"
	end

	--- the tool result the model reads for a denied approval (prompt design §2.4, the texts of
	--- the glm A/B cell D): the user's decline and the headless one say not to retry or work
	--- around it; the recorded `reason` stays as it is (events, session, sub-agent hosts)
	local DECLINED, DECLINED_WHY = "declined by the user", "^declined by the user: (.*)$"
	local HEADLESS = "approval required but nobody can answer (headless)"
	local NO_RETRY = "Do not retry it unchanged or work around it; adjust your approach or ask the user."
	local function denied_text(reason)
		reason = tostring(reason or "not approved")
		if reason == HEADLESS then
			return "Tool call denied: approval was required but nobody can answer in this mode;"
				.. " do not retry — report what you could not do."
		elseif reason == DECLINED then
			return "Tool call denied by the user. " .. NO_RETRY
		end
		local why = reason:match(DECLINED_WHY)
		if why then
			why = why:gsub("[%.%s]+$", "")
			return ("Tool call denied by the user: %s. %s"):format(why, NO_RETRY)
		end
		return "Tool call denied: " .. reason
	end

	return {
		policy_version = policy_version,
		snapshot_hash = snapshot_hash,
		approve = approve,
		granted = granted,
		denied_text = denied_text,
	}
end
