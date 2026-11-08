-- permissions: sandbox + approval presets (SPEC §5.9). A builtin Lua plugin — the Rust core has
-- no permission logic; this only uses public primitives: the kernel `policy` dispatch
-- (tool/before votes; the agent asks on `ask` and reports `tool/approval-result`), the sandbox
-- primitives (mare.proc.sandbox, session:set_sandbox_mode), ui.select / ui.confirm / ui.notify
-- and session records. Disable or replace it in init.lua; without it mare runs with full access.
--
-- Presets (names after Codex approval-presets, behaviour after dsh permission-presets):
--   read-only    READ   sandbox read-only; file writes ask first, commands that write are
--                       refused by the sandbox and the model may request more
--   auto         AUTO   sandbox workspace + temp dirs (+ network unless turned off); asks only
--                       when the model requests to leave the sandbox, or for unconfined tools
--   full-access  FULL   no sandbox, never asks
--   custom       CUSTOM shown when the session's sandbox matches no preset (not selectable)
--
-- Escalation (dsh bash-sandbox flow, Cursor CLI granularity): shell tools take
-- `sandbox_permissions` = "network" | "network:<host>" | "write:<path>" | "all" (or the dsh
-- levels "workspace-write" / "danger-full-access") plus a `justification`; only wider requests
-- ask; an approval applies to that one call. Never auto-retried.
--
-- Rules (Codex execpolicy): { argv = {"git","push"}, decision = "allow"|"prompt"|"forbidden",
--   scope = "network"|"write:<path>"|"all", cwd = "~/ghq/**", expires = "session"|"never",
--   deny_args = {"-c"}, justification = "..." } — matched per segment on the parsed command
--   (mare.text.shell_parse, SPEC §5.9 part five): plain words joined by && || ; | are split and
--   every segment must match an allow rule; $(), backticks, expansions, subshells, redirections
--   (except fixed sinks like /dev/null), eval and nested shells make a command not analyzable —
--   no allow rule applies, and a forbidden/prompt rule naming one of its words asks instead.
--   Unconfined tools can be allow-listed with { tool = "<name>", decision = "allow" }.

local RANK = { ["read-only"] = 1, auto = 2, ["full-access"] = 3 }
local LEVEL = { ["read-only"] = "read-only", auto = "workspace-write", ["full-access"] = "danger-full-access" }
local PRESETS = { "read-only", "auto", "full-access" }
local LABEL = { ["read-only"] = "READ", auto = "AUTO", ["full-access"] = "FULL", custom = "CUSTOM" }
local DESC = {
	["read-only"] = "read anywhere; writing files or going online needs your approval",
	auto = "write in this workspace and temp dirs; asks only when leaving the sandbox",
	["full-access"] = "no sandbox, never asks",
}
local SHELL_TOOLS = { bash = true, powershell = true }

return {
	name = "permissions",
	provide = { "permissions" },
	optional = { "session", "commands", "tools" },
	config = {
		preset = "auto",
		-- extra writable roots for `auto` (existing absolute directories; missing ones are skipped)
		writable = {},
		readable = {},
		-- `auto` network: true (open) | false | { default = "deny", allow = {...}, allow_local = false }
		network = true,
		rules = {},
		-- untrusted projects (SPEC §3.3) start with this preset, whatever `preset` says
		untrusted_preset = "read-only",
		-- consecutive approvals of the same kind before suggesting a wider preset (Cursor CLI)
		suggest_after = 3,
		-- persisted rules ("always allow"); default <state>/permissions.json
		rules_file = nil,
	},
	apply = function(ctx, cfg)
		local rules_file = cfg.rules_file or (mare.paths.state .. "/permissions.json")
		local state_path = mare.paths.state .. "/state.json"
		local child = mare.mode == "child"

		local P = {
			preset = "auto", -- current preset or "custom"
			applying = false, -- our own sandbox change in progress (not a custom change)
			session_cache = {}, -- key -> true (allow_session)
			session_rules = {}, -- rules with expires = "session"
			streak = { key = nil, n = 0 },
		}

		---------------------------------------------------------------------------
		-- small helpers
		---------------------------------------------------------------------------
		local function load_state()
			return mare.json.decode(mare.fs.read(state_path) or "") or {}
		end
		local function save_state(key, value)
			if child then
				return
			end
			local cur = load_state()
			cur[key] = value
			pcall(mare.fs.write, state_path, mare.json.encode(cur, { pretty = true }))
		end
		local function load_rules()
			local t = mare.json.decode(mare.fs.read(rules_file) or "") or {}
			return type(t.rules) == "table" and t.rules or {}
		end
		local saved_rules = load_rules()
		local function persist_rule(rule)
			saved_rules[#saved_rules + 1] = rule
			pcall(mare.fs.write, rules_file, mare.json.encode({ rules = saved_rules }, { pretty = true }))
		end
		local function all_rules()
			local out = {}
			for _, list in ipairs({ cfg.rules or {}, saved_rules, P.session_rules }) do
				for _, r in ipairs(list) do
					out[#out + 1] = r
				end
			end
			return out
		end
		local function record(kind, data)
			if ctx.session then
				pcall(ctx.session.record, ctx.session, "permission/" .. kind, data)
			end
		end
		local function existing_dirs(list)
			local out = {}
			for _, p in ipairs(list or {}) do
				local abs = mare.fs.resolve(p)
				local st = mare.fs.stat(abs)
				if st and st.kind == "dir" then
					out[#out + 1] = abs
				end
			end
			return out
		end
		local function copy(t)
			if type(t) ~= "table" then
				return t
			end
			local o = {}
			for k, v in pairs(t) do
				o[k] = type(v) == "table" and copy(v) or v
			end
			return o
		end

		---------------------------------------------------------------------------
		-- presets → sandbox specs
		---------------------------------------------------------------------------
		--- the sandbox spec of a preset (false = no sandbox)
		local function spec_for(preset)
			if preset == "full-access" then
				return false
			elseif preset == "read-only" then
				return { level = "read-only", readable = cfg.readable }
			end
			return {
				level = "workspace-write",
				writable = existing_dirs(cfg.writable),
				readable = cfg.readable,
				network = cfg.network,
			}
		end
		local function base_spec()
			return spec_for(P.preset == "custom" and "auto" or P.preset)
		end

		local function apply_sandbox(spec)
			P.applying = true
			local ok, err = pcall(function()
				if ctx.session and ctx.session.set_sandbox_mode then
					ctx.session:set_sandbox_mode(spec)
				else
					mare.proc.sandbox.set_current(spec)
				end
			end)
			P.applying = false
			return ok, err
		end

		local function emit()
			ctx:emit("permission/changed", { preset = P.preset, label = LABEL[P.preset] })
		end

		--- switch preset. opts: {source = "user"|"cli"|"rpc"|"resume"|"init", confirm = bool}
		local function set_preset(name, opts)
			opts = opts or {}
			if name == "yolo" then
				name = "full-access"
			end
			if not RANK[name] then
				return nil, "unknown preset: " .. tostring(name) .. " (read-only | auto | full-access)"
			end
			-- sub-agents inherit the parent's preset and may only be stricter
			local ceiling = child and mare.args and mare.args.permission_ceiling
			if ceiling and RANK[ceiling] and RANK[name] > RANK[ceiling] then
				return nil, ("a sub-agent can't widen permissions beyond %s"):format(ceiling)
			end
			-- first switch to full access: confirm once (interactive switches only)
			if name == "full-access" and opts.confirm and P.preset ~= "full-access" then
				local st = load_state()
				if not st.full_access_confirmed then
					if not mare.ui.connected() then
						return nil, "full access needs a confirmation the first time"
					end
					local ok = mare.ui.confirm(
						"Full access: commands run without a sandbox and nothing asks for approval. Continue?",
						false
					)
					if not ok then
						return nil, "cancelled"
					end
					save_state("full_access_confirmed", true)
				end
			end
			local ok, err = apply_sandbox(spec_for(name))
			if not ok then
				return nil, tostring(err)
			end
			local prev = P.preset
			P.preset = name
			P.session_cache = {}
			P.streak = { key = nil, n = 0 }
			if opts.source ~= "resume" then
				record("preset", { preset = name, from = prev, source = opts.source })
			end
			emit()
			return name
		end

		--- the preset a new session starts with
		local function initial_preset()
			local explicit = mare.args and mare.args.permission
			if explicit and RANK[explicit] then
				return explicit, "cli"
			end
			if not mare.trusted and RANK[cfg.untrusted_preset] then
				return cfg.untrusted_preset, "untrusted"
			end
			local o = rawget(mare.config, "permission")
			if o and RANK[o] then
				return o, "option"
			end
			return RANK[cfg.preset] and cfg.preset or "auto", "config"
		end

		---------------------------------------------------------------------------
		-- escalation requests
		---------------------------------------------------------------------------
		--- widen the current preset's sandbox by one requested scope.
		--- -> spec (false = unsandboxed) | nil, err ; wider = whether approval is needed
		local function widen(scope)
			local base = base_spec()
			if base == false then
				return false, nil, false -- already unrestricted
			end
			if scope == "all" or scope == "danger-full-access" then
				return false, nil, true
			end
			if scope == "workspace-write" then
				local e, err = mare.proc.sandbox.escalate(base.level, "workspace-write", "x")
				if not e then
					return nil, err
				end
				if not e.needs_approval then
					return base, nil, false
				end
				return spec_for("auto"), nil, true
			end
			local host = scope:match("^network:(.+)$")
			if scope == "network" or host then
				local s = copy(base)
				local open = s.network == true or (s.network == nil and s.level ~= "read-only")
				if open then
					return base, nil, false
				end
				if host and type(s.network) == "table" then
					s.network.allow = s.network.allow or {}
					table.insert(s.network.allow, host)
				elseif host then
					s.network = { default = "deny", allow = { host } }
				else
					s.network = true
				end
				return s, nil, true
			end
			local path = scope:match("^write:(.+)$")
			if path then
				local abs = mare.fs.resolve(path)
				local st = mare.fs.stat(abs)
				if st and st.kind ~= "dir" then
					abs = abs:match("^(.*)/[^/]*$") or abs
					st = mare.fs.stat(abs)
				end
				if not st then
					return nil, "write scope: " .. path .. " does not exist"
				end
				if base.level == "workspace-write" then
					local check = mare.proc.sandbox.check("write", abs .. "/.mare-probe")
					if check then
						return base, nil, false
					end
					local s = copy(base)
					s.writable = s.writable or {}
					table.insert(s.writable, abs)
					return s, nil, true
				end
				-- read-only: only the requested path becomes writable (not the workspace)
				return { level = "workspace-write", write = { abs }, network = base.network }, nil, true
			end
			return nil,
				"invalid sandbox_permissions: "
					.. tostring(scope)
					.. ' (use "network", "network:<host>", "write:<path>" or "all")'
		end

		---------------------------------------------------------------------------
		-- rules
		---------------------------------------------------------------------------
		local function glob_ok(pattern)
			if not pattern then
				return true
			end
			local p = mare.fs.resolve((pattern:gsub("/%*%*$", "")))
			return mare.cwd == p or string.sub(mare.cwd, 1, #p + 1) == p .. "/"
		end
		local function argv_match(rule, argv)
			if type(rule.argv) ~= "table" or #rule.argv == 0 or #argv < #rule.argv then
				return false
			end
			for i, w in ipairs(rule.argv) do
				if argv[i] ~= w then
					return false
				end
			end
			for _, d in ipairs(rule.deny_args or {}) do
				for j = #rule.argv + 1, #argv do
					local a = argv[j]
					if a == d or string.sub(a, 1, #d + 1) == d .. "=" or (#d == 2 and string.sub(a, 1, 2) == d) then
						return false
					end
				end
			end
			return glob_ok(rule.cwd)
		end
		--- the first argv rule matching one segment's argv
		local function rule_for(argv)
			for _, r in ipairs(all_rules()) do
				if r.argv and argv_match(r, argv) then
					return r
				end
			end
		end
		--- tool-level rule (unconfined tools allow-listed by name)
		local function tool_rule(call)
			for _, r in ipairs(all_rules()) do
				if r.tool and r.tool == call.name then
					return r
				end
			end
		end
		--- Evaluate shell rules on the parsed command. Returns
		--- { parsed, segs = {{argv, op, rule}}, decision = "forbidden"|"prompt"|"allow"|nil,
		---   rule = the deciding rule, unmatched = n }
		local function shell_verdict(call, command)
			local shell = call.name == "powershell" and "powershell" or "bash"
			local parsed = mare.text.shell_parse(command, { shell = shell })
			local v = { parsed = parsed, segs = {}, unmatched = 0 }
			if not parsed.analyzable then
				-- allow rules never apply; a forbidden/prompt rule whose command word appears
				-- anywhere in the text still asks (unanalyzable syntax must not dodge it)
				local words = mare.text.shell_split(command) or {}
				local seen = {}
				for _, w in ipairs(words) do
					seen[w] = true
				end
				for _, r in ipairs(all_rules()) do
					if r.argv and r.argv[1] and seen[r.argv[1]] and r.decision ~= "allow" then
						v.decision, v.rule = "prompt", r
						break
					end
				end
				return v
			end
			local all_allow, scope_ok, scope = true, true, nil
			for i, seg in ipairs(parsed.segments) do
				local r = rule_for(seg.argv)
				v.segs[i] = { argv = seg.argv, op = seg.op, rule = r }
				if r and r.decision == "forbidden" then
					v.decision, v.rule = "forbidden", r
					return v
				end
				if r and r.decision == "prompt" and v.decision ~= "prompt" then
					v.decision, v.rule = "prompt", r
				end
				if not (r and r.decision == "allow") then
					all_allow = false
					v.unmatched = v.unmatched + 1
				else
					-- one sandbox applies to the whole command: widen only when every segment's
					-- rule names the same scope (allow never widens beyond what rules state)
					if i == 1 then
						scope = r.scope
					elseif r.scope ~= scope then
						scope_ok = false
					end
				end
			end
			if v.decision == nil and all_allow then
				v.decision = "allow"
				v.rule = { decision = "allow", scope = scope_ok and scope or nil }
			end
			return v
		end
		--- "✓ git status && ✗ cargo test" — segments for the approval dialog
		local function segments_text(v)
			if not v or not v.parsed then
				return nil
			end
			if not v.parsed.analyzable then
				return "not analyzable: " .. tostring(v.parsed.reason)
			end
			if #v.segs < 2 and v.unmatched == #v.segs then
				return nil
			end
			local parts = {}
			for _, sg in ipairs(v.segs) do
				local mark = (sg.rule and sg.rule.decision == "allow") and "✓" or "✗"
				parts[#parts + 1] = (sg.op and (sg.op .. " ") or "") .. mark .. " " .. table.concat(sg.argv, " ")
			end
			return "segments: " .. table.concat(parts, " ")
		end

		--- "git push" — the command prefix used for session approvals and new rules
		local function prefix_of(argv)
			if not argv or #argv == 0 then
				return nil
			end
			local out = { argv[1] }
			if argv[2] and not argv[2]:match("^%-") then
				out[2] = argv[2]
			end
			return out
		end

		---------------------------------------------------------------------------
		-- the policy vote (tool/before)
		---------------------------------------------------------------------------
		local function label_of(call, argv)
			if SHELL_TOOLS[call.name] and call.arguments and call.arguments.command then
				return tostring(call.arguments.command)
			end
			local a = call.arguments or {}
			return call.name .. (a.path and (" " .. tostring(a.path)) or "")
		end
		local function source_tag()
			if child then
				return "[" .. tostring(mare.args and mare.args.agent_label or "sub-agent") .. "] "
			end
			return ""
		end

		local function vote(call, info)
			local args = type(call.arguments) == "table" and call.arguments or {}
			local sv, argv
			if SHELL_TOOLS[call.name] and type(args.command) == "string" then
				sv = shell_verdict(call, args.command)
				-- the segment a new rule would cover: the only segment, or the only unmatched one
				if sv.parsed.analyzable then
					for _, sg in ipairs(sv.segs) do
						if #sv.segs == 1 or not (sg.rule and sg.rule.decision == "allow") then
							argv = argv == nil and sg.argv or false
						end
					end
					argv = argv or nil
				end
			end
			local rule = sv and (sv.decision and sv.rule) or tool_rule(call)
			if rule and sv and sv.decision ~= rule.decision then
				rule = nil
			end
			if rule and rule.decision == "forbidden" then
				record("request", { tool = call.name, command = args.command, result = "forbidden" })
				return {
					decision = "deny",
					reason = "forbidden by a permission rule"
						.. (rule.justification and (": " .. rule.justification) or ""),
				}
			end
			local preset = P.preset
			if preset == "full-access" then
				return { decision = "allow", sandbox = false }
			end

			-- escalation request (sandbox_permissions + justification travel together)
			local scope, why = args.sandbox_permissions, args.justification
			local sandbox, needs = nil, false
			if scope ~= nil or why ~= nil then
				if type(scope) ~= "string" or scope == "" then
					return {
						decision = "deny",
						reason = "justification is only valid together with sandbox_permissions",
					}
				end
				if type(why) ~= "string" or not why:match("%S") then
					return { decision = "deny", reason = "sandbox_permissions requires a justification" }
				end
				local s, err, wider = widen(scope)
				if s == nil then
					return { decision = "deny", reason = err }
				end
				sandbox, needs = s, wider
			end

			local prefix = prefix_of(argv)
			-- session approvals key on every segment's prefix (an analyzable sequence is approved as
			-- that sequence of commands; an unanalyzable one only as its exact text)
			local key_cmd
			if sv and sv.parsed.analyzable then
				local ps = {}
				for _, sg in ipairs(sv.segs) do
					ps[#ps + 1] = table.concat(prefix_of(sg.argv) or {}, " ")
				end
				key_cmd = table.concat(ps, " ; ")
			elseif sv then
				key_cmd = "=" .. tostring(args.command)
			else
				key_cmd = prefix and table.concat(prefix, " ") or ""
			end
			local key = call.name .. "|" .. key_cmd .. "|" .. tostring(scope or "")
			local function ask(reason)
				local text = ("%s%s · %s%s · cwd %s%s"):format(
					source_tag(),
					label_of(call, argv),
					scope and ("requests " .. scope) or (info.unconfined and "unconfined tool" or "write"),
					why and (" · because: " .. why) or "",
					mare.cwd,
					reason and (" · " .. reason) or ""
				)
				local st = segments_text(sv)
				if st then
					text = text .. " · " .. st
				end
				if scope and scope:match("%.git") then
					text = text
						.. " · careful: write access to .git allows changing hooks that run outside the sandbox"
				end
				local amendment
				if info.unconfined then
					amendment = { tool = call.name, decision = "allow", description = "always allow " .. call.name }
				elseif prefix then
					amendment = {
						argv = prefix,
						decision = "allow",
						scope = scope,
						cwd = mare.cwd,
						expires = "never",
						description = ("always allow `%s`%s"):format(
							table.concat(prefix, " "),
							scope and (" (" .. scope .. ")") or ""
						),
					}
				end
				record("request", { tool = call.name, command = args.command, scope = scope, justification = why })
				return { decision = "ask", reason = text, sandbox = sandbox, amendment = amendment, key = key }
			end

			-- rule allow / prompt
			if rule and rule.decision == "allow" then
				if rule.scope then
					local s = widen(rule.scope)
					if s ~= nil then
						sandbox = s
					end
				end
				return { decision = "allow", sandbox = sandbox }
			end
			if P.session_cache[key] then
				return { decision = "allow", sandbox = sandbox }
			end
			if rule and rule.decision == "prompt" then
				return ask("a rule asks before this command")
			end
			if info.unconfined then
				return ask("not confined by the local sandbox")
			end
			if needs then
				return ask()
			end
			if preset == "read-only" and info.side_effect == "write" then
				-- the approved write runs with the workspace writable, this call only
				sandbox = sandbox or spec_for("auto")
				return ask()
			end
			return { decision = "allow", sandbox = sandbox }
		end

		-- the agent stores the last vote per call so the result handler knows the cache key
		local pending = setmetatable({}, { __mode = "k" })
		ctx:on("tool/before", function(call, info)
			local v = vote(call, info or {})
			if v.key then
				pending[call] = v
			end
			return v
		end)

		ctx:on("tool/approval-result", function(ev)
			local call, d = ev.call, ev.decision
			local v = call and pending[call]
			record("result", {
				tool = call and call.name,
				command = call and call.arguments and call.arguments.command,
				decision = d,
				source = ev.source,
			})
			if not (d == "allow" or d == "allow_session" or d == "allow_amend") then
				P.streak = { key = nil, n = 0 }
				return
			end
			if v and (d == "allow_session" or d == "allow_amend") then
				P.session_cache[v.key] = true
			end
			if d == "allow_amend" and type(ev.amendment) == "table" then
				local rule = copy(ev.amendment)
				rule.description = nil
				if rule.expires == "session" then
					P.session_rules[#P.session_rules + 1] = rule
				else
					persist_rule(rule)
				end
			end
			-- consecutive approvals of the same kind: offer a wider preset (Cursor CLI)
			local kind = (call and call.arguments and call.arguments.sandbox_permissions) or (call and call.name)
			if P.streak.key == kind then
				P.streak.n = P.streak.n + 1
			else
				P.streak = { key = kind, n = 1 }
			end
			if P.streak.n >= cfg.suggest_after and P.preset ~= "full-access" and mare.ui.connected() then
				P.streak.n = 0
				mare.ui.notify(
					("You approved %d similar requests — /permission switches to a wider preset"):format(
						cfg.suggest_after
					),
					"info"
				)
			end
		end)

		---------------------------------------------------------------------------
		-- hints after a denial: targeted only with reliable evidence
		---------------------------------------------------------------------------
		ctx:on("tool/after", function(res, call)
			if type(res) ~= "table" or P.preset == "full-access" then
				return res
			end
			local evidence = res.sandbox_denials or (res.details and res.details.sandbox_denials)
			local text = type(res.content) == "string" and res.content or nil
			if not text then
				return res
			end
			local hint
			if type(evidence) == "table" and #evidence > 0 then
				local d = evidence[1]
				local scope
				if d.host or d.sandbox_denied == "network" then
					scope = d.host and ("network:" .. d.host) or "network"
				elseif d.path then
					local dir = tostring(d.path):match("^(.*)/[^/]*$") or d.path
					scope = "write:" .. dir
				end
				if scope then
					hint = ("[sandbox: %s denied under %s mode. To run it with more access, call the tool again with sandbox_permissions = %q and a justification. It may have partly run — check the actual state first.]"):format(
						d.host or d.path or "access",
						LEVEL[P.preset] or "custom",
						scope
					)
				end
			elseif
				res.is_error
				and (text:find("Permission denied", 1, true) or text:find("Operation not permitted", 1, true))
			then
				hint = "[this may be related to the sandbox ("
					.. (LEVEL[P.preset] or "custom")
					.. " mode); the cause is uncertain]"
			end
			if hint then
				res.content = text .. "\n" .. hint
			end
			return res
		end)

		---------------------------------------------------------------------------
		-- tool parameters for escalation requests (shell tools)
		---------------------------------------------------------------------------
		local function augment()
			if not ctx.tools then
				return
			end
			for name in pairs(SHELL_TOOLS) do
				local def = ctx.tools:get(name)
				if def and type(def.parameters) == "table" then
					local props = def.parameters.properties or {}
					def.parameters.properties = props
					props.sandbox_permissions = props.sandbox_permissions
						or {
							type = "string",
							description = 'Only when the command needs more than the sandbox allows: "network", "network:<host>", "write:<path>" or "all". Asks the user; requires justification.',
						}
					props.justification = props.justification
						or { type = "string", description = "One sentence: why the extra access is needed." }
				end
			end
		end
		augment()
		ctx:on("kernel/reloaded", augment)

		---------------------------------------------------------------------------
		-- custom detection, session lifecycle
		---------------------------------------------------------------------------
		ctx:on("sandbox/changed", function(ev)
			if P.applying then
				return
			end
			local pol = ev and ev.policy
			local level = pol and pol.level or "danger-full-access"
			if P.preset ~= "custom" and LEVEL[P.preset] ~= level then
				P.preset = "custom"
				emit()
			end
		end)

		local function restore_from_session()
			if not ctx.session then
				return false
			end
			local recs = ctx.session:records("permission/preset") or {}
			local last = recs[#recs]
			if last and RANK[last.preset] then
				set_preset(last.preset, { source = "resume" })
				return true
			end
			return false
		end
		local function start()
			if restore_from_session() then
				return
			end
			local name, src = initial_preset()
			local ok, err = set_preset(name, { source = src })
			if not ok then
				ctx:log("warn", "permissions: " .. tostring(err))
				set_preset("read-only", { source = "fallback" })
			end
		end
		-- the sandbox policy is process-wide: put back what was there when this plugin goes away
		-- (disable / reload / host shutdown)
		local before = mare.proc.sandbox.current()
		ctx:on_dispose(function()
			pcall(mare.proc.sandbox.set_current, before or false)
		end)
		start()
		ctx:on("session/loaded", function()
			restore_from_session()
		end)
		ctx:on("session/new", function()
			local name, src = initial_preset()
			set_preset(name, { source = src })
		end)
		ctx:on("option/changed", function(ev)
			if ev.name == "permission" and ev.value then
				local ok, err = set_preset(ev.value, { source = "option" })
				if not ok then
					ctx:log("warn", "permission: " .. tostring(err))
				end
			end
		end)

		-- first launch: one line about the current preset and /permission
		ctx:on("app/ready", function()
			if not mare.ui.connected() or child then
				return
			end
			if not load_state().permissions_intro_shown then
				save_state("permissions_intro_shown", true)
				mare.ui.notify(
					("Permissions: %s (%s) — /permission to change"):format(
						LABEL[P.preset],
						DESC[P.preset] or "custom"
					),
					"info"
				)
			end
		end)

		---------------------------------------------------------------------------
		-- commands
		---------------------------------------------------------------------------
		local function show_log()
			local lines = {}
			local recs = {}
			if ctx.session then
				for _, kind in ipairs({ "permission/preset", "permission/request", "permission/result" }) do
					for _, r in ipairs(ctx.session:records(kind) or {}) do
						recs[#recs + 1] = { kind = kind, data = r }
					end
				end
			end
			for _, r in ipairs(recs) do
				local d = r.data
				if r.kind == "permission/preset" then
					lines[#lines + 1] = ui.Line({ ui.Span("preset → " .. tostring(d.preset)):hl("MareAccent") })
				elseif r.kind == "permission/request" then
					lines[#lines + 1] = ui.Line({
						ui.Span("request "):hl("MareDim"),
						ui.Span(tostring(d.command or d.tool)),
						ui.Span(d.scope and ("  " .. d.scope) or ""):hl("MareMuted"),
						ui.Span(d.result and ("  " .. d.result) or ""):hl("MareWarning"),
					})
				else
					lines[#lines + 1] = ui.Line({
						ui.Span("result  "):hl("MareDim"),
						ui.Span(tostring(d.command or d.tool)),
						ui.Span("  " .. tostring(d.decision)):hl(d.decision == "deny" and "MareError" or "MareSuccess"),
					})
				end
			end
			if #lines == 0 then
				lines[1] = ui.Line({ ui.Span("No permission requests in this session"):hl("MareDim") })
			end
			mare.ui.overlay("Permission log", ui.Lines(lines))
		end

		if ctx.commands then
			ctx.commands:register("permission", {
				description = "Permission preset (read-only / auto / full-access) · /permission log",
				args = "[read-only|auto|full-access|log]",
				run = function(args)
					args = args and args:match("^%s*(.-)%s*$") or ""
					if args == "log" then
						return show_log()
					end
					if args ~= "" then
						local ok, err = set_preset(args, { source = "user", confirm = true })
						if not ok then
							mare.ui.notify("permission: " .. tostring(err), "warning")
						end
						return
					end
					local items, sel = {}, 1
					for i, name in ipairs(PRESETS) do
						if name == P.preset then
							sel = i
						end
						items[i] = {
							label = ("%s  %s"):format(LABEL[name], name),
							detail = DESC[name] .. (name == P.preset and "  (current)" or ""),
						}
					end
					local title = P.preset == "custom" and "Permissions — current: custom (not a preset)"
						or "Permissions"
					local i = mare.ui.select({ title = title, items = items, selected = sel })
					if i then
						local ok, err = set_preset(PRESETS[i], { source = "user", confirm = true })
						if not ok and err ~= "cancelled" then
							mare.ui.notify("permission: " .. tostring(err), "warning")
						end
					end
				end,
			})
			ctx.commands:register("yolo", {
				description = "Switch to full access (no sandbox, no approvals) — /permission full-access",
				run = function()
					local ok, err = set_preset("full-access", { source = "user", confirm = true })
					if not ok and err ~= "cancelled" then
						mare.ui.notify("permission: " .. tostring(err), "warning")
					end
				end,
			})
		end

		---------------------------------------------------------------------------
		-- service
		---------------------------------------------------------------------------
		ctx:provide("permissions", {
			--- preset() -> "read-only" | "auto" | "full-access" | "custom"
			preset = function()
				return P.preset
			end,
			--- set(name, {confirm?}) -> name | nil, err
			set = function(_, _, name, opts)
				return set_preset(name, { source = "api", confirm = opts and opts.confirm })
			end,
			presets = function()
				return copy(PRESETS)
			end,
			rules = function()
				return all_rules()
			end,
			--- check(call, info) -> the vote this plugin would cast (for UIs / tests)
			check = function(_, _, call, info)
				return vote(call, info or {})
			end,
		})
	end,
}
