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

local function copy_table(t)
	local out = {}
	for k, v in pairs(t) do
		out[k] = v
	end
	return out
end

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
		-- sandbox dimensions you accept as unenforced when this platform's backend can't provide
		-- them (SPEC §5.9: otherwise such calls are refused with SANDBOX_INSUFFICIENT), e.g.
		-- { "network" }; names: fs_read, fs_write, net_block, net_proxy, unix_socket, network.
		-- nil (default): {} everywhere except Windows' default tier (no `mare sandbox setup`),
		-- where it is { "network" } — after dsh: run, mark PARTIAL, file writes stay strict.
		-- An explicit {} always means strict refusal.
		accept_partial = nil,
		-- Unix sockets reachable while the network is restricted (local daemons stay blocked
		-- otherwise; the sudo askpass socket is always allowed)
		unix_sockets = {},
		-- dangerous commands (SPEC §5.9 part 5.5; Codex command_safety, ported into core): a hit
		-- asks even in full-access, and headless (nobody to answer) denies it. Built-in rules:
		-- "forced_rm" (rm -f / --force or find -delete anywhere in the script, through wrappers;
		-- an unparsable script is word-scanned, failing closed),
		-- "windows_force_delete" (Remove-Item -Force, del /f, rd /s /q). `disable` turns
		-- built-ins off by name; `rules` adds argv prefixes, e.g. { "git", "push", "--force" }.
		-- Only an `allow` rule matching the exact command passes one without asking — never the
		-- session's approval cache.
		dangerous = { enabled = true, disable = {}, rules = {} },
		rules = {},
		-- untrusted projects (SPEC §3.3) start with this preset, whatever `preset` says
		untrusted_preset = "read-only",
		-- consecutive approvals of the same kind before suggesting a wider preset (Cursor CLI)
		suggest_after = 3,
		-- persisted rules ("always allow"); default <state>/permissions.json
		rules_file = nil,
		-- extra presets (SPEC §1 "能增补"): name → { like = "read-only"|"auto"|"full-access"
		--   (approval behaviour), level?, label?, desc?, writable?, readable?, network? }
		-- an entry named like a built-in overrides its label / description / sandbox fields
		presets = {},
		-- command parsing (SPEC §5.9 part five): extra fixed redirect targets that keep a command
		-- analyzable, and command words that make it not analyzable
		parse = { safe_sinks = {}, deny_commands = {} },
	},
	apply = function(ctx, cfg)
		local rules_file = cfg.rules_file or (mare.paths.state .. "/permissions.json")
		local child = mare.mode == "child"
		local lib = require("mare_lib") -- helpers shared by the built-ins

		-- preset tables: built-ins < `presets` option
		local LEVEL_RANK = { ["read-only"] = 1, ["workspace-write"] = 2, ["danger-full-access"] = 3 }
		local RANK, LEVEL, LABEL, DESC, PRESETS, LIKE, EXTRA =
			copy_table(RANK), copy_table(LEVEL), copy_table(LABEL), copy_table(DESC), copy_table(PRESETS), {}, {}
		for _, name in ipairs(PRESETS) do
			LIKE[name] = name
		end
		for name, def in pairs(cfg.presets or {}) do
			local like = RANK[def.like or ""] and def.like or (RANK[name] and name or "auto")
			if not RANK[name] then
				PRESETS[#PRESETS + 1] = name
			end
			LIKE[name] = like
			LEVEL[name] = def.level or LEVEL[name] or LEVEL[like]
			RANK[name] = LEVEL_RANK[LEVEL[name]] or RANK[like]
			LABEL[name] = def.label or LABEL[name] or string.upper(name)
			DESC[name] = def.desc or DESC[name] or ("like " .. like)
			EXTRA[name] = def
		end

		local P = {
			preset = "auto", -- current preset or "custom"
			applying = false, -- our own sandbox change in progress (not a custom change)
			session_cache = {}, -- key -> true (allow_session)
			-- approved escalation increments by kind (SPEC §5.9 part one); the turn store resets at
			-- agent/end
			approved = { session = {}, turn = {} },
			session_rules = {}, -- rules with expires = "session"
			streak = { key = nil, n = 0 },
		}

		---------------------------------------------------------------------------
		-- small helpers
		---------------------------------------------------------------------------
		-- state.json through mare.state (locked, atomic; a corrupt file is never overwritten);
		-- writes go through lib.save_state (never from a child, failures logged)
		-- rules file (the shared "always allow" table): locked read-merge-write and change
		-- detection live in permissions.rules_file (SPEC §5.9 part six)
		local shared = require("permissions.rules_file")(rules_file)
		local function persist_rule(rule)
			local ok, err = shared.add(rule)
			if not ok then
				ctx:log("warn", "permissions: could not save the rule: " .. tostring(err))
			end
		end
		-- rule sources contributed by other plugins (service `add_rules`, removed on dispose)
		local plugin_rules = {}
		local function all_rules()
			local out = {}
			local lists = { cfg.rules or {}, shared.list(), P.session_rules }
			for _, src in ipairs(plugin_rules) do
				lists[#lists + 1] = src
			end
			for _, list in ipairs(lists) do
				for _, r in ipairs(list) do
					out[#out + 1] = r
				end
			end
			return out
		end
		-- coroutines judging a sub-agent's call for the host (rule_verdict): nothing is logged
		local quiet = setmetatable({}, { __mode = "k" })
		local function record(kind, data)
			if ctx.session and not quiet[coroutine.running()] then
				pcall(ctx.session.record, ctx.session, "permission/" .. kind, data)
			end
		end
		-- missing roots are skipped with a one-time notice (permissions.writable_roots)
		local roots = require("permissions.writable_roots")
		local function existing_dirs(list)
			return roots.existing(ctx, list)
		end
		local copy = lib.copy_deep

		---------------------------------------------------------------------------
		-- presets → sandbox specs
		---------------------------------------------------------------------------
		-- Windows default tier (SPEC §2.2): the backend can't control the network at all; unless the
		-- user configured accept_partial (an explicit {} included), accept that and say so (PARTIAL)
		-- capabilities come from probing (child processes, started in the background at launch);
		-- they're looked up lazily so loading this plugin never waits for the probe — on most
		-- hosts "partial" is decided without them (no accept_partial, not the Windows default tier)
		local CAPS
		local function caps()
			CAPS = CAPS or mare.proc.sandbox.capabilities()
			return CAPS
		end
		local function has_cap(name)
			for _, c in ipairs(caps().caps or {}) do
				if c == name then
					return true
				end
			end
			return false
		end
		local function no_net_control()
			return caps().mechanism ~= "none" and not has_cap("net_block") and not has_cap("net_proxy")
		end
		local function win_default()
			if cfg.accept_partial ~= nil then
				return false
			end
			-- cheap checks first: only the Windows tier (or a simulated capability set in tests)
			if not (mare.os == "windows" or (mare.env("MARE_SANDBOX_CAPS") or "") ~= "") then
				return false
			end
			return no_net_control()
		end
		local function accepted()
			return cfg.accept_partial or (win_default() and { "network" }) or {}
		end
		local function accepts_network()
			for _, n in ipairs(accepted()) do
				if n == "network" or n == "net_block" or n == "net_proxy" then
					return true
				end
			end
			return false
		end

		--- options every sandbox spec carries (capability acceptance, listed sockets)
		local function with_common(spec)
			if type(spec) == "table" then
				spec.accept_partial = spec.accept_partial or accepted()
				spec.unix_sockets = spec.unix_sockets or cfg.unix_sockets
			end
			return spec
		end

		--- the sandbox spec of a preset (false = no sandbox)
		local function spec_for(preset)
			local def = EXTRA[preset] or {}
			local level = LEVEL[preset] or "workspace-write"
			if level == "danger-full-access" then
				return false
			elseif level == "read-only" then
				return with_common({ level = "read-only", readable = def.readable or cfg.readable })
			end
			local network = def.network
			if network == nil then
				network = cfg.network
			end
			return with_common({
				level = "workspace-write",
				writable = existing_dirs(def.writable or cfg.writable),
				readable = def.readable or cfg.readable,
				network = network,
			})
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

		--- PARTIAL: the current sandbox restricts the network but the backend can't, and that was
		--- accepted (Windows default tier) — say so instead of claiming the restriction
		local function is_partial()
			if not (accepts_network() and no_net_control()) then
				return false
			end
			local cur = mare.proc.sandbox.current()
			return cur ~= nil and cur.network ~= true
		end
		local function emit()
			local partial = is_partial()
			ctx:emit("permission/changed", {
				preset = P.preset,
				label = partial and "PARTIAL" or LABEL[P.preset],
				partial = partial or nil,
			})
		end

		--- switch preset. opts: {source = "user"|"cli"|"rpc"|"resume"|"init", confirm = bool}
		local function set_preset(name, opts)
			opts = opts or {}
			if name == "yolo" then
				name = "full-access"
			end
			if not RANK[name] then
				return nil, "unknown preset: " .. tostring(name) .. " (" .. table.concat(PRESETS, " | ") .. ")"
			end
			-- sub-agents inherit the parent's preset and may only be stricter
			local ceiling = child and mare.args and mare.args.permission_ceiling
			if ceiling and RANK[ceiling] and RANK[name] > RANK[ceiling] then
				return nil, ("a sub-agent can't widen permissions beyond %s"):format(ceiling)
			end
			-- first switch to full access: confirm once (interactive switches only)
			if LIKE[name] == "full-access" and opts.confirm and LIKE[P.preset] ~= "full-access" then
				local st = mare.state.read() or {}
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
					lib.save_state(ctx, "full_access_confirmed", true)
				end
			end
			local ok, err = apply_sandbox(spec_for(name))
			if not ok then
				return nil, tostring(err)
			end
			local prev = P.preset
			P.preset = name
			P.session_cache = {}
			P.approved = { session = {}, turn = {} }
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
		---------------------------------------------------------------------------
		-- per-dimension increments (SPEC §5.9 part one; Codex AdditionalPermissionProfile):
		-- inc = { all = true } | { network = true | { host, ... }, write = { abs dir, ... } }
		-- An escalation adds only what it names to the base policy; the network opens only when
		-- an increment says so explicitly.
		---------------------------------------------------------------------------
		local S = mare.proc.sandbox
		local function inc_empty(inc)
			return not inc or (not inc.all and inc.network == nil and not (inc.write and #inc.write > 0))
		end
		local function hosts_cover(hosts, h)
			if type(hosts) ~= "table" or #hosts == 0 then
				return false
			end
			return S.check("network", h, { level = "read-only", network = { allow = hosts, allow_local = true } })
				== true
		end
		--- one approved store per kind accumulates as a union
		local function inc_union(a, b)
			if inc_empty(a) then
				return b and copy(b) or {}
			end
			if inc_empty(b) then
				return copy(a)
			end
			if a.all or b.all then
				return { all = true }
			end
			local out = { write = {} }
			if a.network == true or b.network == true then
				out.network = true
			elseif a.network or b.network then
				out.network = {}
				for _, x in ipairs({ a.network or {}, b.network or {} }) do
					for _, h in ipairs(x) do
						table.insert(out.network, h)
					end
				end
			end
			for _, x in ipairs({ a.write or {}, b.write or {} }) do
				for _, w in ipairs(x) do
					table.insert(out.write, w)
				end
			end
			return out
		end
		--- the part of `req` not already inside `store` (nil when fully covered)
		local function inc_remainder(req, store)
			store = store or {}
			if req.all then
				return not store.all and { all = true } or nil
			end
			if store.all then
				return nil
			end
			local out = { write = {} }
			if req.network == true and store.network ~= true then
				out.network = true
			elseif type(req.network) == "table" and store.network ~= true then
				local miss = {}
				for _, h in ipairs(req.network) do
					if not hosts_cover(store.network, h) then
						miss[#miss + 1] = h
					end
				end
				if #miss > 0 then
					out.network = miss
				end
			end
			for _, w in ipairs(req.write or {}) do
				if not S.within(w, store.write or {}) then
					table.insert(out.write, w)
				end
			end
			return not inc_empty(out) and out or nil
		end
		--- an approval narrows the request, never widens it (Codex session/mod.rs): network only
		--- if both allow it, paths only inside the request; anything unapproved is dropped
		local function inc_narrow(req, appr)
			if type(appr) ~= "table" then
				return req
			end
			if req.all then
				return appr.all and req or inc_narrow({ network = true, write = { mare.cwd } }, appr)
			end
			local out = { write = {} }
			if appr.all then
				return copy(req)
			end
			if req.network == true then
				out.network = appr.network
			elseif type(req.network) == "table" then
				if appr.network == true then
					out.network = req.network
				elseif type(appr.network) == "table" then
					local keep = {}
					for _, h in ipairs(req.network) do
						if hosts_cover(appr.network, h) then
							keep[#keep + 1] = h
						end
					end
					out.network = #keep > 0 and keep or nil
				end
			end
			for _, w in ipairs(req.write or {}) do
				if S.within(w, appr.write or {}) then
					table.insert(out.write, w)
				end
			end
			return out
		end
		--- does the base policy already allow everything `inc` asks for?
		local function base_covers(base, inc)
			if base == false then
				return true
			end
			if inc.all then
				return false
			end
			if inc.network == true and base.network ~= true then
				return false
			end
			if type(inc.network) == "table" and base.network ~= true then
				for _, h in ipairs(inc.network) do
					if S.check("network", h, base) ~= true then
						return false
					end
				end
			end
			for _, w in ipairs(inc.write or {}) do
				if S.check("write", w .. "/.mare-probe", base) ~= true then
					return false
				end
			end
			return true
		end
		--- base + increment → the call's spec ("danger-full-access" spelled out for `all`)
		local function apply_inc(base, inc)
			if inc.all then
				return "danger-full-access"
			end
			local s = copy(base)
			if s.network == nil then
				s.network = false -- spelled out: a missing network is restricted
			end
			if inc.write and #inc.write > 0 then
				if s.level == "read-only" then
					-- only the requested paths become writable (not the workspace)
					s.level = "workspace-write"
					s.writable = nil
					s.write = copy(inc.write)
				else
					s.writable = s.writable or {}
					for _, w in ipairs(inc.write) do
						table.insert(s.writable, w)
					end
				end
			end
			if inc.network == true then
				s.network = true
			elseif type(inc.network) == "table" and s.network ~= true then
				if type(s.network) == "table" then
					s.network.allow = s.network.allow or {}
					for _, h in ipairs(inc.network) do
						table.insert(s.network.allow, h)
					end
				else
					s.network = { default = "deny", allow = copy(inc.network) }
				end
			end
			return with_common(s)
		end
		--- `sandbox_permissions` → increment
		local function scope_inc(scope)
			if scope == "all" or scope == "danger-full-access" then
				return { all = true }
			elseif scope == "network" then
				return { network = true }
			elseif scope == "workspace-write" then
				return { write = { mare.cwd } }
			end
			local host = scope:match("^network:(.+)$")
			if host then
				return { network = { host } }
			end
			local path = scope:match("^write:(.+)$")
			if path then
				local abs = mare.fs.resolve(path)
				local st = mare.fs.stat(abs)
				-- a worktree/submodule `.git` is a pointer file: `write:.git` grants the gitdir it
				-- names (where git actually writes), not the workspace around it
				if st and st.kind ~= "dir" and abs:match("/%.git$") then
					local ptr = mare.fs.read(abs)
					local gd = ptr and ptr:match("^%s*gitdir:%s*(.-)%s*$")
					if gd and gd ~= "" then
						if not gd:match("^/") and not gd:match("^%a:[/\\]") then
							gd = (abs:match("^(.*)/[^/]*$") or ".") .. "/" .. gd
						end
						local gst = mare.fs.stat(gd)
						if gst and gst.kind == "dir" then
							return { write = { mare.fs.realpath(gd) or mare.fs.resolve(gd) } }
						end
					end
				end
				-- a file (existing, or one the command is about to create) is checked against its
				-- parent directory: the grant is that directory
				if not st or st.kind ~= "dir" then
					abs = abs:match("^(.*)/[^/]*$") or abs
					st = mare.fs.stat(abs)
					if st and st.kind ~= "dir" then
						st = nil
					end
				end
				if not st then
					return nil, "write scope: neither " .. path .. " nor its parent directory exists"
				end
				return { write = { abs } }
			end
			return nil,
				"invalid sandbox_permissions: "
					.. tostring(scope)
					.. ' (use "network", "network:<host>", "write:<path>" or "all")'
		end
		--- human text for an increment (dialogs)
		local function inc_text(inc)
			if inc.all then
				return "all (no sandbox)"
			end
			local parts = {}
			if inc.network == true then
				parts[#parts + 1] = "network"
			elseif type(inc.network) == "table" then
				parts[#parts + 1] = "network:" .. table.concat(inc.network, ",")
			end
			for _, w in ipairs(inc.write or {}) do
				parts[#parts + 1] = "write:" .. w
			end
			return table.concat(parts, " ")
		end
		--- the base policy with only file writes widened to the workspace (an approved write
		--- under read-only): network, reads and sockets stay as they were
		local function writes_widened(base)
			return apply_inc(base, { write = { mare.cwd } })
		end
		--- widen the current preset's sandbox by one requested scope.
		--- -> spec | nil, err ; wider = whether approval is needed ; inc = the increment
		local function widen(scope)
			local base = base_spec()
			if base == false then
				return nil, nil, false -- already unrestricted: no per-call override
			end
			local inc, err = scope_inc(scope)
			if not inc then
				return nil, err
			end
			if base_covers(base, inc) then
				return base, nil, false, inc
			end
			return apply_inc(base, inc), nil, true, inc
		end

		---------------------------------------------------------------------------
		-- rules
		---------------------------------------------------------------------------
		-- the directory the call runs in (bash: the carried-over shell directory, SPEC §8.1 part
		-- three); set by the tool/before listener for the call being judged
		local call_cwd
		local function glob_ok(pattern)
			if not pattern then
				return true
			end
			local here = call_cwd or mare.cwd
			local p = mare.fs.resolve((pattern:gsub("/%*%*$", "")))
			return here == p or string.sub(here, 1, #p + 1) == p .. "/"
		end
		-- argv[0] as rules see it (Codex execpolicy policy.rs:24-31, :137 and
		-- is_dangerous_command.rs executable_name_lookup_key): basename, no backslash escapes,
		-- case-folded where the file system is case-insensitive; known wrappers are peeled off so
		-- `/usr/bin/git push`, `env git push`, `sudo -u x git push`, `command git push`, `g\it push`
		-- and (macOS/Windows) `Git push` all match a `git push` rule
		local FOLD = mare.os == "macos" or mare.os == "windows"
		local function exe_key(w)
			w = tostring(w or ""):gsub("\\", "")
			w = w:match("([^/]+)$") or w
			if mare.os == "windows" then
				w = w:gsub("%.[eE][xX][eE]$", "")
			end
			return FOLD and w:lower() or w
		end
		-- wrappers and how many of their own operands to skip (flags taking a value)
		local WRAP_OPTS = {
			env = { ["-u"] = 1, ["--unset"] = 1, ["-C"] = 1, ["--chdir"] = 1, ["-S"] = 1, ["--split-string"] = 1 },
			sudo = {
				["-u"] = 1,
				["-g"] = 1,
				["-U"] = 1,
				["-C"] = 1,
				["-D"] = 1,
				["-h"] = 1,
				["-p"] = 1,
				["-r"] = 1,
				["-t"] = 1,
			},
			doas = { ["-u"] = 1, ["-C"] = 1 },
			nice = { ["-n"] = 1, ["--adjustment"] = 1 },
			timeout = { ["-s"] = 1, ["--signal"] = 1, ["-k"] = 1, ["--kill-after"] = 1 },
			xargs = { ["-I"] = 1, ["-L"] = 1, ["-n"] = 1, ["-P"] = 1, ["-s"] = 1, ["-d"] = 1, ["-E"] = 1, ["-a"] = 1 },
			command = {},
			exec = { ["-a"] = 1 },
			nohup = {},
			time = {},
			stdbuf = {},
			chronic = {},
		}
		local function norm_argv(argv)
			local i, n = 1, #argv
			for _ = 1, 8 do
				local w = exe_key(argv[i])
				local opts = WRAP_OPTS[w]
				if not opts or i >= n then
					break
				end
				i = i + 1
				while i <= n do
					local a = tostring(argv[i])
					if opts[a] then
						i = i + 2
					elseif a == "--" then
						i = i + 1
						break
					elseif a:match("^%-") or (w == "env" and a:match("^[%w_]+=")) then
						i = i + 1
					elseif w == "timeout" and a:match("^[%d%.]+[smhd]?$") then
						i = i + 1 -- the duration
						break
					else
						break
					end
				end
			end
			local out = {}
			for j = i, n do
				out[#out + 1] = argv[j]
			end
			if out[1] then
				out[1] = exe_key(out[1])
			end
			return out
		end
		local function argv_match(rule, argv)
			if type(rule.argv) ~= "table" or #rule.argv == 0 then
				return false
			end
			argv = norm_argv(argv)
			if #argv < #rule.argv then
				return false
			end
			for i, w in ipairs(rule.argv) do
				if argv[i] ~= (i == 1 and exe_key(w) or w) then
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
		-- several rules can match one command: the strictest wins, whatever their order or
		-- specificity — forbidden > prompt > allow (Kimi permissionPolicyService, SPEC §5.9)
		local SEVERITY = { forbidden = 3, prompt = 2, allow = 1 }
		local function strictest(pred)
			local best
			for _, r in ipairs(all_rules()) do
				if pred(r) and (not best or (SEVERITY[r.decision] or 0) > (SEVERITY[best.decision] or 0)) then
					best = r
				end
			end
			return best
		end
		local tighten_parse
		local function rule_for(argv)
			return strictest(function(r)
				return r.argv and argv_match(r, argv)
			end)
		end
		--- tool-level rule (unconfined tools allow-listed by name)
		local function tool_rule(call)
			return strictest(function(r)
				return r.tool and r.tool == call.name
			end)
		end
		--- permission/parse: listeners see a copy of the authoritative parse; only tightening
		--- survives (analyzable → not, a segment → unanalyzable, deny reasons, notes)
		function tighten_parse(parsed, command, tool, shell)
			if not ctx:has_listeners("permission/parse") then
				return parsed
			end
			local got =
				ctx:waterfall("permission/parse", copy(parsed), { command = command, tool = tool, shell = shell })
			if type(got) ~= "table" then
				return parsed
			end
			local out = copy(parsed)
			out.notes = {}
			if type(got.notes) == "table" then
				for _, n in ipairs(got.notes) do
					out.notes[#out.notes + 1] = tostring(n)
				end
			end
			if type(got.deny_reasons) == "table" and #got.deny_reasons > 0 then
				out.deny_reasons = {}
				for _, d in ipairs(got.deny_reasons) do
					out.deny_reasons[#out.deny_reasons + 1] = tostring(d)
				end
			end
			if parsed.analyzable and got.analyzable == false then
				out.analyzable = false
				out.reason = tostring(got.reason or "marked not analyzable by a plugin")
				out.segments = {}
				return out
			end
			if out.analyzable and type(got.segments) == "table" then
				for i, seg in ipairs(out.segments) do
					local g = got.segments[i]
					if type(g) == "table" then
						if g.unanalyzable == true then
							seg.unanalyzable = true
						end
						if g.note ~= nil then
							seg.note = tostring(g.note)
						end
					end
				end
			end
			return out
		end
		--- Evaluate shell rules on the parsed command. Returns
		--- { parsed, segs = {{argv, op, rule}}, decision = "forbidden"|"prompt"|"allow"|nil,
		---   rule = the deciding rule, unmatched = n }
		local function shell_verdict(call, command)
			local shell = call.name == "powershell" and "powershell" or "bash"
			local popt = cfg.parse or {}
			local parsed = mare.text.shell_parse(command, { shell = shell, safe_sinks = popt.safe_sinks })
			if parsed.analyzable and popt.deny_commands and #popt.deny_commands > 0 then
				local deny = {}
				for _, w in ipairs(popt.deny_commands) do
					deny[w] = true
				end
				for _, seg in ipairs(parsed.segments) do
					local w = seg.argv[1] and seg.argv[1]:match("[^/\\]+$")
					if w and deny[w] then
						parsed = {
							analyzable = false,
							reason = ("`%s` is configured as not analyzable"):format(w),
							segments = {},
						}
						break
					end
				end
			end
			-- the built-in parse is the only authority (SPEC §5.9; Codex fixes its parser, a complex
			-- parse switches auto-approval off). `permission/parse` listeners get a copy and may
			-- only tighten: mark the command or single segments not analyzable, add deny reasons,
			-- add notes for the dialog. A different parse (other argv, ops, more segments) or
			-- turning "not analyzable" into segments is ignored.
			parsed = tighten_parse(parsed, command, call.name, shell)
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
			if parsed.deny_reasons and #parsed.deny_reasons > 0 then
				v.decision = "forbidden"
				v.rule = { decision = "forbidden", justification = table.concat(parsed.deny_reasons, "; ") }
				return v
			end
			local all_allow, scope_ok, scope = true, true, nil
			for i, seg in ipairs(parsed.segments) do
				-- a segment a plugin marked not analyzable never matches an allow rule
				local r = rule_for(seg.argv)
				if seg.unanalyzable and r and r.decision == "allow" then
					r = nil
				end
				v.segs[i] = { argv = seg.argv, op = seg.op, rule = r, note = seg.note }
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
			local notes = (v.parsed.notes and #v.parsed.notes > 0)
					and ("  [" .. table.concat(v.parsed.notes, "; ") .. "]")
				or ""
			if not v.parsed.analyzable then
				return "not analyzable: " .. tostring(v.parsed.reason) .. notes
			end
			local has_note = false
			for _, sg in ipairs(v.segs) do
				has_note = has_note or sg.note ~= nil
			end
			if #v.segs < 2 and v.unmatched == #v.segs and not has_note then
				return notes ~= "" and notes or nil
			end
			local parts = {}
			for _, sg in ipairs(v.segs) do
				local mark = (sg.rule and sg.rule.decision == "allow") and "✓" or "✗"
				parts[#parts + 1] = (sg.op and (sg.op .. " ") or "")
					.. mark
					.. " "
					.. table.concat(sg.argv, " ")
					.. (sg.note and (" (" .. sg.note .. ")") or "")
			end
			return "segments: " .. table.concat(parts, " ") .. notes
		end

		--- "git push" — the command prefix offered for "always allow" rules (after normalizing the
		--- executable and peeling wrappers). nil when the command is too general to become a
		--- rule: interpreters and wrappers run anything, and a bare `git`/`npm`… covers every
		--- subcommand (Codex core/src/exec_policy.rs:53-100, :949 banned prefixes)
		local NEVER_RULE = {}
		for _, w in ipairs({
			"bash",
			"sh",
			"zsh",
			"fish",
			"dash",
			"ksh",
			"pwsh",
			"powershell",
			"cmd",
			"python",
			"python3",
			"python2",
			"node",
			"deno",
			"bun",
			"ruby",
			"perl",
			"php",
			"lua",
			"osascript",
			"env",
			"sudo",
			"doas",
			"su",
			"xargs",
			"eval",
			"exec",
			"command",
			"nohup",
			"timeout",
			"nice",
			"ssh",
			"docker",
			"kubectl",
			"npx",
			"uvx",
			"pipx",
		}) do
			NEVER_RULE[w] = true
		end
		local NEEDS_SUBCOMMAND = {}
		for _, w in ipairs({ "git", "npm", "pnpm", "yarn", "cargo", "go", "make", "uv", "pip", "pip3", "gh", "brew" }) do
			NEEDS_SUBCOMMAND[w] = true
		end
		local function prefix_of(argv)
			if not argv or #argv == 0 then
				return nil
			end
			argv = norm_argv(argv)
			if not argv[1] or NEVER_RULE[argv[1]] then
				return nil
			end
			local out = { argv[1] }
			if argv[2] and not tostring(argv[2]):match("^%-") then
				out[2] = argv[2]
			elseif NEEDS_SUBCOMMAND[argv[1]] then
				return nil -- `git -c x status`: no safe prefix
			end
			return out
		end
		-- flags that change what an allowed prefix does (run code, change config or directory):
		-- a saved rule refuses them by default (`deny_args`, SPEC §5.9)
		local DEFAULT_DENY_ARGS =
			{ "-c", "-C", "-e", "--exec", "--eval", "--config", "--config-env", "--upload-pack", "--receive-pack" }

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

		--- the dangerous-command rule a shell command hits (built-in or added), or nil
		local function dangerous_match(call, command)
			local d = cfg.dangerous or {}
			if d.enabled == false then
				return nil
			end
			local name, cmds =
				mare.text.dangerous(command, { shell = call.name == "powershell" and "powershell" or "bash" })
			local off = {}
			for _, n in ipairs(d.disable or {}) do
				off[n] = true
			end
			if name and not off[name] then
				return name
			end
			for _, rule in ipairs(d.rules or {}) do
				local want = type(rule) == "table" and (rule.argv or rule) or nil
				if type(want) == "table" and #want > 0 then
					for _, argv in ipairs(cmds or {}) do
						local hit = #argv >= #want
						for i, w in ipairs(want) do
							hit = hit and argv[i] == w
						end
						if hit then
							return type(rule.name) == "string" and rule.name or table.concat(want, " ")
						end
					end
				end
			end
		end
		--- every segment is matched by an `allow` rule naming exactly that command (the whole argv)
		local function exact_allow(sv)
			if not (sv and sv.parsed and sv.parsed.analyzable and #sv.segs > 0) then
				return false
			end
			for _, sg in ipairs(sv.segs) do
				local r = sg.rule
				if not (r and r.decision == "allow" and type(r.argv) == "table" and #r.argv == #sg.argv) then
					return false
				end
			end
			return true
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
			-- dangerous commands: after forbidden rules (deny wins), before the preset — full-access still asks
			local danger = SHELL_TOOLS[call.name]
				and type(args.command) == "string"
				and dangerous_match(call, args.command)
			if danger and not exact_allow(sv) then
				record("request", { tool = call.name, command = args.command, result = "dangerous", rule = danger })
				local reason = ("%s%s · dangerous command (%s) — asks in every preset"):format(
					source_tag(),
					label_of(call, argv),
					danger
				)
				local st = segments_text(sv)
				return { decision = "ask", reason = st and (reason .. " · " .. st) or reason }
			end
			-- `like` decides only the approval behaviour; the sandbox is always the preset's own
			-- effective policy (the session's current one) — never switched off by a vote
			local preset = LIKE[P.preset] or P.preset
			-- every automatic allow (full-access, a matching rule, this session's approvals) goes
			-- into /permission log with its basis (SPEC §5.9 part 5.5)
			local function auto_allow(basis, sandbox, extra)
				local d = { tool = call.name, command = args.command, basis = basis }
				for k, v in pairs(extra or {}) do
					d[k] = v
				end
				record("auto", d)
				return { decision = "allow", sandbox = sandbox, basis = basis }
			end
			if preset == "full-access" then
				return auto_allow("full-access")
			end

			-- escalation request (sandbox_permissions + justification travel together)
			local scope, why = args.sandbox_permissions, args.justification
			local sandbox, needs, request = nil, false, nil
			local reused_scope = nil -- a request fully inside an approved scope (logged below)
			if scope ~= nil or why ~= nil then
				local function refuse(reason)
					record("result", {
						tool = call.name,
						command = args.command,
						scope = scope,
						decision = "deny",
						source = "policy",
						reason = reason,
					})
					return { decision = "deny", reason = reason }
				end
				if type(scope) ~= "string" or scope == "" then
					return refuse("justification is only valid together with sandbox_permissions")
				end
				if type(why) ~= "string" or not why:match("%S") then
					return refuse("sandbox_permissions requires a justification")
				end
				local s, err, wider, inc = widen(scope)
				if s == nil and err then
					return refuse(err)
				end
				sandbox, needs = s, wider
				if wider and inc then
					-- inside an already approved scope (this turn / this session): no question;
					-- otherwise only the part outside it is asked about
					request = inc_remainder(inc, inc_union(P.approved.session, P.approved.turn))
					needs = request ~= nil
					if not needs then
						reused_scope = scope
					end
				end
			end

			local prefix = prefix_of(argv)
			-- "this session" approvals key on the full command (every segment's whole argv), the
			-- directory and the requested scope (Codex runtimes/shell.rs:94-137): approving
			-- `git push` doesn't approve `git push --force`, nor the same command elsewhere. Other
			-- tools key on their exact arguments: one approved edit never approves all edits (that
			-- is the separate "always allow" option below)
			local key_cmd
			if sv and sv.parsed.analyzable then
				local ps = {}
				for _, sg in ipairs(sv.segs) do
					ps[#ps + 1] = table.concat(norm_argv(sg.argv), "\0")
				end
				key_cmd = table.concat(ps, " ; ")
			elseif sv then
				key_cmd = "=" .. tostring(args.command)
			else
				key_cmd = "=" .. mare.json.encode(args)
			end
			local key = call.name
				.. "|"
				.. tostring(call_cwd or mare.cwd)
				.. "|"
				.. key_cmd
				.. "|"
				.. tostring(scope or "")
			-- read-only promises "no network without asking"; where the backend can't block the
			-- network (Windows default tier, accepted as partial) approval has to keep that promise:
			-- every shell command asks (SPEC §3.6 part two.4 — a mare rule, no reference has it)
			local net_note = preset == "read-only"
				and SHELL_TOOLS[call.name]
				and is_partial()
				and "network is not controlled; this command may access the network"
			local function ask(reason)
				if net_note then
					reason = reason and (reason .. " · " .. net_note) or net_note
				end
				local text = ("%s%s · %s%s · cwd %s%s"):format(
					source_tag(),
					label_of(call, argv),
					request and ("requests " .. inc_text(request))
						or scope and ("requests " .. scope)
						or (info.unconfined and "unconfined tool" or "write"),
					why and (" · because: " .. why) or "",
					-- one display rule for directories (SPEC §6.5): `~` for home; the dialog
					-- title shortens the rest to its width
					mare.ui.display_path(mare.cwd),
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
				elseif not SHELL_TOOLS[call.name] then
					-- an explicit, separate choice — never implied by approving one edit
					amendment = {
						tool = call.name,
						decision = "allow",
						expires = "session",
						description = ("allow all %s calls this session"):format(call.name),
					}
				elseif prefix then
					amendment = {
						argv = prefix,
						deny_args = DEFAULT_DENY_ARGS,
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
				return {
					decision = "ask",
					reason = text,
					sandbox = sandbox,
					amendment = amendment,
					key = key,
					request = request,
				}
			end

			-- read-only: an approved write runs with the workspace writable, this call only; nothing
			-- else (network, reads) widens with it. Decided before the rule and session checks, so
			-- a repeat covered by "allow for this session" / a remembered rule runs the same way
			-- as the call that was approved (instead of hitting the read-only sandbox)
			if sandbox == nil and preset == "read-only" and info.side_effect == "write" then
				local base = base_spec()
				sandbox = base and writes_widened(base) or nil
			end

			-- rule allow / prompt
			if rule and rule.decision == "allow" then
				if rule.scope then
					local s = widen(rule.scope)
					if s ~= nil then
						sandbox = s
					end
				end
				local v = auto_allow("rule", sandbox, { rule = rule.description or rule.argv or rule.tool })
				-- decided by this agent's own session-only rules (they never reach other agents)
				for _, r in ipairs(P.session_rules) do
					v.own_rule = v.own_rule or r == rule
					for _, sg in ipairs(sv and sv.segs or {}) do
						v.own_rule = v.own_rule or sg.rule == r
					end
				end
				return v
			end
			if P.session_cache[key] then
				return auto_allow("session approval", sandbox)
			end
			if rule and rule.decision == "prompt" then
				return ask("a rule asks before this command")
			end
			if info.unconfined then
				return ask("not confined by the local sandbox")
			end
			if needs or net_note then
				return ask()
			end
			if preset == "read-only" and info.side_effect == "write" then
				return ask() -- with the workspace writable for this call (above)
			end
			if reused_scope then
				return auto_allow("approved scope", sandbox, { scope = reused_scope })
			end
			return { decision = "allow", sandbox = sandbox }
		end

		-- the agent stores the last vote per call so the result handler knows the cache key
		local pending = setmetatable({}, { __mode = "k" })
		ctx:on("tool/before", function(call, info)
			shared.refresh() -- rules another session or this session's parent saved since
			call_cwd = call.cwd
			local v = vote(call, info or {})
			call_cwd = nil
			-- other plugins (org policy…) vote on the verdict: a policy event, so they can only
			-- tighten it (allow → ask → deny); an error, timeout or invalid vote counts as deny
			-- (SPEC §3.2: security-relevant extension points never use waterfall/bail)
			local extra = ctx:policy("permission/verdict", { call = call, info = info, preset = P.preset, verdict = v })
			if extra.decision == "deny" then
				v = { decision = "deny", reason = extra.reason or extra.block, abort = extra.abort }
				record("result", {
					tool = call.name,
					command = call.arguments and call.arguments.command,
					decision = "deny",
					source = "permission/verdict",
					reason = v.reason,
				})
			elseif extra.decision == "ask" and v.decision == "allow" then
				v.decision = "ask"
				v.reason = extra.reason or v.reason or "a policy plugin asks before this call"
				v.key = v.key or (call.name .. "|=" .. tostring(call.arguments and call.arguments.command or ""))
			end
			if v.key then
				pending[call] = v
			end
			-- the kernel validates votes strictly (SPEC §3.2): only the vote fields go out
			return {
				decision = v.decision,
				reason = v.reason,
				abort = v.decision == "deny" and v.abort or nil,
				sandbox = v.decision ~= "deny" and v.sandbox or nil,
				amendment = v.decision ~= "deny" and v.amendment or nil,
			}
		end)

		-- approvals for "this turn" end with the turn
		ctx:on("agent/end", function()
			P.approved.turn = {}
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
			-- approved escalation scopes, per kind (Codex handlers/mod.rs): the approval is
			-- intersected with the request first; "allow" alone covers this call only
			-- `all` (unsandboxed) is never stored: it would turn one approved command into a
			-- full-access session; repeating that exact command is covered by the session key
			if v and v.request and not v.request.all then
				local granted = inc_narrow(v.request, ev.permissions)
				if d == "allow_session" or d == "allow_amend" then
					P.approved.session = inc_union(P.approved.session, granted)
				elseif ev.scope == "turn" then
					P.approved.turn = inc_union(P.approved.turn, granted)
				end
			end
			-- "always allow" (Codex `core/src/exec_policy.rs:437-484`): a remembered rule goes into
			-- the shared table, written by the top-level session — for a sub-agent's call too (its
			-- request reaches us with `call.origin`), never from a child VM — so the parent, the
			-- other sub-agents and later sessions all see it. A sub-agent's rule is the one it
			-- proposed, exactly as the parent's dialog showed it: the host hands that object over
			-- once, by the token of the answer (Codex `session/handlers.rs:381` persists the
			-- approved amendment as proposed); a rule arriving any other way is not saved. A
			-- session-scoped rule stays with the agent whose call it was, like "allow for this
			-- session" (SPEC §5.9 part six).
			if d == "allow_amend" and type(ev.amendment) == "table" then
				local rule = copy(ev.amendment)
				rule.description = nil
				local own = not (call and call.origin)
				if rule.expires == "session" then
					if own then
						P.session_rules[#P.session_rules + 1] = rule
					end
				elseif not child then
					if not own then
						rule = mare.agent and mare.agent.take_rule and mare.agent.take_rule(ev.rule_token) or nil
					end
					if rule then
						persist_rule(rule)
					end
				end
			end
			-- consecutive approvals of the same kind: offer a wider preset (Cursor CLI)
			local kind = (call and call.arguments and call.arguments.sandbox_permissions) or (call and call.name)
			if P.streak.key == kind then
				P.streak.n = P.streak.n + 1
			else
				P.streak = { key = kind, n = 1 }
			end
			if P.streak.n >= cfg.suggest_after and LIKE[P.preset] ~= "full-access" and mare.ui.connected() then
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
			if type(res) ~= "table" or LIKE[P.preset] == "full-access" then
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
					-- the parent directory, `/` or `\` separated (Windows paths)
					local dir = tostring(d.path):match("^(.*)[/\\][^/\\]*$") or d.path
					scope = "write:" .. dir
				end
				-- what was refused, by name: "write to /etc/x", "network access to example.com"
				local what = d.host and ("network access to " .. d.host)
					or d.path and (d.sandbox_denied == "read" and "read of " or "write to ") .. d.path
					or "access"
				if scope then
					hint = ("[sandbox: %s denied under %s mode. To run it with more access, call the tool again with sandbox_permissions = %q and a justification. It may have partly run — check the actual state first.]"):format(
						what,
						LEVEL[P.preset] or "custom",
						scope
					)
				end
			elseif
				res.is_error
				and (
					text:find("Permission denied", 1, true)
					or text:find("Operation not permitted", 1, true)
					-- Windows (cmd, native tools) when the output names no path
					or text:find("Access is denied", 1, true)
				)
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
							-- wording after dsh sandboxPermissionsDescription ("the narrowest wider mode
							-- for a one-shot retry of the exact command the sandbox just denied") and
							-- Codex's shell spec (default `use_default`; escalate only after a sandbox failure)
							description = "Leave unset: commands run in the sandbox. Set it only to retry the exact "
								.. "command the sandbox just denied, with the narrowest access that suffices: "
								.. '"network:<host>", "write:<path>", or "network"; "all" (no sandbox) only when '
								.. "nothing narrower works. Reading files and writing inside the workspace never need "
								.. "it. The retry asks the user for approval.",
						}
					props.justification = props.justification
						or {
							type = "string",
							description = "Only together with sandbox_permissions: one short question for the user, "
								.. 'e.g. "Allow downloading packages from pypi.org?". Omit otherwise.',
						}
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
		-- Restore this VM's previous sandbox policy when the plugin goes away (disable / reload /
		-- host shutdown); an inherited child ceiling still applies.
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

		-- first launch: one notice about the current preset and /permission; on the Windows
		-- default tier the network caveat joins it (one card, not a stack of first-run cards
		-- that pushes the conversation into the scrollback)
		ctx:on("app/ready", function()
			if not mare.ui.connected() or child then
				return
			end
			local st = mare.state.read() or {}
			local lines, level = {}, "info"
			if not st.permissions_intro_shown then
				lib.save_state(ctx, "permissions_intro_shown", true)
				lines[#lines + 1] = ("Permissions: %s (%s) — /permission to change"):format(
					LABEL[P.preset],
					DESC[P.preset] or "custom"
				)
			end
			if win_default() and not st.sandbox_setup_hint_shown then
				lib.save_state(ctx, "sandbox_setup_hint_shown", true)
				lines[#lines + 1] = "Network isn't sandboxed on this tier (PARTIAL): `mare sandbox setup`"
				level = "warning"
			end
			for _, msg in ipairs(roots.ready()) do
				mare.ui.notify(msg, "warning")
			end
			if #lines > 0 then
				mare.ui.notify(table.concat(lines, "\n"), level)
			end
		end)

		---------------------------------------------------------------------------
		-- commands
		---------------------------------------------------------------------------
		local function show_log()
			local lines = {}
			local recs = {}
			if ctx.session then
				for _, kind in ipairs({
					"permission/preset",
					"permission/request",
					"permission/result",
					"permission/auto",
				}) do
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
				elseif r.kind == "permission/auto" then
					lines[#lines + 1] = ui.Line({
						ui.Span("auto    "):hl("MareDim"),
						ui.Span(tostring(d.command or d.tool)),
						ui.Span("  allowed: " .. tostring(d.basis)):hl("MareSuccess"),
						ui.Span(d.scope and ("  " .. d.scope) or ""):hl("MareMuted"),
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
				lines[1] = ui.Line({ ui.Span("No permission decisions in this session"):hl("MareDim") })
			end
			mare.ui.overlay("Permission log", ui.Lines(lines))
		end

		if ctx.commands then
			ctx.commands:register("permission", {
				description = "Permission preset (read-only / auto / full-access) · /permission log · /permission caps",
				args = "[read-only|auto|full-access|log|caps]",
				run = function(args)
					args = args and args:match("^%s*(.-)%s*$") or ""
					if args == "log" then
						return show_log()
					end
					if args == "caps" then
						local caps = mare.proc.sandbox.capabilities(mare.cwd)
						-- Windows, workspace containing %TEMP%: say so (SPEC §3.6)
						local temp = caps.temp and ("\n" .. caps.temp) or ""
						return mare.ui.notify(
							"sandbox "
								.. tostring(caps.summary)
								.. "\n"
								.. tostring(caps.escalation_reads)
								.. temp
								.. "\nnetwork rules: "
								.. tostring(caps.network_scope),
							"info"
						)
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
					-- what this host's sandbox can actually enforce (probed; SPEC §5.9 part one)
					local caps = mare.proc.sandbox.capabilities()
					title = title .. "  ·  sandbox " .. tostring(caps.summary or caps.mechanism)
					if is_partial() then
						title = title .. "  ·  PARTIAL (network not controlled)"
					end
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
			--- describe(name) -> {label, desc, like, level} of a preset (built-in or added)
			describe = function(_, _, name)
				if not RANK[name] then
					return nil
				end
				return { label = LABEL[name], desc = DESC[name], like = LIKE[name], level = LEVEL[name] }
			end,
			--- add_rules(rules): a rule source owned by the calling plugin (dropped on its dispose)
			add_rules = function(_, caller, rules)
				local src = copy(rules or {})
				plugin_rules[#plugin_rules + 1] = src
				caller:on_dispose(function()
					for i, x in ipairs(plugin_rules) do
						if x == src then
							table.remove(plugin_rules, i)
							break
						end
					end
				end)
			end,
			rules = function()
				shared.refresh()
				return all_rules()
			end,
			--- check(call, info) -> the vote this plugin would cast (for UIs / tests)
			check = function(_, _, call, info)
				return vote(call, info or {})
			end,
			--- rule_verdict(call, info) -> {decision = "allow", sandbox} | {decision = "deny", reason}
			--- | nil: what the configured and remembered rules decide about a call (this agent's
			--- session-only rules aside); the host escalates a sub-agent sharing this configuration
			--- by it (SPEC §5.9 part six; Codex `exec_policy.rs:413-427`)
			rule_verdict = function(_, _, call, info)
				shared.refresh()
				local co = coroutine.running()
				quiet[co], call_cwd = true, call.cwd
				local v = vote(call, info or {})
				quiet[co], call_cwd = nil, nil
				if v.decision == "deny" then
					return { decision = "deny", reason = v.reason }
				elseif v.decision == "allow" and v.basis == "rule" and not v.own_rule then
					return { decision = "allow", sandbox = v.sandbox or base_spec() }
				end
			end,
		})
	end,
}
