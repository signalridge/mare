-- tools: registry (validation, execution, timeout, result truncation) + read/write/edit/bash.
-- Edit tool per model (SPEC §5.4): edit_mode = "auto" | "apply_patch" | "replace".
--
-- Tool definition:
--   { description=, parameters=<JSON schema>, execute=function(args, tctx) -> result,
--     (tctx = { cancel, update, cwd, call_id, idempotency_key })
--     summary=function(args) -> "Read(src/main.rs)" , render=function(args, result, expanded) -> node,
--     enabled=function(model, mode) -> bool }
-- result = { content=string|blocks, is_error=bool, details=table, display=node }

local MAX_LINES = 2000
local MAX_BYTES = 50 * 1024

return {
	name = "tools",
	-- config functions this plugin offers to init.lua (installed by the core before init.lua runs)
	config_api = {
		--- mare.tool.command { name, description, command = {..., "{param}"}, params }
		["tool.command"] = function(C, def)
			C.tool_commands = C.tool_commands or {}
			table.insert(C.tool_commands, def)
		end,
		--- mare.tools.disable { "ls", ... }
		["tools.disable"] = function(C, names)
			C.tools_disabled = C.tools_disabled or {}
			for _, n in ipairs(names) do
				table.insert(C.tools_disabled, n)
			end
		end,
	},
	provide = { "tools" },
	optional = { "llm" },
	config = {
		edit_mode = "auto", -- "auto" (apply_patch for GPT models, replace otherwise) | "apply_patch" | "replace"
		-- read before edit (SPEC §5.4, after dsh fs-observation-policy): edit / apply_patch /
		-- overwriting write need a read of the file in this session, and refuse if it changed since
		read_before_edit = true,
		timeout_ms = 600000, -- generic per-tool timeout
		bash_timeout_ms = 120000,
		bash_max_timeout_ms = 600000,
		bash_read_bytes = 4 * 1024 * 1024, -- most output a finished command returns from its job buffer
		max_lines = MAX_LINES, -- tool output truncation (pi defaults)
		max_bytes = MAX_BYTES,
		max_line_chars = 500, -- search output: per-line cap (pi GREP_MAX_LINE_LENGTH)
		image_max_dim = 2000, -- images read by `read` are downscaled to fit
		-- files at or above this size are read by streaming the requested window (dsh tool-fs
		-- readStreamMinSize); edit / apply_patch refuse larger files (dsh FS_TOO_LARGE)
		read_stream_min_bytes = 10 * 1024 * 1024,
		edit_max_bytes = 10 * 1024 * 1024,
		-- the persistent shell keeps at most this much of one command's output in memory; the
		-- rest goes to a spill file (dsh tool-bash-persistent caps its buffer)
		shell_buffer_bytes = 1024 * 1024,
		ls_limit = 500, -- default `ls` entry limit
		live_tail_bytes = 4096, -- running-command output shown in the UI
		update_interval_ms = 150, -- UI update throttle for running commands
		cancel_grace_ms = 2000, -- after cancellation, how long a tool may take to stop by itself
		shell = nil, -- path of the shell; default: $SHELL (bash/zsh) or bash; Windows: Git Bash (SPEC §2.2)
		-- Windows: also offer a `powershell` tool (pwsh, else Windows PowerShell). "replace" swaps it
		-- in for the model-facing bash tool (`!cmd` keeps using bash)
		powershell = "auto", -- "auto" (on Windows) | true | false | "replace"
		prelude = nil, -- string or list run before every shell command (bash tool, `!cmd`), e.g. 'eval "$(mise env -s bash)"'
		-- environment for spawned commands (SPEC §3.6 part two.6, dsh scrubbedParentEnv): the parent
		-- environment minus /KEY|PASSWORD|SECRET|TOKEN/i and MARE_* names. include: names to keep
		-- anyway (e.g. "GH_TOKEN"); exclude: more names to drop; set: name -> value added after
		env = { include = {}, exclude = {}, set = {} },
		-- bash runs in one persistent shell per agent (SPEC §8.1 part three, dsh
		-- shell/tool-bash-persistent): cwd, exported variables and functions carry over; "fresh":
		-- a new shell for every call, starting in the session directory
		shell_session = "persistent",
		-- a command silent this long is returned as "still running" (moved to a background job,
		-- Codex unified_exec yield; jcode stall hint, once per silence); 0 = only the timeout
		stall_ms = 30000,
	},
	apply = function(ctx, cfg)
		MAX_LINES, MAX_BYTES = cfg.max_lines, cfg.max_bytes
		-- name -> stack of definitions: a later registration shadows an earlier one and, when
		-- its owner is disposed, the previous definition comes back (Cordis-style).
		local stacks = {}
		local registry = setmetatable({}, {
			__index = function(_, name)
				local st = stacks[name]
				return st and st[#st] or nil
			end,
		})
		local order = {}

		local tools = {}
		local def_seq = 0
		-- bumped whenever a tool is added or removed: the agent re-reads the declarations between
		-- requests only when it changed (e.g. MCP tools loaded by tool_search, SPEC §5.5)
		local generation = 0
		-- the bash tool's carried-over working directory (see bash_with_cwd below)
		local start_cwd = mare.cwd
		local shell_cwd = mare.cwd
		local pshell, reset_shell -- the persistent shell (see run_persistent below)
		-- Ctrl+B (`key/background`, Kimi foreground-task.ts / Claude Code): every foreground bash
		-- command running now moves to the background; each waiting loop compares the generation
		-- it started with
		local detach_gen, fg_commands = 0, 0
		ctx:on("key/background", function()
			if fg_commands == 0 then
				if mare.ui.connected and mare.ui.connected() then
					pcall(ui.notify, "No running command to move to the background")
				end
				return
			end
			detach_gen = detach_gen + 1
		end)
		-- bumped whenever the effective permission policy may have changed (preset switch, rule
		-- edits): approvals given under an older policy are void (SPEC §3.2)
		local policy_gen = 0
		ctx:on("permission/changed", function()
			policy_gen = policy_gen + 1
		end)

		--- side effects (SPEC §3.6): side_effect = "read" | "write" (local files only) |
		--- "external" (anything beyond this machine's files: shell, network, git push…), plus
		--- `idempotent`. Undeclared tools are treated as external and non-idempotent; a
		--- `readonly = true` tool is "read". `unconfined = true` marks tools executed outside this
		--- process (MCP servers, RPC hosts): the local sandbox can't confine them.
		local function normalize(def)
			if def.side_effect == nil then
				def.side_effect = def.readonly == true and "read" or "external"
			end
			if def.readonly == nil then
				def.readonly = def.side_effect == "read"
			end
			if def.idempotent == nil then
				def.idempotent = def.side_effect == "read"
			end
			def.unconfined = def.unconfined == true
			-- `param_order = {...}`: the order the model sees parameters in (JSON keys are
			-- otherwise sorted); carried as a schema hint that the JSON encoder applies and drops
			if def.param_order and type(def.parameters) == "table" then
				def.parameters["x-mare-order"] = def.param_order
			end
		end

		function tools.register(_, caller, name, def)
			def.name = name
			normalize(def)
			local st = stacks[name]
			if not st then
				st = {}
				stacks[name] = st
				table.insert(order, name)
			end
			table.insert(st, def)
			def_seq = def_seq + 1
			generation = generation + 1
			def._version = def_seq -- the snapshot binds approvals to this exact definition
			def._running = {} -- cancel tokens of calls in flight (cancelled when the owner goes away)
			-- remove this definition (hot reload / unload, or the owner withdrawing one tool, e.g.
			-- an MCP server's tools/list_changed): calls of it still running are cancelled
			local function remove()
				if def._removed then
					return
				end
				def._removed = true
				for tok in pairs(def._running or {}) do
					tok:cancel()
				end
				local cur = stacks[name]
				local i = cur and table.find(cur, def)
				if i then
					table.remove(cur, i)
				end
				if cur and #cur == 0 then
					stacks[name] = nil
					local j = table.find(order, name)
					if j then
						table.remove(order, j)
					end
				end
				generation = generation + 1
			end
			caller:on_dispose(remove)
			return remove
		end

		--- generation() -> number that changes whenever a tool is added or removed
		function tools.generation(_, _)
			return generation
		end

		function tools.get(_, _, name)
			return registry[name]
		end
		--- readonly(name) -> true when the tool declares it has no side effects (may run in parallel)
		function tools.readonly(_, _, name)
			local d = registry[name]
			return d ~= nil and d.readonly == true
		end
		--- concurrency_safe(call) -> bool: may this call overlap other safe calls (dsh
		--- isConcurrencySafe)? A tool may decide per call from its arguments with
		--- `concurrency_safe = function(args) -> bool` (or a boolean); the default is `readonly`.
		--- An error in the predicate counts as unsafe (the call runs alone).
		function tools.concurrency_safe(_, _, call)
			local d = registry[call.name]
			if not d then
				return false
			end
			local f = d.concurrency_safe
			if type(f) == "function" then
				local args = call.arguments
				if type(args) == "string" then
					args = mare.json.decode(args) or {}
				end
				local ok, v = pcall(f, args or {})
				return ok and v == true
			elseif type(f) == "boolean" then
				return f
			end
			return d.readonly == true
		end
		--- side_effect(name) -> side_effect, idempotent, unconfined
		function tools.side_effect(_, _, name)
			local d = registry[name]
			if not d then
				return "external", false, false
			end
			return d.side_effect, d.idempotent == true, d.unconfined == true
		end
		function tools.list(_, _)
			local out = {}
			for _, n in ipairs(order) do
				out[#out + 1] = registry[n]
			end
			return out
		end

		local function edit_mode(model)
			local mode = cfg.edit_mode
			if mode == "auto" then
				if model and model.edit_tool then
					return model.edit_tool
				end
				local id = model and string.lower(model.id or "") or ""
				if
					(model and model.provider == "openai")
					or string.find(id, "gpt", 1, true)
					or string.find(id, "codex", 1, true)
				then
					return "apply_patch"
				end
				return "replace"
			end
			return mode
		end
		function tools.edit_mode(_, _, model)
			return edit_mode(model)
		end

		--- one-line snippets for the system prompt (pi: "- read: Read file contents")
		function tools.snippets(_, _, model)
			local mode = edit_mode(model)
			local out = {}
			for _, n in ipairs(order) do
				local d = registry[n]
				if
					d.snippet
					and (not d.enabled or d.enabled(model, mode))
					and not (tools.is_disabled and tools.is_disabled(tools, ctx, n))
				then
					out[#out + 1] = { name = n, snippet = d.snippet, guidelines = d.guidelines }
				end
			end
			return out
		end

		--- definitions(model, names?) -> request tool list
		function tools.definitions(_, _, model, names)
			local mode = edit_mode(model)
			local out = {}
			for _, n in ipairs(order) do
				local d = registry[n]
				local ok = not (tools.is_disabled and tools.is_disabled(tools, ctx, n))
				if names and not table.find(names, n) then
					ok = false
				end
				local only = mare.config.tools_enabled -- `--tools a,b,c`
				if only and #only > 0 and not table.find(only, n) then
					ok = false
				end
				if ok and d.enabled then
					ok = d.enabled(model, mode)
				end
				if ok then
					local desc = d.description
					if type(desc) == "function" then
						desc = desc(model, mode)
					end
					local params = d.parameters
					if type(params) == "function" then
						params = params(model, mode)
					end
					out[#out + 1] = { name = n, description = desc, parameters = params }
				end
			end
			return out
		end

		local function validate(def, args)
			local schema = type(def.parameters) == "table" and def.parameters or nil
			if not schema then
				return nil
			end
			for _, req in ipairs(schema.required or {}) do
				if args[req] == nil then
					return ("missing required parameter `%s`"):format(req)
				end
			end
			for k, v in pairs(args) do
				local p = schema.properties and schema.properties[k]
				if p and p.type then
					local t = type(v)
					local want = p.type
					local okt = (want == "string" and t == "string")
						or (want == "number" and t == "number")
						or (want == "integer" and t == "number")
						or (want == "boolean" and t == "boolean")
						or ((want == "array" or want == "object") and t == "table")
					if not okt then
						return ("parameter `%s` must be %s"):format(k, want)
					end
				end
			end
			return nil
		end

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

		--- the policy version: policy, sandbox, and host config/plugin reload state
		local function policy_version()
			local reload = mare.reload_version and mare.reload_version() or ""
			return tostring(policy_gen) .. ":" .. tostring(mare.proc.sandbox.generation()) .. ":" .. reload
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
				arguments = snap.arguments,
				cwd = snap.cwd,
				sandbox = snap.sandbox or false,
				policy = snap.policy_version,
				tool = snap.tool_version,
			}, {})))
		end

		--- approval for an `ask` verdict (SPEC §5.9). Decisions (Codex ReviewDecision):
		---   allow (once) · allow_session · allow_amend (+ `amendment`, a rule the permissions
		---   plugin persists) · deny · abort (deny and end the turn).
		--- tool/approval listeners vote (policy; an RPC host answers via `approval.request`);
		--- without any, an interactive UI asks the user; otherwise (headless) it's `unavailable`.
		local function approve_now(call, info, verdict)
			if ctx:has_listeners("tool/approval") then
				local v = ctx:policy("tool/approval", call, info, verdict)
				if v.unavailable then
					return { decision = "unavailable", reason = v.reason, source = "policy" }
				end
				if v.decision == "allow" then
					return {
						decision = v.grant or "allow",
						amendment = v.amendment,
						sandbox = v.sandbox,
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
				local items = { "Allow once (y)", "Allow for this session (a)" }
				local choices = { "allow", "allow_session" }
				if verdict.amendment then
					items[#items + 1] = "Allow and remember (A): "
						.. tostring(verdict.amendment.description or "this rule")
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
				if pok and pv then
					for n, label in ipairs(items) do
						items[n] = { label = label, preview = pv }
					end
				end
				-- one key per answer (Codex approval_overlay.rs: y / a / n): y once, a this session,
				-- A remember the rule, n deny (then say why); SPEC §6.8.1 row 5: Esc denies this
				-- call and the turn goes on, Ctrl+C denies and stops the turn (Claude Code; Codex)
				local keys = {
					{ key = "ctrl+c", label = "deny and stop" },
					{ key = "y", label = "allow once" },
					{ key = "a", label = "this session" },
				}
				local by_key = { y = "allow", a = "allow_session", n = "deny", ["ctrl+c"] = "abort" }
				if verdict.amendment then
					keys[#keys + 1] = { key = "A", label = "remember" }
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
					items = items,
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
		local function approve(call, info, verdict, custom)
			approval_rx:recv()
			local ok, a = pcall(custom or approve_now, call, info, verdict)
			approval_tx:send(true)
			if not ok then
				return { decision = "deny", reason = tostring(a), source = "error" }
			end
			return a
		end
		local function granted(d)
			return d == "allow" or d == "allow_session" or d == "allow_amend"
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
		local function guarded(call, opts, def, info)
			-- freeze by value: nobody holding the caller's table (or the voted copy) can change what runs
			local function clone(v)
				return mare.json.decode(mare.json.encode(v == nil and {} or v))
			end
			local args = call.arguments or {}
			if type(args) == "string" then
				args = mare.json.decode(args) or {}
			end
			local pristine = clone(args)
			local requested = opts.sandbox
			for _ = 1, 3 do
				local rewritten, rerr =
					ctx:rewrite("tool/rewrite", { id = call.id, name = call.name, arguments = clone(pristine) })
				if rerr then
					return { content = "Tool call blocked: " .. tostring(rerr), is_error = true, refused = true }
				end
				local verr = validate(def, rewritten or {})
				if verr then
					return { content = "Invalid arguments: " .. verr, is_error = true, refused = true }
				end
				local snap = {
					name = call.name,
					arguments = clone(rewritten), -- what runs: never handed to listeners
					cwd = def.uses_shell_cwd and shell_cwd or mare.cwd,
					sandbox = requested,
					policy_version = policy_version(),
					tool_version = def._version,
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
				})
				-- the frozen call: one table for the vote, the approval and its result event
				local frozen = {
					id = call.id,
					name = call.name,
					arguments = clone(snap.arguments),
					snapshot = snap.hash,
					approval_key = approval_key,
					cwd = snap.cwd, -- permission rules with a `cwd` limit check this directory
				}
				local verdict = ctx:policy("tool/before", frozen, info)
				local sandbox = verdict.sandbox
				if requested ~= nil then
					-- a caller can only narrow what the vote decided (nil = the session's current
					-- policy); "off" never wins an intersection
					sandbox = mare.proc.sandbox.intersect(sandbox, requested) or sandbox
				end
				if verdict.decision == "ask" then
					local a = approve(frozen, info, verdict, opts.approve)
					ctx:emit("tool/approval-result", {
						call = frozen,
						info = info,
						decision = a.decision,
						amendment = a.amendment,
						source = a.source,
						reason = a.reason,
						snapshot = snap.hash,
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
							content = "Tool call denied: " .. tostring(a.reason or verdict.reason or "not approved"),
							is_error = true,
							refused = true,
						},
							frozen
					end
					if a.sandbox ~= nil then
						sandbox = mare.proc.sandbox.intersect(sandbox, a.sandbox) or sandbox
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
				-- re-check right before running: an approval binds this exact snapshot
				local cur = {
					name = call.name,
					arguments = frozen.arguments, -- a listener that mutated the table changes the hash
					cwd = def.uses_shell_cwd and shell_cwd or mare.cwd,
					sandbox = requested,
					policy_version = policy_version(),
					tool_version = registry[call.name] and registry[call.name]._version,
				}
				if snapshot_hash(cur) == snap.hash and registry[call.name] == def then
					return nil, frozen, sandbox, snap.arguments, snap.hash, approval_key
				end
				def = registry[call.name]
				if not def then
					return { content = "Unknown tool: " .. tostring(call.name), is_error = true, refused = true },
						frozen
				end
				-- something changed while voting / waiting for approval: start over from the rewrite
				ctx:emit("tool/snapshot-void", { call = frozen, reason = "the call changed before it ran" })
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
			local info = { side_effect = def.side_effect, idempotent = def.idempotent, unconfined = def.unconfined }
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
			local refused, frozen, sandbox, args, approved_hash, approval_key = guarded(call, opts, def, info)
			if refused then
				return refused, frozen or call
			end
			def = registry[call.name]
			-- `started` must be on disk before the call runs (crash recovery must know it may have run)
			local sok, serr = persisted("started", frozen)
			if not sok then
				return serr, frozen
			end
			local function approval_current()
				return registry[call.name] == def
					and snapshot_hash({
							name = call.name,
							arguments = frozen.arguments,
							cwd = def.uses_shell_cwd and shell_cwd or mare.cwd,
							sandbox = opts.sandbox,
							policy_version = policy_version(),
							tool_version = registry[call.name] and registry[call.name]._version,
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
			local tok = opts.cancel and opts.cancel:child() or mare.task.token()
			-- the call id doubles as an idempotency key (dsh exec.callId): with --no-session there is
			-- no crash recovery, so tools that can dedupe external effects should key on it (SPEC §5.1)
			local tctx =
				{ cancel = tok, update = opts.on_update, cwd = mare.cwd, call_id = call.id, idempotency_key = call.id }
			local running = def._running
			if running then
				running[tok] = true
			end
			local timeout = def.timeout_ms or cfg.timeout_ms
			local ectx = {
				tool = call.name,
				call_id = call.id,
				approval_key = approval_key,
				cwd = mare.cwd,
				sandbox = sandbox,
				unconfined = def.unconfined,
			}
			-- dsh timeout-policy: on timeout the call's token is cancelled first, so cooperative tools
			-- (bash: kill the job, return the output so far) stop on their own within the grace
			-- period; a tool that ignores its token is cut off after that
			local timed_out = false
			local which, ok, res = mare.task.select(function()
				return mare.exec.run(ectx, function()
					if not approval_current() then
						return true, changed_refusal()
					end
					return pcall(def.execute, args, tctx)
				end)
			end, function()
				if mare.task.sleep(timeout, tok) then
					timed_out = true
					tok:cancel()
				end
				mare.task.sleep(cfg.cancel_grace_ms)
			end)
			if running then
				running[tok] = nil
			end
			if which == 2 then
				if timed_out then
					return {
						content = ("Tool timed out after %d ms"):format(timeout),
						is_error = true,
						error_code = "tool_timeout",
					}
				end
				return { content = "Tool call cancelled", is_error = true, cancelled = true }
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
			return truncate_result(res)
		end

		---------------------------------------------------------------------------
		-- built-in tools
		---------------------------------------------------------------------------

		local function abs(p)
			return mare.fs.resolve(p)
		end
		local rel = require("mare_lib").rel
		local function short(p)
			return rel(abs(p or ""))
		end

		---------------------------------------------------------------------------
		-- "read before edit" (SPEC §5.4, after dsh fs-observation-policy; on by default like
		-- Claude Code). `read` records the version it saw (size, mtime, content hash); edit,
		-- apply_patch and overwriting write need that record and refuse when the file changed
		-- since; the version is compared again right before writing; new files are created
		-- without clobbering one created meanwhile. Records are per session and not persisted.
		-- Extension points: `fs/observed` (event), `fs/edit-intent` / `fs/write-intent` (policy
		-- events: add checks), tools:observe / tools:observation, `read_before_edit = false`.
		---------------------------------------------------------------------------
		local observed = {} -- abs path -> {kind = "present", size, mtime, hash} | {kind = "absent"}
		ctx:on("session/changed", function()
			observed = {}
		end)

		--- version_of(path, data?, max_bytes?) -> version, data | nil, nil, err (err ends in
		--- "(too_large)" when the file is over max_bytes)
		local function version_of(path, data, max_bytes)
			local st = mare.fs.stat(path)
			if not st or st.kind ~= "file" then
				return nil
			end
			local err
			if not data then
				data, err = mare.fs.read(path, max_bytes and { max_bytes = max_bytes } or nil)
			end
			if not data then
				return nil, nil, err
			end
			return { kind = "present", size = #data, mtime = st.mtime, hash = mare.crypto.sha256(data) }, data
		end

		-- records are keyed by the file's identity (device + inode; Windows volume + index), so a
		-- symlink or another spelling of the same file finds them (SPEC §8.1 part three, dsh fs);
		-- a file that doesn't exist yet is keyed by its resolved path. Computed at record time, so
		-- an atomic replace (new inode) re-keys the record with the edit that caused it.
		local function obs_key(path)
			return mare.fs.identity(path) or ("path:" .. path)
		end
		local function record(path, obs)
			observed[obs_key(path)] = obs
			ctx:emit("fs/observed", { path = path, observation = obs })
		end

		--- observe(path, data?) — record that the agent has seen `path` now (data = its content
		--- if already read; a missing file is recorded as absent)
		function tools.observe(_, _, path, data)
			path = mare.fs.resolve(path)
			record(path, version_of(path, data) or { kind = "absent" })
		end
		tools.note_read = function(path, data)
			tools.observe(tools, ctx, path, data)
		end
		--- observation(path) -> the recorded version or nil
		function tools.observation(_, _, path)
			return observed[obs_key(mare.fs.resolve(path))]
		end

		local function short_path(path)
			local cwd = mare.cwd .. "/"
			return string.sub(path, 1, #cwd) == cwd and string.sub(path, #cwd + 1) or path
		end

		--- guard(path, verb, tool) -> current {version, data} | nil, error message. verb =
		--- "edit" (must exist and be observed) | "write" (create, or overwrite an observed file)
		local function guard(path, verb, tool)
			-- editing loads the whole file: bounded, and only UTF-8 text (dsh FS_TOO_LARGE /
			-- FS_NOT_TEXT); a write that replaces the file needn't understand its old bytes
			local cur, data, rerr = version_of(path, nil, verb == "edit" and cfg.edit_max_bytes or nil)
			if rerr and string.find(tostring(rerr), "(too_large)", 1, true) then
				return nil,
					("%s %s: %s"):format(
						tool,
						short_path(path),
						(string.gsub(tostring(rerr), "^cannot read [^:]*: ", ""))
					)
			end
			if verb == "edit" and data and not utf8.len(data) then
				return nil,
					("%s %s: invalid UTF-8 text — %s only edits UTF-8 text files (not_text)"):format(
						tool,
						short_path(path),
						tool
					)
			end
			if cfg.read_before_edit then
				local prior = observed[obs_key(path)]
				if verb == "edit" or cur then
					if not prior then
						return nil,
							("%s %s: read it first — %s refuses files not read in this session (not_observed)"):format(
								tool,
								short_path(path),
								tool
							)
					end
					if not cur then
						return nil, ("%s %s: file not found"):format(tool, short_path(path))
					end
					if prior.kind ~= "present" or prior.hash ~= cur.hash then
						return nil,
							("%s %s: the file changed since you read it — read it again before editing (stale)"):format(
								tool,
								short_path(path)
							)
					end
				end
			end
			local ev = verb == "edit" and "fs/edit-intent" or "fs/write-intent"
			if ctx:has_listeners(ev) then
				local v = ctx:policy(
					ev,
					{ path = path, tool = tool, exists = cur ~= nil, observation = observed[obs_key(path)] }
				)
				if v.decision ~= "allow" then
					return nil, ("%s %s: %s"):format(tool, short_path(path), v.reason or "refused by policy")
				end
			end
			return { version = cur, data = data }
		end

		--- commit(path, content, cur, tool) — atomic write; re-checks the version right before
		--- writing, creates new files without clobbering, then records the new version
		local function commit(path, content, cur, tool, opts)
			if cur.version then
				local st = mare.fs.stat(path)
				local stale = not st or st.size ~= cur.version.size or st.mtime ~= cur.version.mtime
				if not stale then
					-- same size and mtime isn't the same content (a same-size rewrite with the
					-- mtime restored): compare the content hash too (dsh fsio.ts:77)
					local now = mare.fs.read(path)
					stale = not now or mare.crypto.sha256(now) ~= cur.version.hash
				end
				if stale then
					return nil,
						("%s %s: the file changed while editing — read it again (stale)"):format(
							tool,
							short_path(path)
						)
				end
			end
			-- write through a symlink to its target: the atomic rename would otherwise replace the
			-- link itself with a regular file and leave the real file unchanged
			local target = (cur.version and mare.fs.identity(path)) and mare.fs.realpath(path) or path
			-- a file with other hard links is rewritten in place: an atomic rename would give this
			-- name a new file and leave the other links with the old content
			local st = cur.version and mare.fs.stat(target)
			local linked = st and (st.nlink or 1) > 1
			local ok, err = mare.fs.write(
				target,
				content,
				{ atomic = not linked, create_new = cur.version == nil, mode = opts and opts.mode or nil }
			)
			if not ok then
				if not cur.version and mare.fs.exists(path) then
					return nil,
						("%s %s: the file was created by someone else meanwhile — read it first"):format(
							tool,
							short_path(path)
						)
				end
				return nil, ("%s %s: %s"):format(tool, short_path(path), tostring(err))
			end
			record(path, (version_of(path, content)))
			return true
		end
		--- with_file_lock(paths, fn) -> fn() — mutations of the same file run one at a time
		--- (pi file-mutation-queue: keyed by realpath; locks taken in sorted order, so two calls
		--- needing overlapping sets can't deadlock); different files still run in parallel
		local file_locks = {} -- realpath -> {tx, rx}
		function tools.with_file_lock(_, _, paths, fn)
			local keys, seen = {}, {}
			for _, p in ipairs(paths) do
				-- always the resolved path: an atomic write renames a new file over the old one, so
				-- the identity changes under a waiting caller and can't be the only key; plus the
				-- identity when the file exists, so two hard-linked names still share a lock
				-- (the canonical directory plus the name: the same before and after the file exists,
				-- which a canonicalized file path is not)
				local id = mare.fs.identity(p)
				local abs = mare.fs.resolve(p)
				local dir, name = abs:match("^(.*)[/\\]([^/\\]+)$")
				local real = dir and dir ~= "" and (mare.fs.realpath(dir) .. "/" .. name) or mare.fs.realpath(abs)
				local ks = { "path:" .. real }
				if id then
					ks[2] = "id:" .. tostring(id)
				end
				for _, k in ipairs(ks) do
					if not seen[k] then
						seen[k] = true
						keys[#keys + 1] = k
					end
				end
			end
			table.sort(keys)
			for _, k in ipairs(keys) do
				local l = file_locks[k]
				if not l then
					local tx, rx = mare.task.channel()
					tx:send(true)
					l = { tx = tx, rx = rx }
					file_locks[k] = l
				end
				l.rx:recv()
			end
			local res = table.pack(pcall(fn))
			for _, k in ipairs(keys) do
				file_locks[k].tx:send(true)
			end
			if not res[1] then
				error(res[2], 0)
			end
			return table.unpack(res, 2, res.n)
		end

		--- fs_guard(path, verb, tool) -> cur | nil, err — the read-before-edit check other edit
		--- tools (apply_patch, plugins) use; verb = "edit" | "write"
		function tools.fs_guard(_, _, path, verb, tool)
			return guard(mare.fs.resolve(path), verb, tool)
		end
		--- fs_commit(path, content, cur, tool, opts?) -> true | nil, err — atomic, version-checked
		--- write; opts.mode sets the file mode (a moved file keeps its source's mode)
		function tools.fs_commit(_, _, path, content, cur, tool, opts)
			return commit(mare.fs.resolve(path), content, cur, tool, opts)
		end

		local function edit_result_display(path, old, new)
			return ui.Diff({ old = old or "", new = new, path = path })
		end

		local IMAGE_EXT =
			{ png = "image/png", jpg = "image/jpeg", jpeg = "image/jpeg", gif = "image/gif", webp = "image/webp" }

		tools.register(tools, ctx, "read", {
			readonly = true,
			side_effect = "read",
			idempotent = true,
			snippet = "Read file contents",
			guidelines = { "Use read to examine files instead of cat or sed." },
			description = function(_, mode)
				return "Read a file. Output is truncated to "
					.. MAX_LINES
					.. " lines or 50KB; use offset/limit for large files. Read a file before editing it."
			end,
			parameters = {
				type = "object",
				properties = {
					path = { type = "string", description = "Path to the file (relative or absolute)" },
					offset = { type = "integer", description = "Line to start from (1-indexed)" },
					limit = { type = "integer", description = "Maximum number of lines to read" },
				},
				required = { "path" },
			},
			summary = function(a)
				return ("Read(%s)"):format(short(a.path))
			end,
			execute = function(a, t)
				local path = abs(a.path)
				local st = mare.fs.stat(path)
				if not st then
					record(path, { kind = "absent" }) -- a later write may create it
					error("File not found: " .. a.path)
				end
				if st.kind == "dir" then
					local names = {}
					for _, e in ipairs(mare.fs.list(path)) do
						names[#names + 1] = e.name .. (e.kind == "dir" and "/" or "")
					end
					return { content = table.concat(names, "\n") }
				end
				local ext = string.lower(string.match(path, "%.(%w+)$") or "")
				if IMAGE_EXT[ext] and mare.image then
					tools.observe(tools, ctx, path)
					local img, err = mare.image.load(path, { max_dim = cfg.image_max_dim })
					if not img then
						return { content = "Cannot load image: " .. tostring(err), is_error = true }
					end
					return {
						content = {
							{
								type = "text",
								text = ("Image %s (%dx%d)"):format(rel(path), img.width or 0, img.height or 0),
							},
							{ type = "image", data = img.data, mime = img.mime },
						},
						details = { image = true, lines = 0 },
					}
				end
				-- binary files are refused with their type and size, before loading them (dsh)
				local sn = mare.fs.sniff(path)
				if sn.binary then
					return {
						content = ("Cannot read %s: it is a binary file (%s, %d bytes). Use a tool that understands this format."):format(
							a.path,
							sn.kind,
							sn.size
						),
						is_error = true,
						error_code = "binary_file",
					}
				end
				local offset = math.max(1, a.offset or 1)
				local limit = a.limit or MAX_LINES
				local not_text = {
					content = ("Cannot read %s: invalid UTF-8 text. read shows UTF-8 text files only; convert it (e.g. iconv) or inspect it with a tool that knows its encoding."):format(
						a.path
					),
					is_error = true,
					error_code = "not_text",
				}
				local sel, total
				if (st.size or 0) >= cfg.read_stream_min_bytes then
					-- large file: stream it, keep only the window (dsh tool-fs read)
					local w, werr = mare.fs.read_window(path, { offset = offset, limit = limit })
					if not w then
						if string.find(tostring(werr), "(not_text)", 1, true) then
							return not_text
						end
						error(werr, 0)
					end
					record(path, { kind = "present", size = w.size, mtime = st.mtime, hash = w.hash })
					sel, total = w.lines, w.total
				else
					local data = assert(mare.fs.read(path))
					if not utf8.len(data) then
						return not_text
					end
					record(path, (version_of(path, data)))
					local lines = mare.text.split_lines(data)
					total = #lines
					sel = {}
					for i = offset, math.min(total, offset + limit - 1) do
						sel[#sel + 1] = lines[i]
					end
				end
				local body = table.concat(sel, "\n")
				-- head truncation by bytes too (pi: read keeps the beginning, continue with offset)
				local cut, info = mare.text.truncate(body, { max_lines = limit, max_bytes = MAX_BYTES, keep = "head" })
				local last = math.min(total, offset + limit - 1)
				if info.truncated then
					body = string.gsub(cut, "\n%[… %d+ lines omitted …%]$", "")
					last = offset + info.shown_lines - 1
				end
				if last < total then
					body = body
						.. ("\n\n[lines %d-%d of %d; continue with offset=%d]"):format(offset, last, total, last + 1)
				end
				return {
					content = body,
					no_truncate = true,
					details = { lines = math.max(0, last - offset + 1), total = total },
				}
			end,
			render = function(a, res)
				local n = res.details and res.details.lines or 0
				return ui.Line({ ui.Span(("Read %d line%s"):format(n, n == 1 and "" or "s")):hl("MareMuted") })
			end,
		})

		tools.register(tools, ctx, "write", {
			side_effect = "write",
			idempotent = true, -- writing the same content twice leaves the same file
			snippet = "Create or overwrite files",
			guidelines = { "Use write only for new files or complete rewrites." },
			description = "Write content to a file, creating parent directories. To overwrite an existing file, read it first.",
			parameters = {
				type = "object",
				properties = {
					path = { type = "string", description = "File path" },
					content = { type = "string", description = "Full file content" },
				},
				required = { "path", "content" },
			},
			summary = function(a)
				return ("Write(%s)"):format(short(a.path))
			end,
			execute = function(a)
				local path = abs(a.path)
				return tools.with_file_lock(tools, ctx, { path }, function()
					local cur, gerr = guard(path, "write", "write")
					if not cur then
						return { content = gerr, is_error = true, error_code = "fs_guard" }
					end
					local old = cur.data
					local ok, werr = commit(path, a.content, cur, "write")
					if not ok then
						return { content = werr, is_error = true, error_code = "fs_guard" }
					end
					local lines = #mare.text.split_lines(a.content)
					return {
						content = (old and "Updated " or "Created ")
							.. rel(path)
							.. (" (%d line%s)"):format(lines, lines == 1 and "" or "s"),
						details = { path = path, old = old, new = a.content },
						display = old and edit_result_display(rel(path), old, a.content) or nil,
					}
				end)
			end,
			-- the approval dialog's diff: the file as it is against the new content
			preview = function(a)
				local path = abs(a.path)
				return edit_result_display(rel(path), mare.fs.read(path) or "", a.content or "")
			end,
			render = function(a, res, expanded)
				if res.is_error then
					return nil
				end
				local d = res.details or {}
				if d.old then
					return edit_result_display(rel(d.path), d.old, d.new)
				end
				local n = #mare.text.split_lines(d.new or "")
				if expanded then
					return ui.Code(d.new or "", string.match(d.path or "", "%.(%w+)$") or "")
				end
				return ui.Line({ ui.Span(("Wrote %d line%s"):format(n, n == 1 and "" or "s")):hl("MareMuted") })
			end,
		})

		local replace_params = {
			type = "object",
			properties = {
				path = { type = "string" },
				old_string = {
					type = "string",
					description = "Exact text to replace (must be unique unless replace_all)",
				},
				new_string = { type = "string" },
				replace_all = { type = "boolean" },
			},
			required = { "path", "old_string", "new_string" },
		}

		tools.register(tools, ctx, "edit", {
			side_effect = "write",
			idempotent = false,
			enabled = function(_, mode)
				return mode == "replace"
			end,
			snippet = "Make precise file edits",
			guidelines = { "Read a file before editing it; prefer edit over write for changes to existing files." },
			description = "Replace exact text in a file you have read. old_string must match exactly once unless replace_all.",
			parameters = replace_params,
			summary = function(a)
				return ("Edit(%s)"):format(short(a.path))
			end,
			execute = function(a)
				local path = abs(a.path)
				if not mare.fs.exists(path) then
					return { content = "File not found: " .. a.path, is_error = true }
				end
				return tools.with_file_lock(tools, ctx, { path }, function()
					local cur, gerr = guard(path, "edit", "edit")
					if not cur then
						return { content = gerr, is_error = true, error_code = "fs_guard" }
					end
					local old = cur.data
					local new, e = mare.text.replace(old, a.old_string or "", a.new_string or "", a.replace_all)
					if not new then
						local msg = tostring(e)
						return {
							content = msg,
							is_error = true,
							-- dsh FS_AMBIGUOUS_EDIT: callers can tell "several matches" from "not found"
							error_code = string.find(msg, "^ambiguous_edit") and "ambiguous_edit" or "edit_not_found",
						}
					end
					-- an edit that leaves the bytes unchanged is a mistake, not a success (oh-my-pi)
					if new == old then
						return {
							content = ("edit %s: the replacement leaves the file unchanged"):format(rel(path)),
							is_error = true,
						}
					end
					local ok, werr = commit(path, new, cur, "edit")
					if not ok then
						return { content = werr, is_error = true, error_code = "fs_guard" }
					end
					local add, del = mare.text.diff_stats(old, new)
					local out = ("Edited %s (+%d -%d)"):format(rel(path), add, del)
					return { content = out, details = { path = path, old = old, new = new } }
				end)
			end,
			-- the approval dialog's diff: the replacement applied in memory (nothing when it
			-- wouldn't apply — the call then fails with its own error)
			preview = function(a)
				local path = abs(a.path)
				local old = mare.fs.read(path)
				local new = old and mare.text.replace(old, a.old_string or "", a.new_string or "", a.replace_all)
				return new and edit_result_display(rel(path), old, new) or nil
			end,
			render = function(a, res)
				if res.is_error then
					return nil
				end
				local d = res.details or {}
				return edit_result_display(rel(d.path or a.path), d.old, d.new)
			end,
		})

		-- resolved lazily: a missing Git Bash on Windows only matters once a command runs
		local shell_cfg, shell_err
		local function shell_config()
			if not shell_cfg and not shell_err then
				shell_cfg, shell_err = mare.proc.shell({ shell_path = cfg.shell })
			end
			return shell_cfg, shell_err
		end

		-- the powershell tool's configuration (Windows; resolved below, where the tool registers)
		local ps_cfg, ps_err

		--- shell() -> {path, args, transport, kind} | nil, err — the shell model commands default
		--- to: PowerShell when it replaces bash, or inside the Windows default-tier sandbox where
		--- Git Bash can't start (SPEC §2.2; the bash tool then returns SANDBOX_MSYS_UNSUPPORTED);
		--- otherwise the bash tool's shell
		function tools.shell(_, _)
			if mare.os == "windows" and ps_cfg then
				if cfg.powershell == "replace" then
					return ps_cfg
				end
				local sh = not cfg.shell and mare.proc.shell({ model = true })
				if sh and sh.kind == "powershell" then
					local c = { msys_blocked = true }
					for k, v in pairs(ps_cfg) do
						c[k] = v
					end
					return c
				end
			end
			return shell_config()
		end

		--- shell_command(cmd) -> program, args, input? : applies the configured shell and prelude.
		--- `input` (stdin) is set for shells that take the script on stdin (legacy WSL launcher).
		function tools.shell_command(_, _, cmd)
			local pre = cfg.prelude
			if type(pre) == "table" then
				pre = table.concat(pre, "\n")
			end
			if pre and pre ~= "" then
				-- variables the prelude activates (mise, direnv) are scrubbed like the inherited ones
				-- (SPEC §3.6 part two.6); explicitly kept / set names survive
				local keep = {}
				for _, n in ipairs((cfg.env or {}).include or {}) do
					keep[#keep + 1] = n
				end
				for n in pairs((cfg.env or {}).set or {}) do
					keep[#keep + 1] = n
				end
				local skip = #keep > 0 and ('case "$__mare_v" in %s) continue;; esac; '):format(table.concat(keep, "|"))
					or ""
				cmd = pre
					.. "\nfor __mare_v in $(env | sed -n 's/^\\([A-Za-z_][A-Za-z0-9_]*\\)=.*/\\1/p'); do "
					.. skip
					.. 'case "$(printf %s "$__mare_v" | tr a-z A-Z)" in *KEY*|*PASSWORD*|*SECRET*|*TOKEN*) unset "$__mare_v";; esac; '
					.. "done; unset __mare_v\n"
					.. cmd
			end
			local sh, err = shell_config()
			if not sh then
				error(err, 0)
			end
			local args = {}
			for i, a in ipairs(sh.args) do
				args[i] = a
			end
			if sh.transport == "stdin" then
				return sh.path, args, cmd
			end
			args[#args + 1] = cmd
			return sh.path, args
		end

		--- process_env(extra?) -> env for spawned commands (MARE_* + non-interactive defaults)
		function tools.process_env(_, _, extra)
			local env = {
				TERM = "dumb",
				PAGER = "cat",
				GIT_PAGER = "cat",
				GH_PAGER = "cat",
				NO_COLOR = "1",
				MARE_CWD = mare.cwd,
			}
			-- a UTF-8 locale when the user's environment sets none (Codex UNIFIED_EXEC_ENV); never
			-- overrides LANG / LC_ALL / LC_CTYPE the user set. macOS has no C.UTF-8 locale.
			local function set_env(k)
				local v = mare.env(k)
				return v ~= nil and v ~= ""
			end
			if mare.os ~= "windows" and not (set_env("LANG") or set_env("LC_ALL") or set_env("LC_CTYPE")) then
				local loc = mare.os == "macos" and "en_US.UTF-8" or "C.UTF-8"
				env.LANG, env.LC_CTYPE = loc, loc
			end
			local m = ctx.llm and ctx.llm:current()
			if m then
				env.MARE_MODEL = m.ref
				env.MARE_EFFORT = ctx.llm:effort() or ""
			end
			local ok, st = pcall(function()
				return ctx.agent and ctx.agent:state()
			end)
			if ok and st and st.session_id then
				env.MARE_SESSION_ID = st.session_id
			end
			-- this session's peer socket, when it has one: `mare peer send` from a tool reaches
			-- it (SPEC §5.11; injected after the env scrub like every MARE_* value)
			local me = mare.peers and mare.peers.self()
			if me and me.socket then
				env.MARE_PEER_SOCKET = me.socket
			end
			for k, v in pairs((cfg.env or {}).set or {}) do
				env[k] = v
			end
			for k, v in pairs(extra or {}) do
				env[k] = v
			end
			return env
		end
		--- env_policy() -> {env_include, env_exclude} for mare.proc.run / start / pty
		function tools.env_policy(_, _)
			local e = cfg.env or {}
			return { env_include = e.include or {}, env_exclude = e.exclude or {} }
		end
		-- spill files carry the owning pid; files of processes that no longer exist are leftovers
		-- of a crash and are removed at startup (SPEC §8.1 part three; mare's own — no reference
		-- project cleans these up)
		local function new_spill()
			return ("%s/spill/bash-%d-%s-%s.log"):format(
				mare.paths.state,
				mare.pid or 0,
				mare.date("%Y%m%d-%H%M%S"),
				mare.crypto.random_hex(3)
			)
		end
		local function clean_spill()
			local dir = mare.paths.state .. "/spill"
			local ok, entries = pcall(mare.fs.list, dir)
			if not ok or type(entries) ~= "table" then
				return
			end
			for _, e in ipairs(entries) do
				local name = type(e) == "table" and e.name or e
				local pid = type(name) == "string" and tonumber(string.match(name, "^%a+%-(%d+)%-"))
				if pid and pid ~= mare.pid and not mare.proc.alive(pid) then
					pcall(mare.fs.remove, dir .. "/" .. name)
				end
			end
		end
		ctx:spawn(clean_spill)

		--- result of a bash run. r = {out, dropped, code, notes={...}, failed, sandbox, program}
		-- command output → model text; binary bytes (NUL) are reported, not passed on (pi
		-- sanitizeBinaryOutput). Returns the cleaned text and whether binary bytes were seen;
		-- bash_result reports the latter (r.binary).
		local function clean_output(raw)
			raw = raw or ""
			return mare.text.sanitize(raw), string.find(raw, "\0", 1, true) ~= nil
		end
		local function bash_result(a, r, spill)
			local out = r.out
			-- Git Bash/MSYS can't initialise under the Windows sandbox's restricted token
			-- (openai/codex#15016): a coded error naming the way out, not a raw runtime crash
			local msys = r.sandbox
				and mare.proc.sandbox.msys_failure({
					mechanism = r.sandbox.mechanism,
					code = r.code or r.exit_code,
					program = r.program,
					output = out,
				})
			if msys then
				pcall(mare.proc.spill_remove, spill)
				local res = coded_failure(msys)
				res.details = { code = r.code, output = out, job_id = r.job_id, sandbox = r.sandbox }
				return res
			end
			if r.binary then
				r.notes = r.notes or {}
				table.insert(r.notes, 1, "[the output contained binary data; non-text bytes were removed]")
			end
			local parts = { out }
			-- pi: when the output will be truncated, point the model at the complete output file
			local _, nlines = string.gsub(out, "\n", "")
			if (r.dropped or 0) > 0 or #out > MAX_BYTES or nlines > MAX_LINES then
				parts[#parts + 1] = ("\n[full output (%d lines in memory%s): %s]"):format(
					nlines + 1,
					(r.dropped or 0) > 0 and (", first %d bytes only in the file"):format(r.dropped) or "",
					spill
				)
			elseif not r.keep_spill then
				-- mare's own file: never removed as a (sandbox-checked) tool write that would
				-- read as a denial
				pcall(mare.proc.spill_remove, spill)
			end
			for _, n in ipairs(r.notes or {}) do
				parts[#parts + 1] = "\n" .. n
			end
			if r.code and r.code ~= 0 then
				parts[#parts + 1] = ("\n[exit code %d]"):format(r.code)
			end
			local text = table.concat(parts)
			if text == "" then
				text = "(no output)"
			end
			-- search output: cap each line (pi GREP_MAX_LINE_LENGTH)
			local first = string.match(a.command or "", "^%s*(%S+)")
			local search = first == "rg"
				or first == "grep"
				or first == "ag"
				or first == "fd"
				or first == "find"
				or first == "git"
			return {
				content = text,
				max_line_chars = search and cfg.max_line_chars or nil,
				is_error = (r.code ~= nil and r.code ~= 0) or r.failed == true,
				details = {
					code = r.code,
					output = out,
					job_id = r.job_id,
					-- reliable sandbox evidence (seatbelt/bwrap refusal, proxy-denied host) for the
					-- permissions layer's targeted hints; nil for ordinary failures
					sandbox_denials = r.denial and { r.denial } or nil,
					sandbox = r.sandbox,
				},
			}
		end

		--- bash without the jobs plugin: run to completion (or timeout) with mare.proc.run
		local function bash_direct(a, t, command_of)
			local tail = "" -- last few KB only, for the live view (full output comes from proc.run)
			local last = 0
			local prog, args, input = (command_of or function(c)
				return tools.shell_command(tools, ctx, c)
			end)(a.command)
			-- the complete output streams to a spill file while the command runs (the in-memory
			-- buffer keeps only the tail when output exceeds its cap)
			local spill = new_spill()
			local timeout_ms = math.min(a.timeout_ms or cfg.bash_timeout_ms, cfg.bash_max_timeout_ms)
			local started = mare.task.clock()
			local r = mare.proc.run({
				cmd = prog,
				args = args,
				input = input,
				stderr = "merge",
				spill = spill,
				timeout_ms = timeout_ms,
				cancel = t.cancel,
				cwd = a._cwd,
				env = tools.process_env(tools, ctx),
				env_include = tools.env_policy(tools, ctx).env_include,
				env_exclude = tools.env_policy(tools, ctx).env_exclude,
				on_output = function(chunk)
					tail = tail .. chunk
					if #tail > 2 * cfg.live_tail_bytes then
						tail = string.sub(tail, -cfg.live_tail_bytes)
					end
					local now = mare.task.clock()
					if t.update and now - last > cfg.update_interval_ms then
						last = now
						t.update({ output = tail })
					end
				end,
			})
			local notes = {}
			if r.timed_out then
				-- pi bash.ts: say what the limit was and how long it ran
				notes[#notes + 1] = ("[command timed out after %.1fs (timeout %.1fs)]"):format(
					(mare.task.clock() - started) / 1000,
					timeout_ms / 1000
				)
			end
			if r.cancelled then
				notes[#notes + 1] = "[command aborted]"
			end
			if r.background_left then
				-- the shell exited but something it started still holds the output (pi bash.ts)
				notes[#notes + 1] = "[the command exited; background processes it started are still running]"
			end
			if r.stop_unconfirmed then
				-- SPEC §3.6 part five: never claim the tree was cleaned up when it wasn't confirmed
				notes[#notes + 1] = "[stop_unconfirmed: the process tree could not be confirmed stopped]"
			end
			local out, binary = clean_output(r.stdout or "")
			return bash_result(a, {
				out = out,
				binary = binary,
				dropped = r.dropped,
				code = r.code,
				notes = notes,
				failed = r.timed_out or r.cancelled,
				denial = r.denial,
				sandbox = r.sandbox,
				program = prog,
			}, spill)
		end

		--- the output ends like an interactive question (`[y/N]`, `password:`): stdin is empty, so it
		--- will never get an answer — say so (SPEC §8.1 "命令在等输入")
		local PROMPTS =
			{ "%[[yY]/[nN]%]", "%([yY]es/[nN]o%)", "[Pp]assword[^\n]*:", "[Pp]assphrase[^\n]*:", "[Cc]ontinue%?" }
		local function input_prompt_hint(out)
			local tail = string.sub(string.gsub(out or "", "%s+$", ""), -200)
			local last = string.match(tail, "([^\n]*)$") or ""
			for _, p in ipairs(PROMPTS) do
				if string.find(last, p) then
					return "[the command seems to be waiting for input ("
						.. mare.text.trunc_width(last, 60)
						.. "); stdin is empty, so it won't get an answer — rerun it non-interactively (e.g. a --yes flag) or stop it]"
				end
			end
		end
		--- bash through the jobs plugin (SPEC §5.7): every command is a job; run_in_background
		--- returns at once; a foreground command that outlives its timeout moves to the background
		--- instead of being killed.
		local function bash_job(J, a, t, command_of)
			local prog, args, input = (command_of or function(c)
				return tools.shell_command(tools, ctx, c)
			end)(a.command)
			local spill = new_spill()
			local desc = a.description
			if not desc or desc == "" then
				desc = mare.text.trunc_width((string.gsub(a.command or "", "%s+", " ")), 60)
			end
			local job, err = J.start(J, ctx, {
				kind = "bash",
				description = desc,
				cmd = prog,
				args = args,
				input = input,
				cwd = a._cwd,
				env = tools.process_env(tools, ctx),
				env_include = tools.env_policy(tools, ctx).env_include,
				env_exclude = tools.env_policy(tools, ctx).env_exclude,
				spill = spill,
				background = a.run_in_background == true,
			})
			if not job then
				return { content = "Could not start the command: " .. tostring(err), is_error = true }
			end
			if a.run_in_background then
				return {
					content = ("Started background job %s. You will be notified when it finishes; "):format(job.id)
						.. ("read its output any time with job_output(%q)."):format(job.id),
					details = { job_id = job.id },
				}
			end
			local h = job.handle
			local limit = math.min(a.timeout_ms or cfg.bash_timeout_ms, cfg.bash_max_timeout_ms)
			local t0 = mare.task.clock()
			local st
			-- silence (`stall_ms`) and Ctrl+B move it to the background too, like the persistent
			-- shell (Codex unified_exec yield)
			local last_out, last_bytes, gen0 = t0, 0, detach_gen
			local why -- "stalled" | "detached" | nil (timeout)
			fg_commands = fg_commands + 1
			while true do
				local left = limit - (mare.task.clock() - t0)
				if left <= 0 then
					break
				end
				st = h:wait({ timeout_ms = math.min(150, left), cancel = t.cancel })
				if t.update then
					t.update({ output = h:tail(cfg.live_tail_bytes) })
				end
				if st.state == "exited" or st.cancelled then
					break
				end
				local now = mare.task.clock()
				if (st.bytes or 0) ~= last_bytes then
					last_bytes, last_out = st.bytes or 0, now
				end
				if detach_gen ~= gen0 then
					why = "detached"
					break
				end
				if cfg.stall_ms > 0 and now - last_out >= cfg.stall_ms then
					why = "stalled"
					break
				end
			end
			fg_commands = fg_commands - 1
			if st and st.cancelled and st.state ~= "exited" then
				-- the tool call itself was cancelled (Esc): the command goes with it
				J.kill(J, ctx, job.id, "cancelled")
				local r = h:read({ max_bytes = cfg.bash_read_bytes })
				local out, binary = clean_output(r.text or "")
				return bash_result(a, {
					out = out,
					binary = binary,
					dropped = r.dropped,
					notes = { "[command aborted]" },
					failed = true,
					job_id = job.id,
				}, spill)
			end
			if not st or st.state ~= "exited" then
				-- outlived the timeout, went silent or was sent away: keep it running as a
				-- background job
				J.background(J, ctx, job.id)
				local r = h:read({ max_bytes = cfg.bash_read_bytes })
				local out = clean_output(r.text or "")
				local head
				if why == "detached" then
					head = ("[moved to background job %s by the user — check it with job_output]"):format(job.id)
				elseif why == "stalled" then
					head = ("[no output for %ds; still running as background job %s — check it with job_output, or stop it with job_kill]"):format(
						cfg.stall_ms // 1000,
						job.id
					)
					local hint = input_prompt_hint(out)
					if hint then
						head = head .. "\n" .. hint
					end
				else
					head = ("[still running after %dms; moved to background job %s]"):format(limit, job.id)
				end
				return {
					content = head .. (out ~= "" and ("\n" .. out) or ""),
					details = { output = out, job_id = job.id },
				}
			end
			local r = h:read({ max_bytes = cfg.bash_read_bytes })
			local denial, report
			if h.sandbox_denied then
				denial = h:sandbox_denied(r.text or "")
				report = h:sandbox()
			end
			local notes = {}
			if job.kill_reason then
				notes[#notes + 1] = ("[stopped: %s]"):format(job.kill_reason)
			end
			local out, binary = clean_output(r.text or "")
			return bash_result(a, {
				out = out,
				binary = binary,
				dropped = r.dropped,
				code = st.code,
				notes = notes,
				failed = job.kill_reason ~= nil or (st.code == nil and st.signal ~= nil),
				job_id = job.id,
				denial = denial,
				sandbox = report,
				program = prog,
			}, spill)
		end

		---------------------------------------------------------------------------
		-- the shell's working directory (SPEC §8.1 part three; user decision, after Claude Code;
		-- design idea from pi_agent_rust's bash session, no code taken): a `cd` carries over to the
		-- next bash call. Updated only when a foreground command exits 0; checked before every call
		-- and, when the directory is gone, reset to the session's starting directory with a note to
		-- the model (dsh working-directory ensure()); recorded as `working-directory/change` in the
		-- session and restored on resume; background jobs keep the directory they started in; an
		-- explicit `workdir` runs there without changing the carried-over directory (Codex).
		---------------------------------------------------------------------------
		local function set_shell_cwd(dir, reason)
			if dir == shell_cwd then
				return
			end
			local from = shell_cwd
			shell_cwd = dir
			if ctx.session then
				pcall(
					ctx.session.record,
					ctx.session,
					"working-directory/change",
					{ from = from, to = dir, reason = reason }
				)
			end
			ctx:emit("working-directory/change", { from = from, to = dir, reason = reason })
		end
		--- cwd() -> the directory the next bash command starts in
		function tools.cwd(_, _)
			return shell_cwd
		end
		--- the carried-over directory, or the starting one (with a note) when it no longer exists
		local function ensure_shell_cwd()
			local st = mare.fs.stat(shell_cwd)
			if st and st.kind == "dir" then
				return shell_cwd, nil
			end
			local gone = shell_cwd
			set_shell_cwd(start_cwd, "missing")
			return shell_cwd,
				("[working directory %s no longer exists; this command ran in %s]"):format(gone, start_cwd)
		end
		ctx:on("session/loaded", function(ev)
			reset_shell()
			start_cwd = mare.cwd
			shell_cwd = mare.cwd
			-- the session plugin decides (resume_cwd): the last recorded shell directory, a chosen
			-- session directory, or nil for the launch directory
			if ev and type(ev.shell_cwd) == "string" then
				shell_cwd = ev.shell_cwd
			end
		end)
		-- tail reads stop at the newest compaction: write the directory again after one
		ctx:on("compact/after", function()
			if shell_cwd ~= start_cwd and ctx.session then
				pcall(ctx.session.record, ctx.session, "working-directory/change", {
					from = start_cwd,
					to = shell_cwd,
					reason = "compaction",
				})
			end
		end)
		-- One persistent shell (dsh shell/tool-bash-persistent, translated; MIT): commands are sent
		-- on stdin wrapped in nonce markers — `printf START; eval -- $'cmd'; s=$?; printf END s:pwd`
		-- — and run in order. exit, timeout, cancellation or a write failure: reset, never repair; the
		-- next call starts fresh (in the last directory that still exists).
		local SHELL_RESET = "The persistent bash shell was reset; the next bash call starts with a fresh environment."
		-- pshell = { h = job handle, policy = policy version it was started under }
		local shell_tx, shell_rx = mare.task.channel()
		shell_tx:send(true)
		local function bash_quote(v)
			return "$'" .. v:gsub("\\", "\\\\"):gsub("'", "\\'"):gsub("\r", "\\r"):gsub("\n", "\\n") .. "'"
		end
		--- `stop`: false leaves the old shell running (it still has a command to finish), a table
		--- is the job's stop options, nil a quick stop
		function reset_shell(stop)
			local old = pshell
			pshell = nil
			if old and stop ~= false then
				pcall(old.h.stop, old.h, type(stop) == "table" and stop or { grace_ms = 500 })
			end
		end
		ctx:on("dispose", function()
			reset_shell()
		end)
		local function start_shell(cwd)
			local sh, err = shell_config()
			if not sh then
				return nil, err
			end
			-- the same program, reading its script from stdin (`-lc` → `-l`)
			local args = {}
			for _, a in ipairs(sh.args) do
				local flags = string.match(a, "^%-(%a*)c$")
				if flags then
					if flags ~= "" then
						args[#args + 1] = "-" .. flags
					end
				else
					args[#args + 1] = a
				end
			end
			local pol = tools.env_policy(tools, ctx)
			local ok, h = pcall(mare.proc.start, {
				cmd = sh.path,
				args = args,
				cwd = cwd,
				stdin = true,
				env = tools.process_env(tools, ctx),
				env_include = pol.env_include,
				env_exclude = pol.env_exclude,
				buffer_bytes = 8 * 1024 * 1024,
			})
			if not ok then
				return nil, tostring(h)
			end
			-- the prelude (and the scrub of what it activates) runs once, at the start
			local _, pargs, input = tools.shell_command(tools, ctx, ":")
			local script = input or (pargs and pargs[#pargs]) or ":"
			pcall(h.write, h, script .. "\n")
			pshell = { h = h, policy = policy_version(), program = sh.path }
			return pshell
		end
		--- bounded output for the persistent shell (Codex HeadTailBuffer, adapted): the first and
		--- last `cap/2` bytes stay in memory; once the output passes `cap`, all of it also streams
		--- to a spill file, so nothing is lost and memory stays bounded however much is printed.
		--- result() → {out, spill?, dropped?}
		local function new_output_acc(cap)
			local half = math.max(1, cap // 2)
			local o = { head = "", tail = "", total = 0 }
			function o:push(s)
				if s == "" then
					return
				end
				self.total = self.total + #s
				if self.spill then
					pcall(mare.proc.spill_write, self.spill, s, true)
				end
				if #self.head < half then
					local take = string.sub(s, 1, half - #self.head)
					self.head = self.head .. take
					s = string.sub(s, #take + 1)
				end
				self.tail = self.tail .. s
				if not self.spill and self.total > cap then
					self.spill = new_spill()
					pcall(mare.proc.spill_write, self.spill, self.head .. self.tail)
				end
				if #self.tail > cap then
					self.tail = string.sub(self.tail, -half)
				end
			end
			function o:tail_of(n)
				local all = #self.head + #self.tail
				if all == self.total then
					return string.sub(self.head .. self.tail, -n)
				end
				return string.sub(self.tail, -n)
			end
			function o:result()
				local kept = #self.head + #self.tail
				if kept == self.total then
					return { out = self.head .. self.tail, spill = self.spill }
				end
				local tail = string.sub(self.tail, -half)
				local dropped = self.total - #self.head - #tail
				return {
					out = self.head .. ("\n[… %d bytes omitted …]\n"):format(dropped) .. tail,
					spill = self.spill,
					omitted = dropped,
				}
			end
			return o
		end
		--- run one command in the persistent shell: {out, code, notes, failed, job_id?}
		local function run_persistent(a, t)
			local base, note = ensure_shell_cwd()
			if pshell and pshell.policy ~= policy_version() then
				reset_shell()
			end
			local notes = {}
			if note then
				notes[#notes + 1] = note
				reset_shell()
			end
			local fresh = pshell == nil
			local s, err = pshell or start_shell(base)
			if not s then
				return { out = "Could not start the shell: " .. tostring(err), failed = true, notes = notes }
			end
			local h = s.h
			local nonce = mare.crypto.random_hex(8)
			local START, END = "__MARE_BASH_START_" .. nonce .. "__", "__MARE_BASH_END_" .. nonce .. ":"
			local pwd = mare.os == "windows" and "$( (pwd -W 2>/dev/null || pwd -P) )" or "$(pwd -P 2>/dev/null)"
			-- stdin is empty (SPEC §8.1): a command that reads it gets EOF instead of eating the
			-- shell's control channel or hanging
			-- the session's MARE_* values are re-exported before every command: the shell outlives
			-- /model, /effort and session switches, and children must see this session's current
			-- values (SPEC §3.6 part two.6: injected after the scrub, never inherited)
			local exports = {}
			local penv = tools.process_env(tools, nil)
			for _, k in ipairs({ "MARE_SESSION_ID", "MARE_MODEL", "MARE_EFFORT", "MARE_CWD", "MARE_PEER_SOCKET" }) do
				if penv[k] ~= nil then
					exports[#exports + 1] = ("export %s=%s; "):format(k, bash_quote(tostring(penv[k])))
				else
					exports[#exports + 1] = ("unset %s; "):format(k)
				end
			end
			-- stderr joins stdout for the command (2>&1): on two pipes, stderr written before the
			-- START marker is read would be dropped as pre-command noise, and its order against
			-- stdout would be lost
			-- exports are prepended after formatting: their values may contain `%`
			local line = table.concat(exports)
				.. ("printf '%%s\\n' %s; eval -- %s </dev/null 2>&1; __mare_s=$?; printf '%%s%%s:%%s\\n' %s \"$__mare_s\" \"%s\"\n"):format(
					bash_quote(START),
					bash_quote(a.command),
					bash_quote(END),
					pwd
				)
			if not pcall(h.write, h, line) then
				reset_shell()
				return {
					out = "",
					failed = true,
					notes = { "[shell exited before the command could be sent]", SHELL_RESET },
				}
			end
			-- output is scanned incrementally: each read is searched for the next marker together
			-- with a marker-length carry, never the whole output again; the body is kept bounded
			-- stdout only: the command's own stderr joins it (2>&1 above), while the shell's stderr
			-- carries its xtrace / verbose echo of this wrapper line (`set -x` / `set -v` left on
			-- by an earlier command) — markers included, which leaked into the output and hid the
			-- real END marker (SPEC §6.8.1: internal markers are never shown)
			local SHELL_READ = { max_bytes = 1024 * 1024, stream = "stdout" }
			local acc = new_output_acc(cfg.shell_buffer_bytes)
			local phase, carry, trailer = "start", "", ""
			-- where the command's output goes: this call's result, or (once moved to the
			-- background) the job's buffer
			local sink = function(s)
				acc:push(s)
			end
			local function feed(text)
				if phase == "start" then
					local win = carry .. text
					local sp = string.find(win, START, 1, true)
					if not sp then
						carry = string.sub(win, -(#START - 1))
						return
					end
					phase, carry, text = "body", "", string.sub(win, sp + #START)
				end
				if phase == "body" then
					local win = carry .. text
					local e = string.find(win, END, 1, true)
					if not e then
						local keep = math.min(#win, #END - 1)
						sink(string.sub(win, 1, #win - keep))
						carry = string.sub(win, #win - keep + 1)
						return
					end
					sink(string.sub(win, 1, e - 1))
					phase, carry, text = "trailer", "", string.sub(win, e + #END)
				end
				trailer = trailer .. text
			end
			--- what was produced so far (on exit, cancellation or timeout): the body plus any
			--- unscanned carry. `keep_carry`: the scan goes on (moved to the background), so a
			--- carry that may hold the start of the END marker stays for it.
			local function so_far(keep_carry)
				if phase == "body" then
					-- keep only the part of the carry that could still begin the END marker
					local keep = 0
					if keep_carry then
						for k = math.min(#carry, #END - 1), 1, -1 do
							if string.sub(carry, -k) == string.sub(END, 1, k) then
								keep = k
								break
							end
						end
					end
					acc:push(string.sub(carry, 1, #carry - keep))
					carry = string.sub(carry, #carry - keep + 1)
				end
				local res = acc:result()
				res.out = string.gsub(res.out, "^\r?\n", "")
				return res
			end
			--- After the move to the background: a job handle for this one command, not for the
			--- shell (dsh tool-bash promotes the command's own execution, never the session). It
			--- keeps scanning the shell's output for this command's END marker and the job ends
			--- there; the shell isn't reused (the next call already gets a fresh one), so it is
			--- stopped then. Same interface as a mare.proc job (see the jobs plugin).
			local function command_handle()
				local cap = cfg.shell_buffer_bytes
				local q = { unread = "", lost = 0, tail = "", total = 0, started = mare.task.clock() }
				sink = function(s)
					if s == "" then
						return
					end
					q.total = q.total + #s
					q.unread = q.unread .. s
					if #q.unread > cap then
						q.lost = q.lost + #q.unread - cap
						q.unread = string.sub(q.unread, -cap)
					end
					q.tail = q.tail .. s
					if #q.tail > cap then
						q.tail = string.sub(q.tail, -cap)
					end
				end
				local function ended(code, signal)
					q.state, q.code, q.signal, q.ended = "exited", code, signal, mare.task.clock()
				end
				local function trailer_code()
					return phase == "trailer" and tonumber(string.match(trailer, "^(%d+):[^\n]*\n")) or nil
				end
				local function pump()
					if q.state then
						return
					end
					local r = h:read(SHELL_READ)
					if r.text and r.text ~= "" then
						feed(r.text)
					end
					local code = trailer_code()
					if code then
						ended(code)
						ctx:spawn(function()
							pcall(h.stop, h, { grace_ms = 500 })
						end)
						return
					end
					local st = h:status()
					if st.state == "exited" then
						feed((h:read(SHELL_READ)).text or "")
						if phase == "body" then
							sink(carry)
							carry = ""
						end
						ended(trailer_code() or st.code, st.signal)
					end
				end
				local hd = {}
				function hd.status()
					pump()
					return {
						state = q.state or "running",
						code = q.code,
						signal = q.signal,
						elapsed_ms = (q.ended or mare.task.clock()) - q.started,
						bytes = q.total,
						unread = #q.unread + q.lost,
					}
				end
				function hd.read(_, o)
					pump()
					local max = (o and o.max_bytes) or 50 * 1024
					local text = string.sub(q.unread, 1, max)
					q.unread = string.sub(q.unread, max + 1)
					local dropped = q.lost
					q.lost = 0
					return { text = text, dropped = dropped, done = q.state ~= nil and q.unread == "" }
				end
				function hd.tail(_, n)
					pump()
					return string.sub(q.tail, -(n or 4096))
				end
				function hd.wait(self, o)
					local deadline = o and o.timeout_ms and (mare.task.clock() + o.timeout_ms)
					local cancel = o and o.cancel
					while true do
						pump()
						if q.state then
							return self:status()
						end
						if cancel and cancel:is_cancelled() then
							local st = self:status()
							st.cancelled = true
							return st
						end
						local left = deadline and (deadline - mare.task.clock()) or 100
						if left <= 0 then
							local st = self:status()
							st.timed_out = true
							return st
						end
						h:wait({ timeout_ms = math.min(100, left), cancel = cancel })
					end
				end
				function hd.kill(_, sig)
					return h:kill(sig)
				end
				function hd.stop(_, opts)
					return h:stop(opts)
				end
				return hd
			end
			local last = 0
			local limit = math.min(a.timeout_ms or cfg.bash_timeout_ms, cfg.bash_max_timeout_ms)
			local t0 = mare.task.clock()
			local last_out = t0
			local gen0 = detach_gen
			while true do
				local r = h:read(SHELL_READ)
				if r.text and r.text ~= "" then
					feed(r.text)
					last_out = mare.task.clock()
				end
				if phase == "trailer" then
					local code, dir = string.match(trailer, "^(%d+):([^\n]*)\n")
					if code then
						local res = so_far()
						res.out = string.gsub(res.out, "\r?\n$", "")
						if dir and dir ~= "" then
							if mare.os == "windows" then
								dir = string.gsub(dir, "/", "\\")
							end
							if dir ~= shell_cwd then
								set_shell_cwd(dir, "cd")
								notes[#notes + 1] = ("[working directory is now %s]"):format(dir)
							end
						end
						res.code, res.notes, res.fresh = tonumber(code), notes, fresh
						-- a failure the sandbox caused, with the path or host it refused (the
						-- permissions plugin's hint names it), like the one-shot runs. The shell's
						-- proxy outlives commands: a refused host counts only when this output names it
						if res.code ~= 0 and h.sandbox_denied then
							local ok, d = pcall(h.sandbox_denied, h, res.out)
							if ok and d and (not d.host or string.find(res.out, d.host, 1, true)) then
								res.denial = d
							end
						end
						return res
					end
				end
				if t.update and mare.task.clock() - last > cfg.update_interval_ms then
					last = mare.task.clock()
					t.update({ output = acc:tail_of(cfg.live_tail_bytes) })
				end
				local st = h:wait({ timeout_ms = 50, cancel = t.cancel })
				if st.state == "exited" then
					reset_shell(false)
					local rest = h:read(SHELL_READ)
					feed(rest.text or "")
					if phase == "start" then
						-- the marker never came: show what there was
						acc:push(carry)
						carry = ""
					end
					local res = so_far()
					-- what bash_result needs to recognise a shell that couldn't start (MSYS under
					-- the Windows sandbox: SANDBOX_MSYS_UNSUPPORTED)
					res.program = s.program
					res.sandbox = h.sandbox and select(2, pcall(h.sandbox, h)) or nil
					notes[#notes + 1] = st.signal and ("[shell killed by signal: %s]"):format(st.signal)
						or ("[shell exited: code %s]"):format(tostring(st.code))
					notes[#notes + 1] = SHELL_RESET
					res.code, res.notes, res.failed = st.code, notes, true
					return res
				end
				if st.cancelled or (t.cancel and t.cancel:is_cancelled()) then
					-- the user's interrupt (SPEC §6.8.1 row 4): SIGINT, 1 s, SIGTERM, the grace
					-- period, SIGKILL — a second Ctrl+C forces it. The signals go to the shell's
					-- process group, which the command shares (no job control); the shell is
					-- reset either way (SPEC §8.1: cancellation resets, never repairs)
					reset_shell({ interrupt = true })
					notes[#notes + 1] = "[command aborted]"
					notes[#notes + 1] = SHELL_RESET
					local res = so_far()
					res.notes, res.failed = notes, true
					return res
				end
				local now = mare.task.clock()
				local stalled = cfg.stall_ms > 0 and now - last_out >= cfg.stall_ms
				local detached = detach_gen ~= gen0
				if now - t0 >= limit or stalled or detached then
					-- outlived its timeout, silent for `stall_ms`, or sent away by the user (Ctrl+B):
					-- this command keeps running as a background job (SPEC §5.7 / §8.1) that ends
					-- with the command, and the next call gets a fresh shell
					reset_shell(false)
					local J = ctx:service("jobs")
					local id
					local res
					if J then
						res = so_far(true)
						local job = J.track(J, ctx, {
							kind = "bash",
							description = mare.text.trunc_width((string.gsub(a.command, "%s+", " ")), 60),
							handle = command_handle(),
							background = true,
						})
						id = job and job.id
					else
						pcall(h.stop, h, { grace_ms = 500 })
					end
					if detached and id then
						notes[#notes + 1] = ("[moved to background job %s by the user — check it with job_output]"):format(
							id
						)
					elseif stalled and now - t0 < limit then
						notes[#notes + 1] = id
								and ("[no output for %ds; still running as background job %s — check it with job_output, or stop it with job_kill]"):format(
									cfg.stall_ms // 1000,
									id
								)
							or "[command produced no output and was stopped]"
					else
						notes[#notes + 1] = id
								and ("[still running after %dms; moved to background job %s]"):format(limit, id)
							or ("[command timed out after %.1fs]"):format((now - t0) / 1000)
					end
					res = res or so_far()
					local hint = input_prompt_hint(res.out)
					if hint then
						notes[#notes + 1] = hint
					end
					notes[#notes + 1] = SHELL_RESET
					res.notes, res.failed, res.job_id = notes, id == nil, id
					return res
				end
			end
		end
		--- the bash tool: persistent shell, or a temporary one for `workdir`, background jobs,
		--- escalated sandboxes and `shell_session = "fresh"`
		local function bash_with_cwd(a, t, runner)
			local temp = cfg.shell_session ~= "persistent"
				or a.run_in_background
				or (a.workdir and a.workdir ~= "")
				or a.sandbox_permissions ~= nil
			if temp then
				local a2 = {}
				for k, v in pairs(a) do
					a2[k] = v
				end
				local base = cfg.shell_session == "persistent" and ensure_shell_cwd() or start_cwd
				if a.workdir and a.workdir ~= "" then
					local w = a.workdir
					if not string.match(w, "^/") and not string.match(w, "^%a:[/\\]") then
						w = base .. "/" .. w
					end
					a2._cwd = mare.fs.resolve(w)
				else
					a2._cwd = base
				end
				return runner(a2, t)
			end
			shell_rx:recv()
			fg_commands = fg_commands + 1
			local ok, r = pcall(run_persistent, a, t)
			fg_commands = fg_commands - 1
			shell_tx:send(true)
			if not ok then
				error(r, 0)
			end
			-- a flood already streamed to its own spill file (the complete output)
			local spill = r.spill or new_spill()
			local _, nlines = string.gsub(r.out or "", "\n", "")
			if not r.spill and (#(r.out or "") > MAX_BYTES or nlines > MAX_LINES) then
				pcall(mare.proc.spill_write, spill, r.out)
			end
			local notes = r.notes or {}
			if r.code then
				notes[#notes + 1] = ("[Command finished with exit code %d]"):format(r.code)
			end
			local out, binary = clean_output(r.out or "")
			local res = bash_result(a, {
				out = out,
				binary = binary,
				code = nil, -- the trailer above reports it
				exit_code = r.code, -- for the MSYS check only
				program = r.program,
				sandbox = r.sandbox,
				denial = r.denial,
				notes = notes,
				failed = r.failed,
				job_id = r.job_id,
			}, spill)
			res.is_error = res.is_error or (r.code ~= nil and r.code ~= 0)
			res.details = res.details or {}
			res.details.code = r.code
			return res
		end

		-- PowerShell (SPEC §2.2): discovery and arguments after pi; jobs, background and timeout
		-- handling are the bash ones (dsh tool-pwsh)
		local want_ps = cfg.powershell == true
			or cfg.powershell == "replace"
			or (cfg.powershell == "auto" and mare.os == "windows")
		if want_ps then
			ps_cfg, ps_err = mare.proc.powershell()
			if not ps_cfg and cfg.powershell ~= "auto" then
				ctx:log("warn", "powershell tool unavailable: " .. tostring(ps_err))
			end
		end
		local function ps_command(cmd)
			local args = {}
			for k, v in ipairs(ps_cfg.args) do
				args[k] = v
			end
			args[#args + 1] = cmd
			return ps_cfg.path, args
		end
		if ps_cfg then
			tools.register(tools, ctx, "powershell", {
				-- SPEC §5.7: the short description comes before the command
				param_order = { "description", "command", "timeout_ms", "run_in_background" },
				side_effect = "external",
				idempotent = false,
				snippet = "Execute PowerShell commands (Get-ChildItem, Select-String, etc.)",
				guidelines = {
					"Use PowerShell syntax and cmdlets in the powershell tool.",
					"Use run_in_background for long-running commands; you are notified when they finish.",
				},
				description = "Execute a PowerShell command in the working directory ("
					.. ps_cfg.path
					.. "). Same output limits, timeout_ms and run_in_background behaviour as bash.",
				parameters = {
					type = "object",
					properties = {
						description = {
							type = "string",
							description = "What the command does, 5-10 words, verb first",
						},
						command = { type = "string", description = "PowerShell command to execute" },
						timeout_ms = { type = "integer", description = "Timeout in milliseconds" },
						run_in_background = {
							type = "boolean",
							description = "Start as a background job and return its id immediately",
						},
					},
					required = { "command" },
				},
				timeout_ms = 24 * 3600 * 1000,
				summary = function(a)
					return ("PowerShell(%s)"):format((string.gsub(a.command or "", "\n.*", " …")))
				end,
				execute = function(a, t)
					local J = ctx:service("jobs")
					if J then
						return bash_job(J, a, t, ps_command)
					end
					return bash_direct(a, t, ps_command)
				end,
			})
		end
		if cfg.powershell ~= "replace" or not ps_cfg then
			tools.register(tools, ctx, "bash", {
				-- SPEC §5.7: the short description comes before the command
				param_order = { "description", "command", "workdir", "timeout_ms", "run_in_background" },
				side_effect = "external",
				idempotent = false,
				snippet = "Execute bash commands (ls, rg, fd, etc.)",
				guidelines = {
					"Use bash for file operations like ls, rg, fd.",
					"Use run_in_background for long-running commands (servers, watchers, long builds); you are notified when they finish.",
				},
				description = "Execute a bash command in the working directory. Returns stdout and stderr, truncated to "
					.. MAX_LINES
					.. " lines or 50KB (head and tail kept). Optional timeout_ms (default "
					.. cfg.bash_timeout_ms
					.. ", max "
					.. cfg.bash_max_timeout_ms
					.. "); a command still running then keeps running as a background job. "
					.. "run_in_background = true returns a job id at once (read output with job_output).",
				parameters = {
					type = "object",
					properties = {
						description = {
							type = "string",
							description = "What the command does, 5-10 words, verb first (e.g. 'Run the unit tests')",
						},
						command = { type = "string", description = "Shell command to execute" },
						workdir = {
							type = "string",
							description = "Run in this directory instead of the current one (does not change it)",
						},
						timeout_ms = { type = "integer", description = "Timeout in milliseconds (default 120000)" },
						run_in_background = {
							type = "boolean",
							description = "Start as a background job and return its id immediately",
						},
					},
					required = { "command" },
				},
				timeout_ms = 24 * 3600 * 1000, -- bash enforces its own timeout
				uses_shell_cwd = true, -- the snapshot / permission checks use the carried-over directory
				summary = function(a)
					local c = string.gsub(a.command or "", "\n.*", " …")
					return ("Bash(%s)"):format(c)
				end,
				execute = function(a, t)
					return bash_with_cwd(a, t, function(a2, t2)
						local J = ctx:service("jobs")
						if J then
							return bash_job(J, a2, t2)
						end
						return bash_direct(a2, t2)
					end)
				end,
				render = function(a, res, expanded)
					local out = (res.details and res.details.output)
						or (type(res.content) == "string" and res.content)
						or ""
					out = string.gsub(out, "%s+$", "")
					if out == "" then
						return ui.Line({ ui.Span("(no output)"):hl("MareDim") })
					end
					local body = ui.Paragraph(ui.Line({ ui.Span(out):hl("MareMuted") }))
					if expanded then
						return body
					end
					return ui.Clip(body, 5, false)
				end,
			})
		end

		tools.register(tools, ctx, "ls", {
			readonly = true,
			snippet = "List directory contents",
			description = "List a directory (dirs end with /). Includes dotfiles; up to "
				.. cfg.ls_limit
				.. " entries by default.",
			parameters = {
				type = "object",
				properties = {
					path = { type = "string", description = "Directory (default: cwd)" },
					limit = { type = "integer", description = "Maximum entries (default " .. cfg.ls_limit .. ")" },
				},
			},
			summary = function(a)
				return ("List(%s)"):format(short(a.path or "."))
			end,
			execute = function(a)
				local dir = abs(a.path or ".")
				local st = mare.fs.stat(dir)
				if not st then
					return { content = "Not found: " .. (a.path or "."), is_error = true }
				end
				if st.kind ~= "dir" then
					return { content = "Not a directory: " .. (a.path or "."), is_error = true }
				end
				local limit = a.limit or cfg.ls_limit
				local out, n = {}, 0
				for _, e in ipairs(mare.fs.list(dir)) do
					n = n + 1
					if n <= limit then
						out[#out + 1] = e.name .. (e.kind == "dir" and "/" or "")
					end
				end
				if n > limit then
					out[#out + 1] = ("[… %d more entr%s]"):format(n - limit, n - limit == 1 and "y" or "ies")
				end
				if n == 0 then
					out[1] = "(empty directory)"
				end
				return { content = table.concat(out, "\n"), details = { count = n } }
			end,
			render = function(_, res)
				local count = res.details and res.details.count or 0
				return ui.Line({
					ui.Span(("Listed %d entr%s"):format(count, count == 1 and "y" or "ies")):hl("MareMuted"),
				})
			end,
		})

		---------------------------------------------------------------------------
		-- user-defined command tools (SPEC §5.6): mare.tool.command { name, command = {...}, params }
		---------------------------------------------------------------------------
		function tools.command(self, caller, def)
			local props, required = {}, {}
			for pname, p in pairs(def.params or {}) do
				props[pname] = { type = p.type or "string", description = p.description }
				if p.required then
					required[#required + 1] = pname
				end
			end
			table.sort(required)
			local first = def.command[1]
			self.register(self, caller, def.name, {
				snippet = def.snippet or def.description,
				-- safe default: a command may have side effects unless it declares readonly = true
				readonly = def.readonly == true,
				side_effect = def.side_effect or (def.readonly == true and "read" or "external"),
				idempotent = def.idempotent,
				description = def.description,
				parameters = { type = "object", properties = props, required = mare.json.array(required) },
				timeout_ms = def.timeout_ms,
				summary = function(a)
					local parts = {}
					for _, pn in ipairs(required) do
						parts[#parts + 1] = tostring(a[pn])
					end
					return ("%s(%s)"):format(def.name, table.concat(parts, ", "))
				end,
				execute = function(a, t)
					local argv = {}
					for i, item in ipairs(def.command) do
						if i > 1 then
							local only = string.match(item, "^{([%w_]+)}$")
							if only then
								local v = a[only]
								if v == nil and def.params[only] then
									v = def.params[only].default
								end
								if v ~= nil then
									argv[#argv + 1] = tostring(v)
								end
							else
								argv[#argv + 1] = (
									string.gsub(item, "{([%w_]+)}", function(k)
										local v = a[k]
										if v == nil and def.params[k] then
											v = def.params[k].default
										end
										return v ~= nil and tostring(v) or ""
									end)
								)
							end
						end
					end
					local r = mare.proc.run({
						cmd = first,
						args = argv,
						stderr = "merge",
						cancel = t.cancel,
						env = tools.process_env(tools, ctx),
						timeout_ms = def.timeout_ms or cfg.bash_timeout_ms,
					})
					local out = clean_output(r.stdout or "")
					if out == "" then
						out = (r.code == 1) and "No results." or "(no output)"
					end
					return {
						content = out,
						is_error = r.code ~= 0 and r.code ~= 1,
						max_line_chars = cfg.max_line_chars,
						details = { output = out },
					}
				end,
				render = function(_, res, expanded)
					local text = string.gsub((res.details and res.details.output) or "", "%s+$", "")
					local n = select(2, string.gsub(text, "\n", "")) + (text ~= "" and 1 or 0)
					if not expanded then
						return ui.Line({ ui.Span(("%d line%s"):format(n, n == 1 and "" or "s")):hl("MareMuted") })
					end
					return ui.Paragraph(ui.Line({ ui.Span(text):hl("MareMuted") }))
				end,
			})
		end

		for _, def in ipairs(mare.config.tool_commands or {}) do
			local ok, err = pcall(tools.command, tools, ctx, def)
			if not ok then
				ctx:log("warn", "tool.command " .. tostring(def.name) .. ": " .. tostring(err))
			end
		end

		-- mare.tools.disable { ... }: hidden from requests and refused at execution
		local disabled = {}
		for _, n in ipairs(mare.config.tools_disabled or {}) do
			disabled[n] = true
		end
		function tools.disable(_, _, name)
			disabled[name] = true
		end
		function tools.enable(_, _, name)
			disabled[name] = nil
		end
		tools.is_disabled = function(_, _, name)
			return disabled[name] == true
		end

		ctx:provide("tools", tools)
	end,
}
