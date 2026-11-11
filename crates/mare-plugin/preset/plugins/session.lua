-- session: session tree persisted as JSONL (every entry has id + parent). Resume, fork, clone,
-- tree navigation. Entries:
--   {type="session", version=2, id, cwd, created, parent_session?}                 header (first line)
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
	inject = { "agent" },
	optional = { "commands", "llm" },
	provide = { "session" },
	config = {
		branch_summary = true,
		transcript_poll_ms = 500, -- live refresh of an open sub-session transcript
		-- resuming a session recorded in another directory (Codex resume_cwd / cwd_prompt.rs):
		-- "ask" (TUI; headless uses the current one), "current", "session". "session" moves the
		-- shell there (bash commands run in it); file tools keep the launch directory
		resume_cwd = "ask",
		-- /resume rows (the look is data): "cards" (Kimi's card: title · time · mark / id · dir ·
		-- branch / › first input) or "compact" (one row); Ctrl+E in the picker switches. A card is
		-- rows of segment names — `picker_card = { { "title", "time", "mark" }, { "id", "dir" } }` —
		-- from title, time, mark, id, dir, branch, messages, labels, input, or your own:
		-- `picker_segments = { name = function(row, info) return text, highlight end }`
		-- (row: the session index row; info: {current, open = peer name?, crashed})
		picker_style = "cards",
		picker_card = nil,
		picker_segments = nil,
	},
	apply = function(ctx, cfg)
		local S = {
			file = nil, -- store handle (created lazily on first message)
			path = nil,
			id = nil,
			entries = {}, -- id -> entry
			list = {}, -- append order
			leaf = nil,
			name = nil,
			ids = setmetatable({}, { __mode = "k" }), -- message table -> entry id
		}
		local disabled = mare.args and mare.args.no_session or mare.mode == "child"
		local dir = mare.store.dir(mare.cwd)

		local session = {}
		-- structural submodules (plugins/lua/session/), loaded here in dependency order
		local D = { ctx = ctx, cfg = cfg, S = S, disabled = disabled, dir = dir, session = session }
		D.store = require("session.store")(D)
		D.history = require("session.history")(D)
		require("session.queries")(D)
		require("session.children")(D)
		require("session.compaction")(D)
		require("session.fork")(D)
		require("session.recorder")(D)
		D.lifecycle = require("session.lifecycle")(D)
		D.snapshots = require("session.snapshots")(D)
		D.pickers = require("session.pickers")(D)
		require("session.startup")(D)

		-- the open session in this process's peer registry entry (`plugins.session`): another
		-- process's /resume can tell it is open here (SPEC §5.11)
		if mare.peers then
			local function publish()
				mare.peers.publish("session", { id = S.id, name = S.name })
			end
			for _, ev in ipairs({ "session/start", "session/changed", "session/new", "session/loaded", "session/named" }) do
				ctx:on(ev, publish)
			end
			ctx:on_dispose(function()
				mare.peers.publish("session", nil)
			end)
		end

		if ctx.commands then
			D.rewind = require("session.rewind")(D)
			require("session.commands")(D)
		end
	end,
}
