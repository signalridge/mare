-- permissions: sandbox + approval presets (SPEC §5.9). A builtin Lua plugin. Rust validates and
-- enforces policy; permission preferences live here. This uses public primitives: the kernel `policy` dispatch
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

return {
	name = "permissions",
	-- in the minimal plugin set (`plugins.preset = "minimal"`, SPEC §5.8.2)
	tags = { "minimal" },
	provide = { "permissions" },
	optional = { "session", "commands", "tools" },
	config_types = { accept_partial = "table", rules_file = "string", network = { "boolean", "table" } },
	config = {
		preset = "auto",
		-- extra writable roots for `auto` (existing absolute directories; missing ones are skipped)
		writable = {},
		readable = {},
		-- Literal deny-read paths, empty by default. Unresolved paths require explicit partial
		-- acceptance and are not masked, even if created later during that policy's lifetime.
		deny_read = {},
		-- `auto` network: true (open) | false | { default = "deny", allow = {...}, allow_local = false }
		network = true,
		-- sandbox dimensions you accept as unenforced when this platform's backend can't provide
		-- them (SPEC §5.9: otherwise such calls are refused with SANDBOX_INSUFFICIENT), e.g.
		-- { "network" }; names: fs_read, fs_deny_read, fs_write, fs_protect, net_block, net_proxy, unix_socket, network.
		-- nil (default): implicitly accepts a missing fs_protect and reports PARTIAL; on Windows'
		-- default tier (no `mare sandbox setup`) also accepts its uncontrolled network as PARTIAL.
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
		--   (approval behaviour), level?, label?, desc?, writable?, readable?, deny_read?, network? }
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

		local P = {
			preset = "auto", -- current preset or "custom"
			applying = false, -- our own sandbox change in progress (not a custom change)
			sandbox_ready = false, -- request gate opens only after host policy matches the preset
			sandbox_error = nil,
			session_cache = {}, -- key -> true (allow_session)
			-- approved escalation increments by kind (SPEC §5.9 part one); the turn store resets at
			-- agent/end
			approved = { session = {}, turn = {} },
			session_rules = {}, -- rules with expires = "session"
			streak = { key = nil, n = 0 },
		}
		local D
		local policy_revision = 0
		local function bump_policy_revision()
			policy_revision = policy_revision + 1
		end

		---------------------------------------------------------------------------
		-- small helpers
		---------------------------------------------------------------------------
		-- state.json through mare.state (locked, atomic; a corrupt file is never overwritten);
		-- writes go through lib.save_state (never from a child, failures logged)
		-- rules file (the shared "always allow" table): locked read-merge-write and change
		-- detection live in permissions.rules_file (SPEC §5.9 part six)
		local shared = require("permissions.rules_file")(rules_file, bump_policy_revision)
		local function persist_rule(rule)
			bump_policy_revision()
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

		-- `mare doctor` / `/doctor`: configured writable directories that don't exist are skipped
		-- as sandbox roots; say so instead of staying silent
		ctx:on("doctor", function(checks)
			local all = {}
			local own = cfg.writable or {}
			table.move(own, 1, #own, 1, all)
			for _, preset in pairs(cfg.presets or {}) do
				local l = preset.writable or {}
				table.move(l, 1, #l, #all + 1, all)
			end
			local missing = roots.missing(all)
			if #missing > 0 then
				checks[#checks + 1] = {
					name = "sandbox writable",
					ok = false,
					warn = true,
					detail = "configured writable directories don't exist and are skipped (not writable in the sandbox): "
						.. table.concat(missing, ", "),
				}
			end
		end)

		-- structural submodules (plugins/lua/permissions/), loaded here in dependency order
		D = {
			ctx = ctx,
			cfg = cfg,
			lib = lib,
			child = child,
			P = P,
			copy = copy,
			shared = shared,
			persist_rule = persist_rule,
			bump_policy_revision = bump_policy_revision,
			policy_revision = function()
				return policy_revision
			end,
			plugin_rules = plugin_rules,
			all_rules = all_rules,
			quiet = quiet,
			record = record,
			roots = roots,
			existing_dirs = existing_dirs,
		}
		D.presets = require("permissions.presets")(D)
		D.escalation = require("permissions.escalation")(D)
		D.request = require("permissions.request")(D)
		D.argv = require("permissions.argv")(D)
		D.rules = require("permissions.rules")(D)
		D.vote = require("permissions.vote")(D)
		require("permissions.approvals")(D)
		require("permissions.lifecycle")(D)
		require("permissions.command")(D)
		require("permissions.prompt")(D)
	end,
}
