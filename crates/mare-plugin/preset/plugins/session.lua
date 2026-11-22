-- session: session tree persisted as JSONL (every entry has id + parent). Resume, fork, clone,
-- tree navigation. Entries:
--   {type="session", version=mare.store.format_version, id, cwd, created, parent_session?}                 header (first line)
--   {type="message", id, parent, message}
--   {type="compaction", id, parent, summary, first_kept, tokens_before, tokens_after?, method?,
--    range?={from, to}, preserved?={user messages kept verbatim}, remote?={provider, model, items}}
--      method = "local" (windowed summary) | "remote" (provider /responses/compact, SPEC §5.5.1)
--   {type="name", name}   {type="leaf", target}   {type="model", model, effort, at}
--   {type="branch_summary", id, parent, from_id, summary, files}         abandoned-branch summary (pi)
--   {type="custom", kind="agent/queue", data={steer, follow}}          queued inputs (dsh inbox)
--   {type="prune", targets={[entry id]=content}, method?, tokens_before?, tokens_after?}
--      method = "prune" (old tool outputs → head + tail, dsh tool-result pruner) | "offload"
--      (images → attachment files, dsh image-offload); originals stay in the log
--   {type="custom", kind, data}                                     plugin records (session:record)
--   {type="state", state="running"|"closed"}   written when a writer opens / cleanly closes the
--      file: a resume that finds no "closed" after the last "running" follows a crash (SPEC §3.6
--      part four; pi counts only real crashes, never a clean shutdown — no pid check, pids recycle)

return {
	name = "session",
	-- in the minimal plugin set (`plugins.preset = "minimal"`, SPEC §5.8.2)
	tags = { "minimal" },
	-- `task` gives ctx:spawn, `bus` the mare events, `policy` the session decision points, `kernel`
	-- the reload generation a carried session is stamped with (startup.lua); llm and compact are
	-- followed (D.follow), commands below
	inject = { "agent", "task", "bus", "policy", "kernel", "host_internal" },
	provide = { "session" },
	config_schema = {
		branch_summary = {
			type = "boolean",
			default = true,
			desc = "Summarize the branch left behind when switching branches.",
		},
		transcript_poll_ms = {
			type = "integer",
			default = 500,
			desc = "Live refresh of an open sub-session transcript.",
		},
		-- resuming a session recorded in another directory (Codex resume_cwd / cwd_prompt.rs):
		-- "ask" (TUI; headless uses the current one), "current", "session". "session" moves the
		-- shell there (bash commands run in it); file tools keep the launch directory
		resume_cwd = {
			type = "enum",
			choices = { "ask", "current", "session" },
			default = "ask",
			desc = "Directory used when resuming a session recorded in another one.",
		},
		-- /resume rows (the look is data, session/picker_rows.lua): "comfortable" (Codex and Claude
		-- Code: the title, then a dim row of time · short id · directory · branch), "dense" (one
		-- row, Codex's dense view) or "cards" (Kimi's three rows with the last input); Ctrl+L in
		-- the picker steps through them. A look is rows of segment names — `picker_looks = { mine =
		-- { { "title", "mark" }, { "time", "dir", sep = " · " } } }` — from title, time, time_col,
		-- mark, id, dir, branch, messages, labels, input, or your own: `picker_segments = { name =
		-- function(row, info) return text, highlight end }` (row: the session index row; info:
		-- {current, open = peer name?, crashed, short = short id}). `picker_split`: the list's
		-- share of a wide picker next to its preview, `{ ratio = 0.5, min = 76 }` by default.
		picker_style = {
			type = "string",
			default = "comfortable",
			desc = "Default /resume look: a built-in one or a name from `picker_looks`.",
		},
		picker_looks = { type = "map", desc = "Looks to add or replace, by name." },
		picker_segments = { type = "map", desc = "Custom picker segments by name." },
		picker_split = { type = "map", desc = "The list's share of a wide picker next to its preview." },
	},
	apply = function(ctx, cfg)
		local S = {
			file = nil, -- store handle (created lazily on first message)
			path = nil,
			id = nil,
			entries = {}, -- tree id -> entry
			known_ids = {}, -- all entry ids (including non-tree records)
			list = {}, -- append order
			operations = {}, -- stable request_id -> committed generic operation receipt
			leaf = nil,
			name = nil,
			name_revision = 0,
			ids = setmetatable({}, { __mode = "k" }), -- message table -> entry id
		}
		local disabled = mare.args and mare.args.no_session or mare.mode == "child"
		local dir = mare.store.dir(mare.cwd)

		local session = {}
		local function warn_unsupported(paths)
			local new_warnings = mare.store.index_warn_unsupported(paths or {})
			if #new_warnings > 0 then
				ui.notify(
					"Skipped sessions with an unsupported version (use /delete <path> to delete):\n"
						.. table.concat(new_warnings, "\n"),
					"warning"
				)
			end
		end
		-- structural submodules (plugins/lua/session/), loaded here in dependency order
		local D = {
			ctx = ctx,
			cfg = cfg,
			S = S,
			disabled = disabled,
			-- A recorded child has one host-owned writer. Its session plugin stays
			-- ephemeral, but may read that writer's committed prefix for snapshots.
			recorded_path = mare.mode == "child"
					and not (mare.args and mare.args.no_session)
					and mare.args
					and mare.args.recorded_session_path
				or nil,
			dir = dir,
			session = session,
			warn_unsupported = warn_unsupported,
		}
		-- optional services read on each call (SPEC 3.2, ck2-interface §14.4)
		D.follow = {
			llm = require("mare_lib").follow(ctx, "llm"),
			compact = require("mare_lib").follow(ctx, "compact"),
			subagent = require("mare_lib").follow(ctx, "subagent"),
			changes = require("mare_lib").follow(ctx, "changes"),
		}
		-- session/loaded, then the recovery of a pending initial handoff (session.transitions sets
		-- D.after_loaded): after every listener of the event returned, as its emitter (it was the
		-- event's last listener, priority -100, before the tree)
		function D.emit_loaded(payload)
			ctx.bus:emit("session/loaded", payload)
			if D.after_loaded then
				D.after_loaded()
			end
		end
		function D.check_expected_epoch(expected_epoch, target_sid)
			if expected_epoch == nil then
				return
			end
			local lib = require("mare_lib")
			if type(expected_epoch) ~= "string" or expected_epoch == "" then
				lib.fail("invalid_arguments", "expected_epoch must be a non-empty string")
			end
			local cur_epoch = ctx.kernel and ctx.kernel:session_epoch() or nil
			if (target_sid ~= nil and target_sid ~= S.id) or cur_epoch ~= expected_epoch then
				lib.fail("stale_session", "the session changed since expected_epoch was obtained")
			end
		end
		-- A resumed session may live under a different cwd's directory.
		D.child_dir = function()
			local recorded_path = type(D.recorded_path) == "string" and tostring(D.recorded_path) or nil
			if recorded_path then
				-- Keep descendants in the standard session/agents/run layout so the
				-- existing index and search discovery find every generation.
				local root = recorded_path:match("^(.*)[/\\]agents[/\\][^/\\]+[/\\][^/\\]+$")
				if root then
					return root
				end
			end
			local path = S.path or recorded_path or S.planned
			return path and path:match("^(.*)[/\\][^/\\]+$") or dir
		end
		-- Track and freeze active zero-copy baseline slices right before S.list is cleared or replaced.
		D._baseline_cuts = {}
		D.freeze_baseline_cuts = function()
			for cut in pairs(D._baseline_cuts) do
				if not cut.frozen then
					local frozen = {}
					local src = cut.list
					for i = 1, cut.count do
						frozen[i] = src[i]
					end
					cut.frozen = frozen
				end
			end
		end
		D.store = require("session.store")(D)
		D.operations = require("session.operations")(D)
		D.history = require("session.history")(D)
		require("session.queries")(D)
		require("session.children")(D)
		require("session.compaction")(D)
		D.fork = require("session.fork")(D)
		D.fork_snapshot = require("session.fork_snapshot")(D)
		require("session.recorder")(D)
		require("session.tool_state")(D)
		D.lifecycle = require("session.lifecycle")(D)
		D.transitions = require("session.transitions")(D)
		D.snapshots = require("session.snapshots")(D)
		D.pickers = require("session.pickers")(D)
		D.rewind = require("session.rewind")(D)
		D.metadata = require("session.metadata")(D)
		require("session.startup")(D)
		-- ctx:service can expose this implementation directly, without a service proxy.
		-- Refuse its mutating methods before they change in-memory state or policy.
		local poison_reason = mare.task.session_error
		local diagnostic = {
			switching = true,
			info = true,
			available = true,
			entries = true,
			path_to = true,
			leaf = true,
			entry_id = true,
			id_of = true,
			records = true,
			release_operation = true, -- lifecycle cleanup must wake duplicates even after publication poisoning
			list = true,
			get = true,
			list_items = true,
			list_records = true,
			children = true,
			file_changes = true,
			short_id = true,
			live_snapshot = true,
			baseline_cut = true,
			hold = true,
		}
		local spi_raise = {
			persist_message = true,
			record_tool_state = true,
			record_request = true,
			record_request_end = true,
			record_request_aborted = true,
			create = true,
			load = true,
			fork = true,
			snapshot = true,
			close = true,
			rewind = true,
			add_record = true,
			update = true,
			label_item = true,
			archive = true,
			unarchive = true,
			delete = true,
		}
		for name, method in pairs(session) do
			if type(method) == "function" and not diagnostic[name] then
				session[name] = function(...)
					local failure = poison_reason()
					if failure then
						if spi_raise[name] then
							require("mare_lib").fail("persist_failed", failure)
						end
						return nil, failure
					end
					return method(...)
				end
			end
		end

		-- the open session in this process's peer registry entry (`plugins.session`): another
		-- process's /resume can tell it is open here (SPEC §5.11)
		if mare.peers then
			local function publish()
				mare.peers.publish("session", { id = S.id, name = S.name })
			end
			for _, ev in ipairs({
				"session/started",
				"session/changed",
				"session/new",
				"session/loaded",
				"session/named",
			}) do
				ctx:on(ev, publish)
			end
			ctx:effect(function()
				return function()
					mare.peers.publish("session", nil)
				end
			end, "session peers publication")
		end

		-- registered while the optional `commands` service is up (a child fiber on the cordis tree)
		ctx:inject({ "commands" }, function(sub)
			-- its registrations and listeners belong to this follower (undone with `commands`),
			-- not to the session plugin: D with the follower's ctx
			require("session.commands")(setmetatable({ ctx = sub }, { __index = D }))
		end)
		-- a mare.Service (SPEC 3.2, CK-3)
		require("mare_lib").service(ctx, "session", session)
		D.lifecycle.reset()
	end,
}
