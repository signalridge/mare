-- changes.ui: /diff overlay and /rewind picker/flow; extracted from plugins/changes.lua.
local T = mare.i18n.bind("changes")

return function(D)
	local ctx, svc, rel = D.ctx, D.svc, D.rel
	local project_turns, populate_diffs = D.project_turns, D.populate_diffs
	local changes, read_turn_records, turns_meta = D.changes, D.read_turn_records, D.turns_meta
	local journal_dir = D.journal_dir

	local function files_count(n)
		return n == 1 and T("{n} file", { n = n }) or T("{n} files", { n = n })
	end

	local function turn_label(t)
		local id = type(t.label) == "string" and t.label:match("^turn (.+)$")
		if id and id == tostring(t.turn) then
			return T("turn {turn}", { turn = t.turn })
		end
		return t.label
	end

	--- one file's change within its turn (from diffs())
	local function file_node(f)
		local title = ui.Line({ ui.Span(rel(f.path)):hl("MareHeading") })
		local head = ui.Line({
			ui.Span(rel(f.path)):hl("MareHeading"),
			ui.Span(("  +%d"):format(f.adds or 0)):hl("MareDiffAddText"),
			ui.Span((" −%d"):format(f.dels or 0)):hl("MareDiffDeleteText"),
		})
		if f.missing then
			return ui.Lines({
				head,
				ui.Line({ ui.Span(T("  (no backup: too large, a link, or trimmed)")):hl("MareDim") }),
			})
		end
		if f.unavailable then
			return ui.Lines({
				head,
				ui.Line({ ui.Span(T("  (result unavailable: its backup was trimmed)")):hl("MareDim") }),
			})
		end
		return ui.Lines({
			title,
			ui.Diff({ old = f.old or "", new = f.new or "", path = rel(f.path) }),
			ui.Line({}),
		})
	end

	local function show_diff()
		local list = populate_diffs(project_turns(mare.snapshot.turns() or {}, true))
		if #list == 0 then
			ui.notify(T("No file changes by tools in this session yet"))
			return
		end
		local nodes = {}
		for i = #list, 1, -1 do
			local t = list[i]
			nodes[#nodes + 1] = ui.Line({
				ui.Span(T("Turn: {label}", { label = turn_label(t) })):hl("MareAccent"),
				ui.Span("  " .. files_count(#t.files)):hl("MareDim"),
				t.shell and ui.Span(T("  · ran shell commands: other changes may not be recorded")):hl("MareWarning")
					or ui.Span(""),
			})
			if #t.files == 0 and t.shell then
				nodes[#nodes + 1] = ui.Line({
					ui.Span(T("  (shell commands only — file changes by shell tools are not snapshotted)"))
						:hl("MareDim"),
				})
				nodes[#nodes + 1] = ui.Line({})
			else
				for _, f in ipairs(t.files) do
					nodes[#nodes + 1] = file_node(f)
				end
			end
		end
		mare.ui.overlay(T("Changes by turn"), ui.Lines(nodes))
	end

	local function report(r, label)
		local restored = #(r.restored or {})
		local parts = {
			T("Rewound files to before “{label}”: {n} restored", { label = label, n = restored }),
		}
		if #(r.missing or {}) > 0 then
			parts[#parts + 1] = T("{n} without a backup (not restored): {paths}", {
				n = #r.missing,
				paths = table.concat(r.missing, ", "),
			})
		end
		if #(r.refused or {}) > 0 then
			parts[#parts + 1] = T("{n} refused (now a link): {paths}", {
				n = #r.refused,
				paths = table.concat(r.refused, ", "),
			})
		end
		if #(r.interleaved or {}) > 0 then
			parts[#parts + 1] = T("{n} changed by another turn in between (not restored): {paths}", {
				n = #r.interleaved,
				paths = table.concat(r.interleaved, ", "),
			})
		end
		if #(r.failed or {}) > 0 then
			local f = {}
			for _, x in ipairs(r.failed) do
				f[#f + 1] = x.path .. " (" .. x.error .. ")"
			end
			parts[#parts + 1] = T("failed: {items}", { items = table.concat(f, ", ") })
		end
		local bad = #(r.missing or {}) + #(r.refused or {}) + #(r.interleaved or {}) + #(r.failed or {}) > 0
		ui.notify(table.concat(parts, "; "), bad and "warning" or "info")
	end

	local function current_leaf()
		if svc.session and svc.session.leaf then
			return svc.session:leaf()
		end
		local info = svc.session and svc.session:info() or {}
		return info.leaf_entry_id
	end

	local function journal_sig(raw_turns)
		local turns = raw_turns or mare.snapshot.turns() or {}
		local parts = { journal_dir(), tostring(#turns) }
		for _, t in ipairs(turns) do
			local fp = { tostring(t.turn), tostring(t.shell == true), tostring(#(t.files or {})) }
			for _, f in ipairs(t.files or {}) do
				fp[#fp + 1] = tostring(f.path)
					.. "="
					.. tostring(f.before)
					.. ":"
					.. tostring(f.after)
					.. ":"
					.. tostring(f.missing)
			end
			parts[#parts + 1] = table.concat(fp, ",")
		end
		return table.concat(parts, "|")
	end

	--- the session position and snapshot state now: /rewind refuses when anything moved while
	--- a picker or confirmation dialog was open
	local function session_stamp(raw_turns)
		local info = svc.session and svc.session:info() or {}
		return table.concat({
			tostring(info.session_id),
			tostring(info.session_epoch),
			tostring(current_leaf()),
			tostring(info.leaf_entry_id),
			tostring(info.count),
			journal_sig(raw_turns),
		}, "\0")
	end

	local function fresh_turn_meta(turn_id)
		local mem = turns_meta()[turn_id]
		local recs = read_turn_records()
		if recs then
			local merged
			for _, r in ipairs(recs) do
				if type(r) == "table" and r.turn == turn_id then
					if not merged then
						merged = {
							text = r.text,
							before = r.before,
							shell = (mem and mem.shell) or r.shell == true,
							n = mem and mem.n or 0,
						}
					else
						if r.text ~= nil then
							merged.text = r.text
						end
						if r.before ~= nil and merged.before == nil then
							merged.before = r.before
						end
						if r.shell == true then
							merged.shell = true
						end
					end
				end
			end
			if merged then
				if mem and type(mem.text) == "string" and #mem.text > #(merged.text or "") then
					merged.text = mem.text
				end
				return merged
			end
		end
		return mem or {}
	end

	local function turn_still_present(turn_id)
		for _, t in ipairs(project_turns(mare.snapshot.turns() or {}, true)) do
			if t.turn == turn_id then
				return true
			end
		end
		return false
	end

	local function suffix_shell_map(raw_turns)
		local out = {}
		local seen_shell = false
		for i = #(raw_turns or {}), 1, -1 do
			local t = raw_turns[i]
			local m = turns_meta()[t.turn] or {}
			if t.shell or m.shell then
				seen_shell = true
			end
			out[t.turn] = seen_shell
		end
		return out
	end

	local function rewind_ui(arg)
		local raw_turns = mare.snapshot.turns() or {}
		local stamp = session_stamp(raw_turns)
		local leaf_at_open = current_leaf()
		local suffix_shell_by_turn = suffix_shell_map(raw_turns)
		local list = project_turns(raw_turns, true)
		if #list == 0 then
			local has_shell = false
			for _, t in ipairs(raw_turns) do
				local m = turns_meta()[t.turn] or {}
				if t.shell or m.shell then
					has_shell = true
					break
				end
			end
			if has_shell then
				ui.notify(
					T(
						"Nothing to rewind: only shell commands ran (shell side effects are not snapshotted; use /undo for conversation)"
					),
					"warning"
				)
			else
				ui.notify(T("Nothing to rewind: no file changes by tools in this session"))
			end
			return
		end
		local pick
		if arg and arg ~= "" then
			for _, t in ipairs(list) do
				if t.turn == arg then
					pick = t
				end
			end
			if not pick then
				ui.notify(T("No such turn: {turn}", { turn = arg }), "warning")
				return
			end
		else
			---@type mare.SelectItem[]
			local items = {}
			local turns = {}
			for i = #list, 1, -1 do
				local t = list[i]
				items[#items + 1] = {
					label = turn_label(t),
					detail = #t.files > 0 and (files_count(#t.files) .. (t.shell and T(
						" · shell commands ran (may have unrecorded changes)"
					) or "")) or T("shell commands only (shell side effects are not rolled back)"),
				}
				turns[#turns + 1] = t
			end
			local i = ui.select({
				title = T("Rewind to before which turn? (next: files only, files and conversation, or a summary)"),
				items = items,
			})
			if not i then
				return
			end
			pick = turns[i]
		end
		local label = turn_label(pick)
		local suffix_shell = pick.shell or suffix_shell_by_turn[pick.turn] == true
		-- what to rewind: files only, files and the conversation,
		-- or the conversation from here folded into a summary (files stay)
		local meta = fresh_turn_meta(pick.turn)
		local can_talk = svc.session and svc.session.rewind and meta.before ~= nil
		local mode = "files"
		if can_talk then
			local c = ui.select({
				title = T("Rewind to before “{label}”", { label = label }),
				items = {
					{ label = T("Restore files"), detail = T("the conversation stays") },
					{
						label = T("Restore files and the conversation"),
						detail = T("back to before this turn; its prompt goes to the input"),
					},
					{
						label = T("Summarize from here"),
						detail = T("replace this turn and later ones with a summary; files stay"),
					},
				},
			})
			if not c then
				return
			end
			mode = ({ "files", "both", "summary" })[c]
		end
		local function ensure_fresh()
			if session_stamp() ~= stamp or current_leaf() ~= leaf_at_open or not turn_still_present(pick.turn) then
				ui.notify(T("The session changed while /rewind was open — open it again"), "warning")
				return false
			end
			if svc.agent and svc.agent:activity().busy then
				ui.notify(T("A turn is running — interrupt it first (Esc), then /rewind"), "warning")
				return false
			end
			return true
		end
		if not ensure_fresh() then
			return
		end
		meta = fresh_turn_meta(pick.turn)
		if mode ~= "files" and meta.before == nil then
			ui.notify(T("The session changed while /rewind was open — open it again"), "warning")
			return
		end
		local function resolve_before_item(target_meta)
			if not (svc.session and svc.session.entries) then
				return nil, "session service unavailable"
			end
			local target_before = target_meta and target_meta.before
			if target_before == nil then
				return nil, "turn metadata no longer in session"
			end
			local entries = svc.session:entries() or {}
			local by_id = {}
			for _, e in ipairs(entries) do
				if type(e) == "table" and type(e.entry_id) == "string" then
					by_id[e.entry_id] = e
				end
			end
			local leaf = svc.session:leaf()
			local chain, cur, seen = {}, leaf, {}
			while type(cur) == "string" and cur ~= "" and not seen[cur] do
				if cur == target_before then
					break
				end
				seen[cur] = true
				local entry = by_id[cur]
				if not entry then
					break
				end
				chain[#chain + 1] = entry
				cur = entry.parent_entry_id
			end
			if target_before ~= false and cur ~= target_before then
				return nil, "turn boundary is no longer on the active branch"
			end
			for i = #chain, 1, -1 do
				local entry = chain[i]
				if
					entry.type == "message"
					and type(entry.message) == "table"
					and entry.message.role ~= "tool_result"
					and type(entry.entry_id) == "string"
				then
					return entry.entry_id, nil
				end
			end
			if target_before == false then
				return nil, nil
			end
			return nil, "no rewindable conversation item found for this turn"
		end
		if mode == "summary" then
			local target_item_id, resolve_err = resolve_before_item(meta)
			if resolve_err then
				ui.notify(T("Not rewound: {err}", { err = tostring(resolve_err) }), "warning")
				return
			end
			local ok, err = pcall(svc.session.rewind, svc.session, {
				session_id = svc.session:info().session_id,
				before_item_id = target_item_id,
				summarize = true,
			})
			local detail = type(err) == "table" and err.data or nil
			if not ok and not (detail and detail.rewound) then
				ui.notify(
					T("Not rewound: {err}", { err = tostring(type(err) == "table" and err.message or err) }),
					"warning"
				)
			end
			return
		end
		local target_item_id
		if mode == "both" then
			if svc.session:info().readonly then
				ui.notify(T("Not rewound: session is read-only"), "warning")
				return
			end
			local resolve_err
			target_item_id, resolve_err = resolve_before_item(meta)
			if resolve_err then
				ui.notify(T("Not rewound: {err}", { err = tostring(resolve_err) }), "warning")
				return
			end
		end
		if suffix_shell then
			local shell_warn = pick.shell
					and T(
						"This turn ran shell commands: unrecorded shell modifications may remain on disk — restore tracked files anyway?"
					)
				or T(
					"A later turn in the rewind range ran shell commands: unrecorded shell modifications may remain on disk — restore tracked files anyway?"
				)
			local ok = ui.confirm(shell_warn)
			if not ok then
				ui.notify(T("Rewind cancelled: no files were changed"), "info")
				return
			end
			if not ensure_fresh() then
				return
			end
			if mode == "both" then
				meta = fresh_turn_meta(pick.turn)
				if meta.before == nil then
					ui.notify(T("The session changed while /rewind was open — open it again"), "warning")
					return
				end
				local resolve_err
				target_item_id, resolve_err = resolve_before_item(meta)
				if resolve_err then
					ui.notify(T("Not rewound: {err}", { err = tostring(resolve_err) }), "warning")
					return
				end
			end
		end
		local r = changes.rewind(changes, ctx, pick.turn, {})
		if #(r.conflicts or {}) > 0 then
			local count = #r.conflicts
			local ok = ui.confirm(count == 1 and T("{n} file changed outside mare since: {paths} — restore anyway?", {
				n = count,
				paths = table.concat(r.conflicts, ", "),
			}) or T("{n} files changed outside mare since: {paths} — restore anyway?", {
				n = count,
				paths = table.concat(r.conflicts, ", "),
			}))
			if not ok then
				ui.notify(T("Rewind cancelled: no files were changed"), "info")
				return
			end
			if not ensure_fresh() then
				return
			end
			if mode == "both" then
				meta = fresh_turn_meta(pick.turn)
				if meta.before == nil then
					ui.notify(T("The session changed while /rewind was open — open it again"), "warning")
					return
				end
				local resolve_err
				target_item_id, resolve_err = resolve_before_item(meta)
				if resolve_err then
					ui.notify(T("Not rewound: {err}", { err = tostring(resolve_err) }), "warning")
					return
				end
			end
			local confirmed_conflicts = {}
			for _, path in ipairs(r.conflicts or {}) do
				confirmed_conflicts[path] = true
			end
			local recheck = changes.rewind(changes, ctx, pick.turn, {})
			local extra_conflicts = {}
			for _, path in ipairs(recheck.conflicts or {}) do
				if not confirmed_conflicts[path] then
					extra_conflicts[#extra_conflicts + 1] = path
				end
			end
			if #extra_conflicts > 0 then
				ui.notify(
					T(
						"Not rewound: additional files changed outside mare while confirming ({paths}) — open /rewind again",
						{ paths = table.concat(extra_conflicts, ", ") }
					),
					"warning"
				)
				return
			end
			r = changes.rewind(changes, ctx, pick.turn, { force = true })
		end
		if pick.shell then
			ui.notify(T("This turn ran shell commands: changes they made may not have been recorded"), "warning")
		end
		if mode == "both" then
			meta = fresh_turn_meta(pick.turn)
			if meta.before == nil then
				report(r, label)
				ui.notify(T("Files restored, conversation not rewound: turn metadata no longer in session"), "warning")
				return
			end
			local ok, err = pcall(svc.session.rewind, svc.session, {
				session_id = svc.session:info().session_id,
				before_item_id = target_item_id,
				text = meta.text,
			})
			report(r, label)
			if not ok then
				ui.notify(
					T("Files restored, conversation not rewound: {err}", {
						err = tostring(type(err) == "table" and err.message or err),
					}),
					"warning"
				)
			end
		else
			report(r, label)
		end
	end

	return { show_diff = show_diff, rewind_ui = rewind_ui }
end
