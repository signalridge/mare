-- tasks.dock: below-editor live task dock + plain line-oriented progress.
local DOCK_MAX_ITEMS = 5
local DOCK_MAX_RATIO = 0.25
local DOCK_REDRAW_MS = 100

return function(ctx, _cfg, store, view, svc)
	local M = {}
	local ui = mare.ui

	local focused = false
	local selected_id = nil
	local scroll_offset = 0
	local below_hidden = false
	local disposed = false
	local unsub_redraw = nil
	local collapsed = {} -- task id -> true
	local printed_starts = {} -- id -> true (plain line-oriented dedup)
	local cancelling_pending = false

	local dock_ctx = ctx.ui:context("editor.tasks", {
		parent = "editor",
		swallow_printable = false,
		active = false,
	})

	local function set_focus(on)
		if disposed then
			return
		end
		on = on == true
		if focused == on then
			return
		end
		focused = on
		ctx.ui:flag("tasks_focused", focused)
		dock_ctx:set_active(focused)
		if store.set_dock_focused then
			store.set_dock_focused(focused)
		end
	end

	--- Partition active rows into pinned waiting approvals (queue order, even inside collapsed
	--- workflows) and scrollable grouped workflows/subagents.
	local function partition_rows()
		local all = store.internal_all()
		local workflow_roots = {}
		local standalone_roots = {}
		local children_of = {}
		local by_id = {}
		for _, t in ipairs(all) do
			by_id[t.id] = t
		end
		local function keep_parent_in_dock(t)
			return not store.is_terminal(t.status)
				or (t.kind == "workflow" and (t.status == "cancelled" or t.status == "interrupted"))
		end
		-- Two-pass indexing groups active children under active parents (and cancelled/interrupted
		-- workflows that still have active descendants) regardless of table order.
		for _, t in ipairs(all) do
			local parent = t.parent_id and t.parent_id ~= t.id and by_id[t.parent_id] or nil
			if parent and keep_parent_in_dock(parent) then
				local list = children_of[t.parent_id]
				if not list then
					list = {}
					children_of[t.parent_id] = list
				end
				list[#list + 1] = t
			end
		end

		local function has_active_descendant(t)
			for _, c in ipairs(children_of[t.id] or {}) do
				if not store.is_terminal(c.status) or (keep_parent_in_dock(c) and has_active_descendant(c)) then
					return true
				end
			end
			return false
		end

		for _, t in ipairs(all) do
			local parent = t.parent_id and t.parent_id ~= t.id and by_id[t.parent_id] or nil
			if not (parent and keep_parent_in_dock(parent)) then
				if not store.is_terminal(t.status) or (keep_parent_in_dock(t) and has_active_descendant(t)) then
					if t.kind == "workflow" then
						workflow_roots[#workflow_roots + 1] = t
					else
						standalone_roots[#standalone_roots + 1] = t
					end
				end
			end
		end

		local roots = {}
		for _, r in ipairs(workflow_roots) do
			roots[#roots + 1] = r
		end
		for _, r in ipairs(standalone_roots) do
			roots[#roots + 1] = r
		end

		local function active_children_of(id)
			local active = {}
			for _, c in ipairs(children_of[id] or {}) do
				if not store.is_terminal(c.status) or (keep_parent_in_dock(c) and has_active_descendant(c)) then
					active[#active + 1] = c
				end
			end
			return active
		end

		local function has_waiting_descendant(t)
			for _, c in ipairs(children_of[t.id] or {}) do
				if
					(not store.is_terminal(c.status) and (c.waiting or has_waiting_descendant(c)))
					or (keep_parent_in_dock(c) and has_waiting_descendant(c))
				then
					return true
				end
			end
			return false
		end

		local pinned = {}
		local scrollable = {}
		local pinned_seen = {}

		local function collect_pinned_descendants(t)
			for _, c in ipairs(children_of[t.id] or {}) do
				if not store.is_terminal(c.status) then
					if c.waiting and not pinned_seen[c.id] then
						pinned_seen[c.id] = true
						local active_c = active_children_of(c.id)
						pinned[#pinned + 1] = {
							task = c,
							depth = 0,
							has_children = #active_c > 0,
							child_count = #active_c,
							collapsed = collapsed[c.id] == true and #active_c > 0,
							waiting = true,
						}
					end
					collect_pinned_descendants(c)
				elseif keep_parent_in_dock(c) and has_active_descendant(c) then
					collect_pinned_descendants(c)
				end
			end
		end

		local function push_tree(t, depth)
			local active_children = active_children_of(t.id)
			if store.is_terminal(t.status) and not (keep_parent_in_dock(t) and #active_children > 0) then
				return
			end
			local is_collapsed = collapsed[t.id] == true and #active_children > 0
			local row = {
				task = t,
				depth = depth,
				has_children = #active_children > 0,
				child_count = #active_children,
				collapsed = is_collapsed,
				waiting = t.waiting == true,
				protect_parent = is_collapsed and has_waiting_descendant(t),
			}
			if t.waiting then
				if not pinned_seen[t.id] then
					pinned_seen[t.id] = true
					pinned[#pinned + 1] = row
				end
			else
				scrollable[#scrollable + 1] = row
			end
			if is_collapsed then
				-- Collapsed workflows keep waiting children visible in the pinned top group.
				collect_pinned_descendants(t)
			else
				for _, c in ipairs(active_children) do
					push_tree(c, depth + 1)
				end
			end
		end

		for _, r in ipairs(roots) do
			push_tree(r, 0)
		end

		table.sort(pinned, function(a, b)
			local pa = a.task._waiting_place or 999999
			local pb = b.task._waiting_place or 999999
			if pa ~= pb then
				return pa < pb
			end
			return (a.task.started_at_ms or 0) < (b.task.started_at_ms or 0)
		end)

		local nav_rows = {}
		for _, r in ipairs(pinned) do
			nav_rows[#nav_rows + 1] = r
		end
		for _, r in ipairs(scrollable) do
			nav_rows[#nav_rows + 1] = r
		end
		return nav_rows, pinned, scrollable
	end

	local function reconcile_selection(nav_rows)
		if #nav_rows == 0 or below_hidden then
			selected_id = nil
			scroll_offset = 0
			if focused then
				set_focus(false)
			end
			return
		end
		if selected_id then
			for _, r in ipairs(nav_rows) do
				if r.task.id == selected_id then
					return
				end
			end
		end
		selected_id = nav_rows[1].task.id
	end

	local function fmt_tokens(n)
		n = tonumber(n) or 0
		if n <= 0 then
			return nil
		end
		if n >= 1000 then
			return ("%.1fk tok"):format(n / 1000)
		end
		return tostring(n) .. " tok"
	end

	local function fmt_duration(ms)
		local s = math.max(0, math.floor((ms or 0) / 1000))
		if s < 60 then
			return s .. "s"
		elseif s < 3600 then
			return ("%dm%02ds"):format(s // 60, s % 60)
		end
		return ("%dh%02dm"):format(s // 3600, (s % 3600) // 60)
	end

	local function render_row(r, w, selected)
		local t = r.task
		local indent = string.rep("  ", r.depth)
		local prefix = selected and "▸ " or "  "
		local icon_node
		if t.waiting then
			icon_node = ui.Span("!"):hl("MareError")
		elseif t.status == "completed" then
			icon_node = ui.Span("✓"):hl("MareSuccess")
		elseif t.status == "failed" or t.status == "cancelled" or t.status == "interrupted" then
			icon_node = ui.Span("✗"):hl("MareError")
		elseif r.has_children then
			icon_node = ui.Span(r.collapsed and "▸" or "▾"):hl("MareAccent")
		else
			icon_node = ui.Spinner({})
		end

		local tc, tok = store.aggregate_metrics(t)
		local right_parts = {}
		if not store.is_terminal(t.status) then
			if w > 52 and tc > 0 then
				right_parts[#right_parts + 1] = ("%d %s"):format(tc, tc == 1 and "tool" or "tools")
			end
			if w > 64 then
				local tk = fmt_tokens(tok)
				if tk then
					right_parts[#right_parts + 1] = tk
				end
			end
		end
		local right_txt = table.concat(right_parts, " · ")

		-- Narrow width (<= 42 cols): compact single line preserving status & waiting indicator.
		if w <= 42 then
			local max_lbl = math.max(6, w - 12 - (r.depth * 2))
			local lbl = mare.text.trunc_width(t.label or t.id, max_lbl)
			local spans = {
				ui.Span(indent .. prefix):hl(selected and "MareSelection" or "MareDim"),
				icon_node,
				ui.Span(" " .. lbl):hl(selected and "MareSelection" or (t.waiting and "MareError" or "MareTitle")),
			}
			if t.type and w >= 32 then
				local badge = " [" .. mare.text.trunc_width(t.type, 10) .. "]"
				spans[#spans + 1] = ui.Span(badge):hl("MareDim")
			end
			if r.collapsed and (r.child_count or 0) > 0 then
				spans[#spans + 1] = ui.Span((" (+%d)"):format(r.child_count)):hl("MareMuted")
			end
			---@type mare.Node[]
			local items = {
				ui.Line(spans),
			}
			if not store.is_terminal(t.status) and t.started_at_ms then
				local now_ms = mare.task.now()
				items[#items + 1] = ui.Span(" · "):hl("MareDim")
				items[#items + 1] = ui.Elapsed(math.max(0, now_ms - t.started_at_ms), { style = "MareDim" })
			elseif t.ended_at_ms and t.started_at_ms then
				items[#items + 1] = ui.Span(" · "):hl("MareDim")
				items[#items + 1] = ui.Span(fmt_duration(t.ended_at_ms - t.started_at_ms)):hl("MareDim")
			end
			local row = ui.Row(items)
			if r.waiting then
				return ui.Protect(row, 2)
			elseif r.protect_parent or selected then
				return ui.Protect(row, 1)
			end
			return row
		end

		local max_lbl = math.max(10, math.min(28, math.floor(w * 0.28)))
		local lbl = mare.text.trunc_width(t.label or t.id, max_lbl)
		local spans = {
			ui.Span(indent .. prefix):hl(selected and "MareSelection" or "MareDim"),
			icon_node,
			ui.Span(" " .. lbl):hl(selected and "MareSelection" or (t.waiting and "MareError" or "MareTitle")),
		}
		if t.type then
			spans[#spans + 1] = ui.Span(" [" .. mare.text.trunc_width(t.type, 16) .. "]"):hl("MareDim")
		end
		if r.collapsed and (r.child_count or 0) > 0 and w <= 48 then
			spans[#spans + 1] = ui.Span((" (+%d)"):format(r.child_count)):hl("MareMuted")
		end
		local detail
		if t._cancelling then
			detail = "cancelling…"
		elseif t.status == "cancelled" then
			detail = "cancelled · stopping"
		elseif t.status == "interrupted" then
			detail = "interrupted · stopping"
		elseif t.waiting then
			detail = t.waiting_reason or "Waiting for approval"
		elseif t.phase then
			detail = t.phase .. (t.last_action and (" · " .. t.last_action) or "")
		elseif t.last_action then
			detail = t.last_action
		elseif t.description and t.description ~= t.label then
			detail = t.description
		end
		if r.collapsed and (r.child_count or 0) > 0 then
			local count_label = ("%d %s"):format(r.child_count, r.child_count == 1 and "agent" or "agents")
			detail = detail and (count_label .. " · " .. detail) or count_label
		end
		if detail and w > 48 then
			local detail_budget = math.max(8, w - max_lbl - mare.text.width(right_txt) - 24 - (r.depth * 2))
			spans[#spans + 1] = ui.Span(" · " .. mare.text.trunc_width(detail, detail_budget))
				:hl(t.waiting and "MareError" or "MareMuted")
		end

		---@type mare.Node[]
		local items = { ui.Line(spans) }
		if right_txt ~= "" then
			items[#items + 1] = ui.Span(" · " .. right_txt):hl("MareDim")
		end
		if not store.is_terminal(t.status) and t.started_at_ms then
			local now_ms = mare.task.now()
			items[#items + 1] = ui.Span(" · "):hl("MareDim")
			items[#items + 1] = ui.Elapsed(math.max(0, now_ms - t.started_at_ms), { style = "MareDim" })
		elseif t.ended_at_ms and t.started_at_ms then
			items[#items + 1] = ui.Span(" · "):hl("MareDim")
			items[#items + 1] = ui.Span(fmt_duration(t.ended_at_ms - t.started_at_ms)):hl("MareDim")
		end
		local row = ui.Row(items)
		if r.waiting then
			return ui.Protect(row, 2)
		elseif r.protect_parent or selected then
			return ui.Protect(row, 1)
		end
		return row
	end

	local function can_open_row(r)
		if not r then
			return false
		end
		local t = r.task
		local openable = t.subagent_id ~= nil
			or t.kind == "workflow"
			or (t._callbacks and type(t._callbacks.open) == "function")
		if not openable then
			return false
		end
		local cur = view and view.current and view.current() or nil
		if cur and cur.task_id == t.id then
			return false
		end
		return true
	end

	local function format_footer_bar(above_n, below_n, extra_waiting, sel_row, w, reachable, scroll_cap)
		local parts = {}
		if extra_waiting > 0 then
			parts[#parts + 1] = ("! +%d waiting"):format(extra_waiting)
		end
		if not focused then
			if below_n > 0 then
				if (scroll_cap or 0) > 0 then
					parts[#parts + 1] = ("↓ %d more"):format(below_n)
					if w > 48 then
						parts[#parts + 1] = "↓ to scroll"
					end
				else
					parts[#parts + 1] = ("%d more"):format(below_n)
				end
			elseif reachable and #reachable > 0 then
				parts[#parts + 1] = "↓ focus"
				local any_open, any_cancel = false, false
				for _, r in ipairs(reachable) do
					if can_open_row(r) then
						any_open = true
					end
					if store.can_cancel(r.task) then
						any_cancel = true
					end
				end
				if any_open then
					parts[#parts + 1] = "Enter view"
				end
				if any_cancel then
					parts[#parts + 1] = "x stop"
				end
			end
		else
			if above_n > 0 then
				parts[#parts + 1] = ("↑ %d more"):format(above_n)
			end
			if below_n > 0 then
				parts[#parts + 1] = ((scroll_cap or 0) > 0 and "↓ %d more" or "%d more"):format(below_n)
			end
			if can_open_row(sel_row) then
				parts[#parts + 1] = "Enter to view"
			end
			if sel_row and store.can_cancel(sel_row.task) then
				parts[#parts + 1] = "x to stop"
			end
			if sel_row and (sel_row.has_children or (sel_row.depth or 0) > 0) then
				parts[#parts + 1] = "Space/←→ fold"
			end
			parts[#parts + 1] = "Esc"
		end

		if #parts == 0 then
			return nil
		end

		local kept = {}
		local cur = "  "
		for _, part in ipairs(parts) do
			local candidate = (#kept == 0) and (cur .. part) or (cur .. " · " .. part)
			if mare.text.width(candidate) <= w then
				kept[#kept + 1] = part
				cur = candidate
			else
				break
			end
		end
		if #kept == 0 then
			cur = mare.text.trunc_width("  " .. parts[1], math.max(1, w))
		end
		local line = ui.Line({ ui.Span(cur):hl("MareDim") })
		return focused and ui.Protect(line, 1) or line
	end

	local last_max_h = nil
	local post_clip_max_h = nil

	local function current_max_h()
		local mh = nil
		if last_max_h and last_max_h > 0 then
			mh = last_max_h
		else
			local layout = mare.o and mare.o.ui and mare.o.ui.layout
			local reg = type(layout) == "table" and type(layout.regions) == "table" and layout.regions["below-editor"]
				or nil
			mh = reg and tonumber(reg.max_height) or nil
		end
		if post_clip_max_h ~= nil then
			mh = mh and math.min(mh, post_clip_max_h) or post_clip_max_h
		end
		return mh
	end

	local function compute_caps(nav_count, h, max_h)
		local max_items = DOCK_MAX_ITEMS
		local ratio_cap = math.max(1, math.floor(h * DOCK_MAX_RATIO))
		local cap = math.min(max_items, ratio_cap)
		local mh = tonumber(max_h)
		if mh and mh > 0 then
			if mh == 1 then
				return 1, false
			end
			local show_footer = nav_count > 0
			local reserve = show_footer and 1 or 0
			cap = math.max(1, math.min(cap, mh - reserve))
			return cap, show_footer
		end
		return cap, true
	end

	local function find_row_by_id(list, id)
		if not id then
			return nil, nil
		end
		for i, r in ipairs(list) do
			if r.task.id == id then
				return i, r
			end
		end
		return nil, nil
	end

	local function dock_window_state(w, max_h, as_focused)
		local is_focused = focused
		if as_focused ~= nil then
			is_focused = as_focused
		end
		local nav_rows, pinned, scrollable = partition_rows()
		w = w or ui.width() or 80
		local h = ui.height() or 24
		local eff_max_h = max_h ~= nil and max_h or current_max_h()
		if post_clip_max_h ~= nil then
			eff_max_h = eff_max_h and math.min(eff_max_h, post_clip_max_h) or post_clip_max_h
		end
		if tonumber(eff_max_h) == 0 then
			return {
				nav_rows = nav_rows,
				pinned = pinned,
				scrollable = scrollable,
				reachable = {},
				w = w,
				h = h,
				cap = 0,
				narrow_ultra_short = false,
				summary_only = false,
				hidden_zero = true,
				pin_n = 0,
				extra_waiting = #pinned,
				scroll_cap = 0,
				single_row_budget = false,
			}
		end
		local cap, show_footer = compute_caps(#nav_rows, h, eff_max_h)
		local mh = tonumber(eff_max_h)
		local summary_only = mh == 1 and #nav_rows > 1
		local narrow_ultra_short = (h <= 12 and w <= 42 and #nav_rows > cap)
		local reachable = {}
		local pin_n, extra_waiting, scroll_cap, slot_cap
		if summary_only then
			pin_n = 0
			extra_waiting = #pinned
			scroll_cap = 0
		elseif narrow_ultra_short then
			if mh == 1 then
				pin_n = 0
				extra_waiting = #pinned
				scroll_cap = 0
			else
				slot_cap = math.max(1, cap - 1)
				pin_n = math.min(#pinned, slot_cap)
				extra_waiting = #pinned - pin_n
				scroll_cap = math.max(0, slot_cap - pin_n)
			end
		else
			slot_cap = cap
			pin_n = math.min(#pinned, cap)
			extra_waiting = #pinned - pin_n
			scroll_cap = math.max(0, cap - pin_n)
		end
		if is_focused and slot_cap and scroll_cap == 0 and extra_waiting == 0 and pin_n > 0 and #scrollable > 0 then
			-- while navigating, every waiting row fits but leaves no room to scroll: scroll over all
			-- rows (waiting rows first) so the other tasks stay reachable; unfocused, the waiting
			-- rows stay pinned in view
			local all = {}
			for _, r in ipairs(pinned) do
				all[#all + 1] = r
			end
			for _, r in ipairs(scrollable) do
				all[#all + 1] = r
			end
			scrollable, pin_n, scroll_cap = all, 0, slot_cap
		end
		for i = 1, pin_n do
			reachable[#reachable + 1] = pinned[i]
		end
		if scroll_cap > 0 then
			for i = 1, #scrollable do
				reachable[#reachable + 1] = scrollable[i]
			end
		end
		return {
			nav_rows = nav_rows,
			pinned = pinned,
			scrollable = scrollable,
			reachable = reachable,
			w = w,
			h = h,
			cap = cap,
			narrow_ultra_short = narrow_ultra_short,
			summary_only = summary_only,
			hidden_zero = false,
			pin_n = pin_n,
			extra_waiting = extra_waiting,
			scroll_cap = scroll_cap,
			single_row_budget = (mh == 1),
			no_footer = not show_footer,
		}
	end

	local function render_dock(w, max_h)
		last_max_h = tonumber(max_h)
		if below_hidden then
			if focused then
				set_focus(false)
			end
			return nil
		end
		local st = dock_window_state(w, max_h)
		if #st.nav_rows == 0 then
			selected_id = nil
			if focused then
				set_focus(false)
			end
			return nil
		end
		if st.hidden_zero then
			if focused then
				set_focus(false)
			end
			-- Keep one minimal candidate row registered so priority changes or new waiting approvals
			-- can reclaim space in `render.rs` even after a zero-row post-clip budget.
			if #st.pinned > 0 then
				return render_row(st.pinned[1], st.w, false)
			end
			local summary = mare.text.trunc_width(("  ● %d agents"):format(#st.nav_rows), st.w)
			return ui.Line({ ui.Span(summary):hl("MareDim") })
		end
		reconcile_selection(st.reachable)
		if #st.reachable == 0 and focused then
			set_focus(false)
		end

		if st.summary_only then
			local base = (#st.pinned > 0) and ("  ● %d agents · ! %d waiting"):format(#st.nav_rows, #st.pinned)
				or ("  ● %d agents"):format(#st.nav_rows)
			local hint = " · /agents"
			local raw_summary = mare.text.width(base .. hint) <= st.w and (base .. hint) or base
			local summary = mare.text.trunc_width(raw_summary, st.w)
			local line = ui.Line({ ui.Span(summary):hl("MareDim") })
			return #st.pinned > 0 and ui.Protect(line, 2) or line
		end

		if st.narrow_ultra_short then
			local out = {}
			for i = 1, st.pin_n do
				out[#out + 1] = render_row(st.pinned[i], st.w, focused and st.pinned[i].task.id == selected_id)
			end
			local max_offset = st.scroll_cap > 0 and math.max(0, #st.scrollable - st.scroll_cap) or 0
			scroll_offset = math.max(0, math.min(scroll_offset, max_offset))
			if st.scroll_cap > 0 then
				if focused and selected_id then
					local sidx = find_row_by_id(st.scrollable, selected_id)
					if sidx then
						if sidx <= scroll_offset then
							scroll_offset = sidx - 1
						elseif sidx > scroll_offset + st.scroll_cap then
							scroll_offset = sidx - st.scroll_cap
						end
						scroll_offset = math.max(0, math.min(scroll_offset, max_offset))
					end
				end
				local vis_scroll = math.min(#st.scrollable, scroll_offset + st.scroll_cap)
				for i = scroll_offset + 1, vis_scroll do
					out[#out + 1] =
						render_row(st.scrollable[i], st.w, focused and st.scrollable[i].task.id == selected_id)
				end
			end
			local shown = st.pin_n + math.max(0, math.min(#st.scrollable - scroll_offset, st.scroll_cap))
			local rem = math.max(0, #st.nav_rows - shown)
			local suffix
			if st.extra_waiting > 0 and rem > 0 and st.scroll_cap == 0 then
				suffix = ("! +%d waiting · %d more"):format(st.extra_waiting, rem)
			elseif st.scroll_cap > 0 and rem > 0 then
				suffix = ("↓ %d more"):format(rem)
			elseif rem > 0 then
				suffix = ("%d more"):format(rem)
			end
			local raw_summary = suffix and ("  ● %d agents · %s"):format(#st.nav_rows, suffix)
				or ("  ● %d agents"):format(#st.nav_rows)
			local summary = mare.text.trunc_width(raw_summary, st.w)
			out[#out + 1] = ui.Line({ ui.Span(summary):hl("MareDim") })
			return ui.Lines(out)
		end

		local max_offset = st.scroll_cap > 0 and math.max(0, #st.scrollable - st.scroll_cap) or 0
		scroll_offset = math.max(0, math.min(scroll_offset, max_offset))

		if focused and selected_id and st.scroll_cap > 0 then
			local sidx = find_row_by_id(st.scrollable, selected_id)
			if sidx then
				if sidx <= scroll_offset then
					scroll_offset = sidx - 1
				elseif sidx > scroll_offset + st.scroll_cap then
					scroll_offset = sidx - st.scroll_cap
				end
				scroll_offset = math.max(0, math.min(scroll_offset, max_offset))
			end
		end

		local out = {}
		for i = 1, st.pin_n do
			local r = st.pinned[i]
			out[#out + 1] = render_row(r, st.w, focused and r.task.id == selected_id)
		end
		local vis_scroll = math.min(#st.scrollable, scroll_offset + st.scroll_cap)
		for i = scroll_offset + 1, vis_scroll do
			local r = st.scrollable[i]
			out[#out + 1] = render_row(r, st.w, focused and r.task.id == selected_id)
		end

		local above_n = scroll_offset
		local shown_scroll = math.max(0, vis_scroll - scroll_offset)
		local below_n = math.max(0, #st.scrollable - (scroll_offset + shown_scroll))
		local _, sel_row = find_row_by_id(st.reachable, selected_id)
		local footer = not st.no_footer
				and format_footer_bar(above_n, below_n, st.extra_waiting, sel_row, st.w, st.reachable, st.scroll_cap)
			or nil
		if footer then
			out[#out + 1] = footer
		end
		return ui.Lines(out)
	end

	-- ~100ms leading/trailing coalesced redraw scheduler
	local redraw_ms = DOCK_REDRAW_MS
	local last_draw_clock = -redraw_ms
	local pending_timer = false

	local function do_draw()
		if disposed then
			return
		end
		last_draw_clock = mare.task.clock()
		if ui.connected() then
			ctx.ui:invalidate("tasks")
		end
	end

	local function schedule_draw(opts)
		if disposed or not ui.connected() then
			return
		end
		local immediate = type(opts) == "table" and opts.immediate == true
		if immediate then
			do_draw()
			return
		end
		local elapsed = mare.task.clock() - last_draw_clock
		if elapsed >= redraw_ms and not pending_timer then
			do_draw()
			return
		end
		if pending_timer then
			return
		end
		pending_timer = true
		local wait = math.max(10, redraw_ms - elapsed)
		ctx:spawn(function()
			mare.task.sleep(wait)
			pending_timer = false
			do_draw()
		end)
	end

	local function handle_line_oriented(ev)
		local action = ev and ev.action
		local t = ev and ev.task
		if not t or t.parent_id ~= nil then
			return
		end
		local caps = (mare.ui and mare.ui.caps and mare.ui.caps()) or {}
		if not (ui.connected() and caps.line_oriented == true) then
			return
		end
		local tid = t.task_id
		if action == "started" and not printed_starts[tid] then
			printed_starts[tid] = true
			local line = ("[task] Started %s%s"):format(t.label or tid, t.type and (" [" .. t.type .. "]") or "")
			ui.print(ui.Line({ ui.Span(line):hl("MareDim") }))
		end
	end

	function M.install()
		local layout = mare.o and mare.o.ui and mare.o.ui.layout
		local reg = type(layout) == "table" and type(layout.regions) == "table" and layout.regions["below-editor"]
			or nil
		below_hidden = type(reg) == "table" and reg.hidden == true
		if ui.connected() then
			ctx.ui:widget("tasks", {
				slot = "below-editor",
				order = 200,
				render = render_dock,
			})
			ctx:on("theme/changed", function()
				schedule_draw({ immediate = true })
			end)
			ctx:on("ui/layout-changed", function(ev)
				local b = type(ev) == "table" and type(ev.regions) == "table" and ev.regions["below-editor"] or nil
				below_hidden = type(b) == "table" and b.hidden == true
				last_max_h = type(b) == "table" and tonumber(b.max_height) or nil
				post_clip_max_h = type(b) == "table" and tonumber(b.tasks_max_height) or nil
				if below_hidden and focused then
					set_focus(false)
				end
				schedule_draw({ immediate = true })
			end)
			ctx:on("tasks/dock-blur", function()
				M.unfocus()
			end)
			ctx:on("editor/changed", function()
				M.unfocus()
			end)
		end
		unsub_redraw = store.on_redraw(schedule_draw)
		ctx:on("tasks/changed", handle_line_oriented)
	end

	function M.dispose()
		if disposed then
			return
		end
		if focused then
			focused = false
			if store.set_dock_focused then
				store.set_dock_focused(false)
			end
		end
		disposed = true
		if unsub_redraw then
			unsub_redraw()
			unsub_redraw = nil
		end
	end

	function M.sync_budget(mh, synced)
		if synced or mh ~= nil then
			post_clip_max_h = tonumber(mh)
		end
	end

	function M.focus_down()
		if below_hidden then
			return false
		end
		local st = dock_window_state()
		if #st.reachable == 0 then
			return false
		end
		selected_id = st.reachable[1].task.id
		scroll_offset = 0
		set_focus(true)
		schedule_draw({ immediate = true })
		return true
	end

	function M.unfocus()
		if not focused then
			return false
		end
		set_focus(false)
		schedule_draw({ immediate = true })
		return true
	end

	local function sync_scroll_to_selected(st)
		local sidx = find_row_by_id(st.scrollable, selected_id)
		if sidx and st.scroll_cap > 0 then
			local max_offset = math.max(0, #st.scrollable - st.scroll_cap)
			if sidx <= scroll_offset then
				scroll_offset = sidx - 1
			elseif sidx > scroll_offset + st.scroll_cap then
				scroll_offset = sidx - st.scroll_cap
			end
			scroll_offset = math.max(0, math.min(scroll_offset, max_offset))
		end
	end

	function M.move(delta)
		local st = dock_window_state()
		if not focused or #st.reachable == 0 then
			return false
		end
		local idx = find_row_by_id(st.reachable, selected_id) or 1
		if idx == 1 and delta < 0 then
			set_focus(false)
			schedule_draw({ immediate = true })
			return true
		end
		local next_idx = math.max(1, math.min(#st.reachable, idx + delta))
		selected_id = st.reachable[next_idx].task.id
		sync_scroll_to_selected(st)
		schedule_draw({ immediate = true })
		return true
	end

	function M.toggle()
		local st = dock_window_state()
		if not focused or #st.reachable == 0 then
			return false
		end
		local _, target = find_row_by_id(st.reachable, selected_id)
		if not target then
			selected_id = st.reachable[1].task.id
			sync_scroll_to_selected(st)
			schedule_draw({ immediate = true })
			return true
		end
		if target.has_children then
			collapsed[target.task.id] = not collapsed[target.task.id]
			schedule_draw({ immediate = true })
			return true
		end
		if (target.depth or 0) > 0 and target.task.parent_id then
			local _, parent_row = find_row_by_id(st.nav_rows, target.task.parent_id)
			if parent_row and parent_row.has_children then
				collapsed[parent_row.task.id] = not collapsed[parent_row.task.id]
				local st_after = dock_window_state()
				if find_row_by_id(st_after.reachable, parent_row.task.id) then
					selected_id = parent_row.task.id
				elseif #st_after.reachable > 0 then
					selected_id = st_after.reachable[1].task.id
				end
				sync_scroll_to_selected(st_after)
				schedule_draw({ immediate = true })
				return true
			end
		end
		return false
	end

	function M.collapse()
		local st = dock_window_state()
		if not focused or #st.reachable == 0 then
			return false
		end
		local _, target = find_row_by_id(st.reachable, selected_id)
		if not target then
			selected_id = st.reachable[1].task.id
			sync_scroll_to_selected(st)
			schedule_draw({ immediate = true })
			return true
		end
		if target.has_children then
			if not target.collapsed then
				collapsed[target.task.id] = true
				schedule_draw({ immediate = true })
			end
			return true
		end
		if (target.depth or 0) > 0 and target.task.parent_id then
			local _, parent_row = find_row_by_id(st.nav_rows, target.task.parent_id)
			if parent_row and parent_row.has_children then
				collapsed[parent_row.task.id] = true
				local st_after = dock_window_state()
				if find_row_by_id(st_after.reachable, parent_row.task.id) then
					selected_id = parent_row.task.id
				elseif #st_after.reachable > 0 then
					selected_id = st_after.reachable[1].task.id
				end
				sync_scroll_to_selected(st_after)
				schedule_draw({ immediate = true })
				return true
			end
		end
		return false
	end

	function M.expand()
		local st = dock_window_state()
		if not focused or #st.reachable == 0 then
			return false
		end
		local _, target = find_row_by_id(st.reachable, selected_id)
		if not target then
			selected_id = st.reachable[1].task.id
			sync_scroll_to_selected(st)
			schedule_draw({ immediate = true })
			return true
		end
		if target.has_children and target.collapsed then
			collapsed[target.task.id] = false
			schedule_draw({ immediate = true })
		end
		return true
	end

	function M.restore_focus(target_id)
		if disposed or below_hidden then
			return false
		end
		local st = dock_window_state(nil, nil, true)
		if #st.reachable == 0 then
			selected_id = nil
			scroll_offset = 0
			set_focus(false)
			schedule_draw({ immediate = true })
			return false
		end
		local _, target = find_row_by_id(st.reachable, target_id or selected_id)
		if target then
			selected_id = target.task.id
		else
			selected_id = st.reachable[1].task.id
			scroll_offset = 0
		end
		sync_scroll_to_selected(st)
		set_focus(true)
		schedule_draw({ immediate = true })
		return true
	end

	function M.open_selected()
		if cancelling_pending then
			return true
		end
		local st = dock_window_state()
		if not focused or #st.reachable == 0 then
			return false
		end
		local _, target = find_row_by_id(st.reachable, selected_id)
		if not target then
			set_focus(false)
			schedule_draw({ immediate = true })
			return false
		end
		local id = target.task.id
		set_focus(false)
		schedule_draw({ immediate = true })
		view.open(id, {
			on_back = function(closed_id)
				M.restore_focus(closed_id or id)
			end,
		})
		return true
	end

	function M.cancel_selected()
		if cancelling_pending then
			return true
		end
		local st = dock_window_state()
		if not focused or #st.reachable == 0 then
			return false
		end
		local _, target = find_row_by_id(st.reachable, selected_id)
		if not target then
			set_focus(false)
			schedule_draw({ immediate = true })
			return false
		end
		if not store.can_cancel(target.task) then
			if not store.is_terminal(target.task.status) and not target.task._cancelling then
				ui.notify(("Task %q cannot be stopped"):format(target.task.label or target.task.id), "warning")
			end
			return true
		end
		local id = target.task.id
		cancelling_pending = true
		ctx:spawn(function()
			local ok, err = pcall(view.cancel, id)
			cancelling_pending = false
			if not ok then
				error(err, 0)
			end
		end)
		return true
	end

	return M
end
