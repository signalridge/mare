-- ui.tool_output: the live output preview of a running tool call: a bounded tail window,
-- flushed into the call's block, cancelled once the call finishes; part of the `ui` plugin,
-- constructed by ui.transcript.
return function(deps)
	local cfg, U, bash_node, tool_node = deps.cfg, deps.U, deps.bash_node, deps.tool_node

	-- Bounded live preview window: collapsed live tool previews only display `preview_lines`
	-- rows, so copying/sanitizing/wrapping multi-MB output every 100ms stalls the UI thread.
	local LIVE_TAIL_MAX_BYTES = 8192
	local function live_tail_lines()
		return math.max(8, (cfg.preview_lines or 2) + 6)
	end
	local function slice_tail(s, max_lines, max_bytes)
		if type(s) ~= "string" or s == "" then
			return ""
		end
		local truncated = #s > max_bytes
		local win = truncated and string.sub(s, -max_bytes) or s
		local scan_end = string.byte(win, -1) == 10 and (#win - 1) or #win
		local lines, start = 0, 1
		for i = scan_end, 1, -1 do
			if string.byte(win, i) == 10 then
				lines = lines + 1
				if lines >= max_lines then
					start = i + 1
					break
				end
			end
		end
		if start == 1 and truncated then
			while start <= #win do
				local b = string.byte(win, start)
				if b < 128 or b >= 192 then
					break
				end
				start = start + 1
			end
		end
		return start > 1 and string.sub(win, start) or win
	end

	local function cancel_tool_flush(t)
		if not t then
			return
		end
		t.done = true
		t.pending_flush = false
		t.pending_partial = nil
		t.flush_gen = (t.flush_gen or 0) + 1
	end

	local function flush_tool_output(t)
		if not t or t.done or t.item then
			return
		end
		t.last = mare.task.clock()
		local raw_out
		if t.pending_partial ~= nil then
			raw_out = slice_tail(t.pending_partial, live_tail_lines(), LIVE_TAIL_MAX_BYTES)
			t.pending_partial = nil
		elseif t.output_buf then
			raw_out = t.output_buf:tail(live_tail_lines(), LIVE_TAIL_MAX_BYTES)
		else
			return
		end
		local out = string.gsub(mare.text.sanitize(raw_out), "%s+$", "")
		local node = t.call.name == "bash" and bash_node(t.call, nil, false, out) or tool_node(t.call, nil, false, out)
		U.update(t.id, { node = node })
	end

	return { cancel_tool_flush = cancel_tool_flush, flush_tool_output = flush_tool_output }
end
