-- session.children: sub-session files (session:child / children) and their live
-- transcript view;
-- part of the `session` plugin (plugins/session.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg, S, session = D.ctx, D.cfg, D.S, D.session

	-- The host calls this before starting an automatically recorded child. The parent
	-- header must exist so its auxiliary files remain discoverable and deletable.
	function session.prepare_children(_, _)
		if D.disabled or S.readonly then
			return nil, "child transcripts require a writable saved session"
		end
		local owner = { id = S.id, generation = S.generation }
		return D.store.run_host(function(valid)
			D.store.ensure_file(valid)
			return true
		end, owner)
	end

	--- child(spec) -> handle: a sub-session (e.g. a sub-agent's conversation, SPEC §5.1/§5.12)
	--- stored as `<session dir>/agents/<run_id>/<seq>-<label>.jsonl` in the normal session
	--- format, written and locked through the same store. spec = {run_id, seq, label, meta?}.
	--- handle: {path, id, append(entry, opts), close()} — `append` takes ordinary entries
	--- (e.g. {type="message", message=...}); ids/parents are filled in. The file carries the
	--- session's open/close markers ({type="state"} "running" now, "closed" on close), so a
	--- reader (the agents list) tells a running, a finished and a crashed sub-agent apart by the
	--- same rule as a resumed session (SPEC §3.6 part four).
	function session.child(_, caller, spec)
		if D.disabled then
			error("sub-session transcripts are unavailable without a saved session", 0)
		end
		assert(type(spec) == "table" and spec.run_id, "session:child needs run_id")
		local run_id = tostring(spec.run_id)
		assert(run_id:match("^[%w_-]+$"), "session:child run_id must be a single safe name")
		local seq = tonumber(spec.seq) or 0
		assert(seq >= 0 and seq <= 999999 and seq % 1 == 0, "session:child seq must be a nonnegative integer")
		local label = tostring(spec.label or "agent"):gsub("[^%w%-_.]", "-")
		local original_label = spec.label ~= nil and tostring(spec.label) or nil
		local meta = D.store.copy_from_tool(spec.meta)
		local owner = { id = S.id, generation = S.generation }
		local dir = D.child_dir()
		local function close_abandoned(h)
			h.close()
		end
		local handle, err = D.store.run_host(function(valid)
			-- Keep the parent writer lock through creation. Parent deletion holds the same
			-- lock while enumerating and locking every child.
			D.store.ensure_file(valid)
			if valid and not valid() then
				return nil, "session writer request was cancelled or its owner changed"
			end
			local path = ("%s/agents/%s/%03d-%s.jsonl"):format(dir, run_id, seq, label)
			local file = mare.store.open(path, { auxiliary = true })
			local id = mare.crypto.uuid()
			local _, header_lossy = file:append({
				type = "session",
				version = mare.store.format_version,
				id = id,
				cwd = mare.cwd,
				created = mare.task.now(),
				parent_session = owner.id,
				run_id = run_id,
				label = original_label,
				meta = meta,
			}, { sync = true })
			D.store.warn_lossy_utf8(header_lossy)
			file:append({ type = "state", state = "running", timestamp = mare.task.now() }, { sync = true })
			local last
			local seen = {}
			local h = { path = path, id = id }
			function h.append(entry, opts)
				entry = D.store.copy_from_tool(entry)
				local sync = (opts and opts.sync) or entry.type == "message"
				return D.store.run_host(function()
					if entry.id ~= nil then
						assert(
							type(entry.id) == "string" and entry.id ~= "",
							"child entry id must be a nonempty string"
						)
						assert(not seen[entry.id], "duplicate child entry id: " .. entry.id)
					else
						local eid
						repeat
							eid = mare.crypto.random_hex(8)
						until not seen[eid]
						entry.id = eid
					end
					entry.parent = entry.parent == nil and last or entry.parent
					entry.timestamp = entry.timestamp or mare.task.now()
					local _, lossy = file:append(entry, { sync = sync })
					D.store.warn_lossy_utf8(lossy)
					seen[entry.id] = true
					last = entry.id
				end)
			end
			function h.close()
				return D.store.run_host(function()
					local f = file
					file = nil
					if f then
						pcall(
							f.append,
							f,
							{ type = "state", state = "closed", timestamp = mare.task.now() },
							{ sync = true }
						)
						pcall(f.close, f)
					end
				end)
			end
			ctx:effect(function()
				return function()
					-- Child disposers run before the store disposer. Mark interrupted publication
					-- first so closing a child cannot append a misleading clean marker.
					D.store.poison_interrupted_completion()
					h.close()
				end
			end, "session child writer")
			return h
		end, owner, close_abandoned)
		if not handle then
			return nil, err
		end
		-- The caller may be supplied by a tool; never invoke it on the host writer.
		-- Its registration can yield or fail, so retain ownership until it returns.
		local attached = false
		local guard <close> = setmetatable({}, {
			__close = function()
				if not attached then
					D.store.defer_host(function()
						handle.close()
					end)
				end
			end,
		})
		caller:effect(function()
			return handle.close
		end, "session child")
		attached = true
		return handle
	end

	--- children(run_id?) -> { {path, run_id, name} } sub-session files (newest run first)
	function session.children(_, _, run_id)
		local out = {}
		local root = D.child_dir() .. "/agents"
		local runs = run_id and { { name = run_id, kind = "dir" } } or mare.fs.list(root)
		for _, r in ipairs(runs or {}) do
			if r.kind == "dir" then
				for _, f in ipairs(mare.fs.list(root .. "/" .. r.name) or {}) do
					if f.name:match("%.jsonl$") then
						out[#out + 1] =
							{ path = root .. "/" .. r.name .. "/" .. f.name, run_id = r.name, name = f.name }
					end
				end
			end
		end
		table.sort(out, function(a, b)
			return a.path > b.path
		end)
		return out
	end

	-- render a session file's entries as one node (messages, tool calls with their results)
	local function transcript_node(entries)
		local items, results = {}, {}
		for _, e in ipairs(entries) do
			local m = e.type == "message" and e.message
			if m and m.role == "tool_result" then
				results[m.tool_call_id or ""] = m
			end
		end
		local function text_of(content)
			if type(content) == "string" then
				return content
			end
			local parts = {}
			for _, b in ipairs(content or {}) do
				if b.type == "text" then
					parts[#parts + 1] = b.text
				end
			end
			return table.concat(parts, "\n")
		end
		for _, e in ipairs(entries) do
			local m = e.type == "message" and e.message
			if m and m.role == "user" then
				items[#items + 1] = ui.UserMessage:render(text_of(m.content))
				items[#items + 1] = ui.Gap(1)
			elseif m and m.role == "assistant" then
				local t = text_of(m.content)
				if t ~= "" then
					items[#items + 1] = ui.Markdown(t)
					items[#items + 1] = ui.Gap(1)
				end
				for _, b in ipairs(m.content or {}) do
					if b.type == "tool_call" then
						local arg = ""
						for _, v in pairs(b.arguments or {}) do
							if type(v) == "string" then
								arg = v:gsub("\n.*", "…")
								break
							end
						end
						local r = results[b.id or ""]
						local state = r == nil and "running" or (r.is_error and "error" or "ok")
						items[#items + 1] = ui.ToolCall:header(b.name .. (arg ~= "" and (" " .. arg) or ""), state)
						if r then
							items[#items + 1] = ui.ToolCall:body(ui.Clip(ui.Paragraph(text_of(r.content)), 6, true))
						end
					end
				end
			elseif e.type == "compaction" then
				items[#items + 1] = ui.Notice:render("(earlier conversation compacted)", "info")
			end
		end
		if #items == 0 then
			items[1] = ui.Line({ ui.Span("(empty)"):hl("MareDim") })
		end
		return ui.Lines(items)
	end

	--- load_transcript(path, title?, opts?): show any session file — including one still being
	--- written (a running sub-agent) — in the full-screen transcript view, refreshed while open;
	--- `opts.keys` go to `ui.transcript` (the view's own keys in its header)
	function session.load_transcript(_, _, path, title, opts)
		title = title or (path:match("([^/]+)%.jsonl$") or path)
		local function show()
			-- a live file (a running sub-agent) may end in a half-written line; read-only view
			local ok, entries = pcall(mare.store.read, path, { lenient = true })
			ui.transcript(title, transcript_node(ok and entries or {}), opts)
		end
		show()
		ctx:spawn(function()
			local last = mare.fs.stat(path)
			while true do
				mare.task.sleep(cfg.transcript_poll_ms)
				if ui.transcript_title() ~= title then
					return
				end
				local st = mare.fs.stat(path)
				if st and (not last or st.size ~= last.size or st.mtime ~= last.mtime) then
					last = st
					show()
				end
			end
		end)
	end
end
