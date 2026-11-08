-- session: session tree persisted as JSONL (every entry has id + parent). Resume, fork, clone,
-- tree navigation. Entries:
--   {type="session", version=1, id, cwd, created}                 header (first line)
--   {type="message", id, parent, message}
--   {type="compaction", id, parent, summary, first_kept, tokens_before}
--   {type="name", name}   {type="leaf", target}   {type="model", model, effort}

return {
	name = "session",
	inject = { "agent" },
	optional = { "commands", "llm" },
	provide = { "session" },
	config = { branch_summary = true },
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

		local function new_id()
			return string.sub(mare.crypto.random_hex(4), 1, 8)
		end

		local function reset()
			S.file, S.path, S.entries, S.list, S.leaf, S.name = nil, nil, {}, {}, nil, nil
			S.labels = {}
			S.id = mare.crypto.uuid()
			S.ids = setmetatable({}, { __mode = "k" })
			ctx.agent:set_session_id(S.id)
		end

		local function ensure_file()
			if S.file or disabled then
				return
			end
			local stamp = mare.date("%Y-%m-%dT%H-%M-%S")
			S.path = ("%s/%s_%s.jsonl"):format(dir, stamp, string.sub(S.id, -8))
			S.file = mare.store.open(S.path)
			S.file:append({ type = "session", version = 2, id = S.id, cwd = mare.cwd, created = mare.task.now() })
			for _, e in ipairs(S.list) do
				S.file:append(e)
			end
		end

		local function add(entry, persist)
			if entry.id then
				S.entries[entry.id] = entry
			end
			table.insert(S.list, entry)
			if persist ~= false then
				ensure_file()
				if S.file then
					S.file:append(entry)
				end
			end
		end

		--- Path of entries from root to `leaf`.
		local function path_to(leaf)
			local out = {}
			local cur = leaf and S.entries[leaf]
			local guard = 0
			while cur and guard < 100000 do
				table.insert(out, 1, cur)
				cur = cur.parent and S.entries[cur.parent]
				guard = guard + 1
			end
			return out
		end

		--- Model context for a leaf: honours the latest compaction on the path.
		local function context_for(leaf)
			local path = path_to(leaf)
			local start, summary = 1, nil
			for i = #path, 1, -1 do
				if path[i].type == "compaction" then
					summary = path[i]
					-- keep from first_kept onward
					start = i + 1
					for j = 1, i do
						if path[j].id == summary.first_kept then
							start = j
							break
						end
					end
					break
				end
			end
			local msgs = {}
			if summary then
				msgs[#msgs + 1] = {
					role = "user",
					content = {
						{
							type = "text",
							text = "The conversation history before this point was compacted into the following summary:\n\n<summary>\n"
								.. summary.summary
								.. "\n</summary>",
						},
					},
					compaction = true,
					summary = summary.summary,
					details = summary.details,
				}
			end
			for i = start, #path do
				local e = path[i]
				if e.type == "message" then
					S.ids[e.message] = e.id
					msgs[#msgs + 1] = e.message
				end
			end
			return msgs
		end

		local function load_file(path)
			local entries = mare.store.read(path)
			reset()
			S.path = path
			for _, e in ipairs(entries) do
				if e.type == "session" then
					S.id = e.id or S.id
				elseif e.type == "label" then
					S.labels[e.target] = e.label ~= "" and e.label or nil
				elseif e.type == "name" then
					S.name = e.name
				elseif e.type == "leaf" then
					S.leaf = e.target
				elseif e.id then
					S.entries[e.id] = e
					S.leaf = e.id
				end
				table.insert(S.list, e)
			end
			S.file = mare.store.open(path)
			ctx.agent:set_session_id(S.id)
			local msgs = context_for(S.leaf)
			ctx.agent:set_messages(msgs)
			ctx:emit("session/changed", { id = S.id, path = path })
			ctx:emit("session/loaded", { messages = msgs, path = path, name = S.name })
			return msgs
		end

		local session = {}
		function session.info(_, _)
			return { id = S.id, path = S.path, name = S.name, leaf = S.leaf, count = #S.list }
		end
		function session.entries(_, _)
			return S.list
		end
		function session.path_to(_, _, leaf)
			return path_to(leaf or S.leaf)
		end
		function session.leaf(_, _)
			return S.leaf
		end
		function session.entry_id(_, _, msg)
			return S.ids[msg]
		end
		function session.load(_, _, path)
			return load_file(path)
		end
		function session.list(_, _, all)
			if all then
				local out = {}
				for _, d in ipairs(mare.fs.list(mare.store.root)) do
					if d.kind == "dir" then
						for _, s in ipairs(mare.store.list(mare.store.root .. "/" .. d.name)) do
							out[#out + 1] = s
						end
					end
				end
				table.sort(out, function(a, b)
					return a.mtime > b.mtime
				end)
				return out
			end
			return mare.store.list(dir)
		end
		function session.new(_, _)
			reset()
			ctx.agent:set_messages({})
			ctx:emit("session/changed", { id = S.id })
			ctx:emit("session/new", { id = S.id })
		end
		--- Move the leaf (tree navigation). Rebuilds the agent context.
		function session.set_leaf(_, _, id)
			S.leaf = id
			add({ type = "leaf", target = id })
			local msgs = context_for(id)
			ctx.agent:set_messages(msgs)
			ctx:emit("session/loaded", { messages = msgs, path = S.path, name = S.name, navigated = true })
		end
		--- Record a compaction; returns the new context.
		function session.append_compaction(_, _, summary, first_kept_msg, tokens_before, details)
			local id = new_id()
			add({
				type = "compaction",
				id = id,
				parent = S.leaf,
				summary = summary,
				details = details,
				first_kept = first_kept_msg and S.ids[first_kept_msg],
				tokens_before = tokens_before,
				timestamp = mare.task.now(),
			})
			S.leaf = id
			return context_for(id)
		end
		function session.set_name(_, _, name)
			S.name = name
			add({ type = "name", name = name })
			ctx:emit("session/named", { name = name })
		end
		--- Fork: new session containing the path up to (excluding) `before_id`.
		function session.fork(_, _, before_id, keep_all)
			local path = path_to(keep_all and S.leaf or (S.entries[before_id] and S.entries[before_id].parent))
			local old_name = S.name
			reset()
			for _, e in ipairs(path) do
				local c = table.copy(e)
				add(c, false)
				S.leaf = c.id
			end
			if old_name then
				S.name = old_name .. " (fork)"
				add({ type = "name", name = S.name }, false)
			end
			ensure_file()
			local msgs = context_for(S.leaf)
			ctx.agent:set_messages(msgs)
			ctx:emit("session/changed", { id = S.id })
			ctx:emit("session/loaded", { messages = msgs, path = S.path, name = S.name })
			return msgs
		end

		-- persist every agent message on the current branch
		ctx:on("agent/message", function(ev)
			local id = new_id()
			local e = { type = "message", id = id, parent = S.leaf, message = ev.message }
			S.ids[ev.message] = id
			add(e)
			S.leaf = id
		end)
		ctx:on("llm/model-changed", function(ev)
			if S.file and ev.model then
				add({ type = "model", model = ev.model.ref, effort = ev.effort })
			end
		end)

		ctx:provide("session", session)
		reset()

		local function resolve_resume(arg)
			if arg == "" then
				return nil
			end
			if mare.fs.exists(arg) then
				return mare.fs.resolve(arg)
			end
			for _, s in ipairs(session.list(session, ctx, true)) do
				if s.header and s.header.id and string.sub(s.header.id, 1, #arg) == arg then
					return s.path
				end
				if string.find(s.path, arg, 1, true) then
					return s.path
				end
			end
			return nil
		end

		local function pick_session(all)
			local list = session.list(session, ctx, all)
			if #list == 0 then
				ui.notify("No sessions found")
				return
			end
			local items = {}
			for i, s in ipairs(list) do
				local entries = nil
				local title = s.header and s.header.id and string.sub(s.header.id, 1, 8) or "?"
				-- first user message as the label (cheap scan)
				entries = mare.store.read(s.path)
				local name, first
				for _, e in ipairs(entries) do
					if e.type == "name" then
						name = e.name
					end
					if not first and e.type == "message" and e.message.role == "user" then
						for _, b in ipairs(e.message.content) do
							if b.type == "text" then
								first = b.text
								break
							end
						end
					end
				end
				local label = name or (first and string.gsub(first, "%s+", " ")) or "(empty)"
				items[i] = {
					label = mare.text.trunc_width(label, 70),
					detail = mare.date("%m-%d %H:%M", s.mtime) .. "  " .. title,
				}
			end
			local i = ui.select({ title = all and "Resume session (all projects)" or "Resume session", items = items })
			if i then
				load_file(list[i].path)
			end
		end

		-- startup: --continue / --resume
		ctx:on("app/ready", function()
			local args = mare.args or {}
			if args.continue then
				local list = mare.store.list(dir)
				if list[1] then
					load_file(list[1].path)
				end
			elseif args.resume ~= nil then
				local p = resolve_resume(args.resume)
				if p then
					load_file(p)
				elseif ui.connected() then
					ctx:spawn(function()
						pick_session(false)
					end)
				end
			end
			ctx:emit("session/start", { id = S.id, path = S.path, resumed = S.path ~= nil })
		end)

		if ctx.commands then
			local reg = function(n, d)
				ctx.commands:register(n, d)
			end
			reg("new", {
				description = "Start a new session",
				run = function()
					if ctx.agent:busy() then
						ctx.agent:abort()
					end
					session.new(session, ctx)
					ui.clear()
				end,
			})
			reg("resume", {
				description = "Resume a session (/resume all for every project)",
				run = function(args)
					ctx:spawn(function()
						if args ~= "" and args ~= "all" then
							local p = resolve_resume(args)
							if p then
								load_file(p)
							else
								ui.notify("No session matches " .. args, "warning")
							end
							return
						end
						pick_session(args == "all")
					end)
				end,
			})
			reg("name", {
				description = "Name this session (/name <title>)",
				run = function(args)
					if args == "" then
						ui.notify("Session: " .. (S.name or "(unnamed)"))
						return
					end
					session.set_name(session, ctx, args)
					ui.notify("Session named: " .. args)
				end,
			})

			local BRANCH_PROMPT = "The messages above are a branch of the conversation that the user is abandoning "
				.. "to continue from an earlier point. Summarize in a few bullet points what was tried, what was learned "
				.. "and what failed, so the new branch can benefit. Preserve exact file paths and error messages. Output only the summary."

			--- pi branch_summary: carry a short summary of the abandoned branch onto the new one
			local function summarize_branch(msgs)
				if not ctx.llm then
					return
				end
				local parts = {}
				for _, m in ipairs(msgs) do
					for _, b in ipairs(m.content or {}) do
						if b.type == "text" then
							local t = b.text
							if #t > 2000 then
								t = string.sub(t, 1, 2000) .. " …"
							end
							parts[#parts + 1] = ("[%s]: %s"):format(m.role, t)
						elseif b.type == "tool_call" then
							parts[#parts + 1] = ("[%s tool call]: %s %s"):format(
								m.role,
								b.name,
								mare.json.encode(b.arguments or {})
							)
						end
					end
				end
				if mare.ui.connected() then
					mare.ui.working("Summarizing abandoned branch")
				end
				local res = ctx.llm:complete({
					system = "You summarize coding session branches precisely.",
					messages = {
						{
							role = "user",
							content = {
								{
									type = "text",
									text = "<conversation>\n"
										.. table.concat(parts, "\n\n")
										.. "\n</conversation>\n\n"
										.. BRANCH_PROMPT,
								},
							},
						},
					},
					tools = {},
					cache = false,
				})
				if mare.ui.connected() then
					mare.ui.working(nil)
				end
				if res.stop_reason == "error" then
					ui.notify("Branch summary failed: " .. tostring(res.error), "warning")
					return
				end
				local summary = ctx.llm:text_of(res)
				if summary == "" then
					return
				end
				ctx.agent:append({
					role = "user",
					branch_summary = true,
					content = {
						{
							type = "text",
							text = "The user explored a different conversation branch before returning here. Summary of that branch:\n\n<summary>\n"
								.. summary
								.. "\n</summary>",
						},
					},
				})
			end

			local function user_text(m)
				for _, b in ipairs(m.content or {}) do
					if b.type == "text" then
						return b.text
					end
				end
				return ""
			end

			-- all user messages across every branch, in file order
			local function user_entries()
				local out = {}
				for _, e in ipairs(S.list) do
					if e.type == "message" and e.message.role == "user" and not e.message.compaction then
						out[#out + 1] = e
					end
				end
				return out
			end

			local function depth(e)
				local d, cur = 0, e
				while cur and cur.parent do
					d = d + 1
					cur = S.entries[cur.parent]
				end
				return d
			end

			reg("tree", {
				description = "Navigate the session tree (branch from any earlier message)",
				run = function()
					ctx:spawn(function()
						local list = user_entries()
						if #list == 0 then
							ui.notify("Nothing to navigate yet")
							return
						end
						local on_path = {}
						for _, e in ipairs(path_to(S.leaf)) do
							on_path[e.id] = true
						end
						local items = {}
						for i, e in ipairs(list) do
							local mark = on_path[e.id] and "● " or "○ "
							local indent = string.rep(" ", math.min(12, math.floor(depth(e) / 2)))
							local lab = S.labels[e.id] and ("  [" .. S.labels[e.id] .. "]") or ""
							items[i] = {
								label = indent .. mark .. mare.text.trunc_width(
									(string.gsub(user_text(e.message), "%s+", " ")),
									70
								) .. lab,
							}
						end
						local i = ui.select({
							title = "Session tree — pick a message to branch from (its text goes to the editor)",
							items = items,
							selected = #items,
						})
						if not i then
							return
						end
						local e = list[i]
						-- the part of the current branch we are leaving (not shared with the new position)
						local keep = {}
						for _, x in ipairs(path_to(e.parent)) do
							keep[x.id] = true
						end
						local abandoned = {}
						for _, x in ipairs(path_to(S.leaf)) do
							if not keep[x.id] and x.type == "message" then
								abandoned[#abandoned + 1] = x.message
							end
						end
						session.set_leaf(session, ctx, e.parent)
						ui.set_editor(user_text(e.message))
						if #abandoned > 0 and cfg.branch_summary ~= false then
							summarize_branch(abandoned)
						end
					end)
				end,
			})
			reg("fork", {
				description = "Fork into a new session from an earlier message",
				run = function()
					ctx:spawn(function()
						local path = path_to(S.leaf)
						local list = {}
						for _, e in ipairs(path) do
							if e.type == "message" and e.message.role == "user" then
								list[#list + 1] = e
							end
						end
						if #list == 0 then
							ui.notify("Nothing to fork yet")
							return
						end
						local items = {}
						for i, e in ipairs(list) do
							items[i] = mare.text.trunc_width((string.gsub(user_text(e.message), "%s+", " ")), 76)
						end
						local i = ui.select({ title = "Fork from message", items = items, selected = #items })
						if not i then
							return
						end
						session.fork(session, ctx, list[i].id)
						ui.set_editor(user_text(list[i].message))
						ui.notify("Forked to new session")
					end)
				end,
			})
			reg("clone", {
				description = "Duplicate this session into a new one",
				run = function()
					session.fork(session, ctx, nil, true)
					ui.notify("Cloned session")
				end,
			})
			reg("label", {
				description = "Label the current point in the session tree (/label <text>; empty clears)",
				run = function(args)
					if not S.leaf then
						ui.notify("Nothing to label yet")
						return
					end
					S.labels[S.leaf] = args ~= "" and args or nil
					add({ type = "label", target = S.leaf, label = args })
					ui.notify(args ~= "" and ("Labeled: " .. args) or "Label cleared")
				end,
			})
			reg("archive", {
				description = "Archive this session and start a new one",
				run = function()
					if not S.path or not mare.fs.exists(S.path) then
						ui.notify("Nothing saved to archive")
						return
					end
					local adir = dir .. "/archive"
					mare.fs.mkdir(adir)
					local name = string.match(S.path, "([^/]+)$")
					mare.fs.rename(S.path, adir .. "/" .. name)
					if ctx.agent:busy() then
						ctx.agent:abort()
					end
					session.new(session, ctx)
					ui.clear()
					ui.notify("Archived " .. name)
				end,
			})
			reg("delete", {
				description = "Delete this session file and start a new one",
				run = function()
					ctx:spawn(function()
						if not S.path or not mare.fs.exists(S.path) then
							ui.notify("Nothing saved to delete")
							return
						end
						if not ui.confirm("Delete this session permanently?", false) then
							return
						end
						local p = S.path
						if ctx.agent:busy() then
							ctx.agent:abort()
						end
						S.file = nil
						mare.fs.remove(p)
						session.new(session, ctx)
						ui.clear()
						ui.notify("Deleted session")
					end)
				end,
			})
			reg("session", {
				description = "Show session info",
				run = function()
					local lines = {
						ui.Line({ ui.Span("id      "):hl("MareMuted"), S.id or "" }),
						ui.Line({ ui.Span("name    "):hl("MareMuted"), S.name or "(unnamed)" }),
						ui.Line({ ui.Span("file    "):hl("MareMuted"), S.path or "(not saved yet)" }),
						ui.Line({ ui.Span("entries "):hl("MareMuted"), tostring(#S.list) }),
					}
					ui.overlay("Session", ui.Lines(lines))
				end,
			})
		end
	end,
}
