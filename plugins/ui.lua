-- ui: default Lua-side UI. Turns agent events into transcript blocks using the overridable
-- components in mare.ui (UserMessage, AssistantMessage, Thinking, ToolCall, Notice, Status,
-- Editor), provides the `ui` service (widgets, status segments, keys — cleaned up on dispose)
-- and routes editor input. The core decides *how* to draw; this plugin decides *what*.
--
-- Components are looked up at call time, so user overrides in init.lua always apply. They run
-- at message start/finish and on invalidate; streamed text is drawn by the core.

return {
	name = "ui",
	provide = { "ui" },
	optional = { "agent", "tools", "llm", "session" },
	config = {},
	apply = function(ctx)
		local U = mare.ui
		local widgets = {} -- id -> def

		local service = {}

		--- widget(id, {slot="above-editor"|"below-editor", order=, render=function(width) -> node})
		function service.widget(_, caller, id, def)
			widgets[id] = def
			def.draw = function()
				local ok, node = pcall(def.render, U.width())
				if ok then
					U.set_widget(id, def.slot, node, def.order)
				else
					ctx:log("warn", "widget " .. id .. ": " .. tostring(node))
				end
			end
			def.draw()
			caller:on_dispose(function()
				if widgets[id] == def then
					widgets[id] = nil
					U.set_widget(id, def.slot, nil)
				end
			end)
		end

		-- status bar = mare.ui.Status (children_add / children_remove); redraw pushes it to the core
		local function redraw_status()
			local ok, left, right = pcall(U.Status.render, U.Status)
			if ok then
				U.set_status("left", "left", left, 0)
				U.set_status("right", "right", right, 0)
			end
		end
		U.Status._redraw = redraw_status

		--- status(id, {align="left"|"right", order=, render=function() -> node}) — a Status child
		local status_ids = {}
		function service.status(_, caller, id, def)
			local side = def.align == "right" and U.Status.RIGHT or U.Status.LEFT
			if status_ids[id] then
				U.Status:children_remove(status_ids[id].cid)
			end
			local cid = U.Status:children_add(function()
				return def.render(U.width())
			end, def.order or 1000, side)
			status_ids[id] = { cid = cid, def = def }
			caller:on_dispose(function()
				if status_ids[id] and status_ids[id].cid == cid then
					U.Status:children_remove(cid)
					status_ids[id] = nil
				end
			end)
		end

		--- invalidate(id): re-run render() once and cache the result in the core
		function service.invalidate(_, _, id)
			if widgets[id] then
				widgets[id].draw()
			elseif status_ids[id] then
				redraw_status()
			end
		end

		--- key(key, fn, description) — a plugin-scoped binding; disposing the plugin restores
		--- whatever the key was bound to before (e.g. the user's init.lua binding)
		function service.key(_, caller, key, fn, desc)
			local h = mare.keymap.set("editor", key, fn, { desc = desc })
			caller:on_dispose(function()
				mare.keymap._remove(h)
			end)
		end

		--- renderer(kind, r) — plugin-scoped mare.ui.renderer
		function service.renderer(_, caller, kind, r)
			local remove = U.renderer(kind, r)
			caller:on_dispose(remove)
		end

		--- style(name, spec) — plugin-scoped mare.ui.style; the previous value returns on dispose
		function service.style(_, caller, name, spec)
			local prev = U.style(name)
			U.style(name, spec)
			caller:on_dispose(function()
				(U._raw_style or U.style)(name, prev)
				U._style_overrides[name] = nil
			end)
		end

		-- passthrough helpers (dynamic lookup: replaced mare.ui.select etc. are honoured)
		for _, k in ipairs({
			"notify",
			"select",
			"input",
			"confirm",
			"overlay",
			"print",
			"set_editor",
			"working",
			"width",
		}) do
			service[k] = function(_, _, ...)
				return U[k](...)
			end
		end

		ctx:provide("ui", service)

		local function redraw_all()
			for _, d in pairs(widgets) do
				d.draw()
			end
			redraw_status()
		end
		ctx:on("ui/resize", redraw_all)
		ctx:on("kernel/reloaded", redraw_all)

		-- Lua functions bound with mare.keymap.set
		ctx:on("key/press", function(ev)
			local fn = mare.keymap._fns[ev.action]
			if fn then
				local ok, err = pcall(fn)
				if not ok then
					U.notify("keymap: " .. tostring(err), "error")
				end
			end
		end)
		-- mare.setup { keys = { ["<C-o>"] = "transcript" } } shorthand
		for key, action in pairs(mare.config.keys or {}) do
			if action == false or action == "none" then
				mare.keymap.del("editor", key)
			else
				mare.keymap.set("editor", key, action)
			end
		end

		if not U.connected() then
			return
		end
		U.Editor:apply()

		---------------------------------------------------------------------------
		-- transcript rendering
		---------------------------------------------------------------------------
		local cur = { text = nil, thinking = nil, thinking_start = 0, tools = {}, out_chars = 0, last_working = 0 }

		local function user_text(m)
			local parts = {}
			for _, b in ipairs(m.content or {}) do
				if b.type == "text" then
					parts[#parts + 1] = b.text
				elseif b.type == "image" then
					parts[#parts + 1] = "[image]"
				end
			end
			return table.concat(parts, "\n")
		end

		local tool_node -- forward declaration (defined below)

		-- Consecutive successful read-only tool calls (read, ls, grep, …) collapse into one group
		-- in scrollback ("● Read 3 files"); the expanded view (Ctrl+T) keeps every call.
		local group = nil -- { id, items = { {call, res} } }
		local function close_group()
			if group then
				U.finish(group.id)
				group = nil
			end
		end
		local function group_node(expanded)
			if expanded then
				local nodes = {}
				for _, it in ipairs(group.items) do
					nodes[#nodes + 1] = tool_node(it.call, it.res, true)
				end
				return ui.Lines(nodes)
			end
			local counts, order, names = {}, {}, {}
			for _, it in ipairs(group.items) do
				local n = it.call.name
				if not counts[n] then
					order[#order + 1] = n
					counts[n] = 0
				end
				counts[n] = counts[n] + 1
				local a = it.call.arguments or {}
				local label = a.path or a.pattern or a.query
				if label then
					names[#names + 1] = tostring(label)
				end
			end
			local parts = {}
			for _, n in ipairs(order) do
				local c = counts[n]
				if n == "read" then
					parts[#parts + 1] = ("Read %d file%s"):format(c, c > 1 and "s" or "")
				elseif n == "ls" then
					parts[#parts + 1] = ("Listed %d director%s"):format(c, c > 1 and "ies" or "y")
				else
					parts[#parts + 1] = ("%s ×%d"):format(n, c)
				end
			end
			return ui.Lines({
				ui.Line({ ui.Span("● "):hl("MareToolOk"), ui.Span(table.concat(parts, ", ")):hl("MareToolName") }),
				U.ToolCall:body(ui.Paragraph(ui.Line({ ui.Span(table.concat(names, ", ")):hl("MareToolResult") }))),
			})
		end

		local function push_done(kind, t)
			close_group()
			U.finish(U.push(kind, t))
		end

		local function push_user(text)
			push_done("user", { node = U.UserMessage:render(text) })
		end

		local function finish_thinking()
			if not cur.thinking then
				return
			end
			local secs = (mare.task.clock() - cur.thinking_start) / 1000
			U.update(cur.thinking.id, {
				node = U.Thinking:render(cur.thinking.text, secs),
				expanded = U.Thinking:expanded(cur.thinking.text, secs),
			})
			U.finish(cur.thinking.id)
			cur.thinking = nil
		end

		local function finish_text()
			if not cur.text then
				return
			end
			local r = U._renderers["message:assistant"]
			local render = (r and r.compact) or U.AssistantMessage.render
			if render then
				local ok, node = pcall(render, U.AssistantMessage, cur.text.text)
				if ok and node then
					U.update(cur.text.id, { node = node })
				end
			end
			U.finish(cur.text.id)
			cur.text = nil
		end

		local function working(label)
			local tokens = cur.out_chars // 4
			U.working(
				label,
				tokens > 0
						and ("↓ %s tokens"):format(
							tokens >= 1000 and ("%.1fk"):format(tokens / 1000) or tostring(tokens)
						)
					or nil
			)
		end

		local function tool_def(name)
			return ctx.tools and ctx.tools:get(name)
		end

		local function summary_of(call)
			local d = tool_def(call.name)
			if d and d.summary then
				local ok, s = pcall(d.summary, call.arguments or {})
				if ok and s then
					return s
				end
			end
			local args = call.arguments and mare.json.encode(call.arguments) or ""
			return ("%s(%s)"):format(call.name, mare.text.trunc_width(args, 60))
		end

		local function result_text(res)
			if type(res.content) == "string" then
				return res.content
			end
			local parts = {}
			for _, b in ipairs(res.content or {}) do
				if b.type == "text" then
					parts[#parts + 1] = b.text
				end
			end
			return table.concat(parts, "\n")
		end

		tool_node = function(call, res, expanded, live)
			local info = { summary = summary_of(call), tool = tool_def(call.name), live = live }
			if res then
				info.text = result_text(res)
			end
			local ok, node = pcall(U.ToolCall.render, U.ToolCall, call, res, expanded, info)
			if ok then
				return node
			end
			return ui.Line({
				ui.Span("● " .. info.summary .. "  (render error: " .. tostring(node) .. ")"):hl("MareError"),
			})
		end

		ctx:on("agent/start", function()
			cur.out_chars = 0
			working("Thinking")
		end)

		ctx:on("agent/message", function(ev)
			local m = ev.message
			if m.role == "user" and m.shell then
				-- `!cmd` output: already shown by shell-mode
			elseif m.role == "user" then
				push_user(user_text(m))
			elseif m.role == "assistant" then
				finish_thinking()
				finish_text()
				if m.stop_reason == "error" then
					push_done("error", { node = U.Notice:render(m.error or "error", "error") })
				elseif m.stop_reason == "aborted" then
					push_done("info", {
						node = ui.Line({
							ui.Span("  ⎿  "):hl("MareToolGutter"),
							ui.Span("Interrupted"):hl("MareWarning"),
						}),
					})
				end
			end
		end)

		-- agent/stream arrives in chunks (the agent coalesces deltas), not per token
		ctx:on("agent/stream", function(ev)
			if ev.type == "text_delta" then
				finish_thinking()
				if not cur.text then
					close_group()
					cur.text = { id = U.push("assistant", { markdown = "" }), text = "" }
				end
				cur.text.text = cur.text.text .. ev.delta
				U.append(cur.text.id, ev.delta)
				cur.out_chars = cur.out_chars + #ev.delta
			elseif ev.type == "thinking_delta" then
				if not cur.thinking then
					close_group()
					cur.thinking_start = mare.task.clock()
					cur.thinking = { id = U.push("thinking", { markdown = "" }), text = "" }
				end
				cur.thinking.text = cur.thinking.text .. ev.delta
				U.append(cur.thinking.id, ev.delta)
				cur.out_chars = cur.out_chars + #ev.delta
			elseif ev.type == "tool_call_start" then
				finish_thinking()
				finish_text()
			elseif ev.type == "tool_call_delta" then
				cur.out_chars = cur.out_chars + #(ev.delta or "")
			end
			local now = mare.task.clock()
			if now - cur.last_working > 250 then
				cur.last_working = now
				working(cur.thinking and "Thinking" or "Responding")
			end
		end)

		ctx:on("agent/tool-start", function(ev)
			local call = ev.call
			if not (ctx.tools and ctx.tools:readonly(call.name)) then
				close_group()
			end
			local id = U.push("tool", { node = tool_node(call, nil, false) })
			cur.tools[call.id] = { id = id, call = call, last = 0 }
			working("Running " .. call.name)
		end)

		ctx:on("agent/tool-update", function(ev)
			local t = cur.tools[ev.call.id]
			if not t or not ev.partial or not ev.partial.output then
				return
			end
			-- live output at most ~10 times per second
			local now = mare.task.clock()
			if now - t.last < 100 then
				return
			end
			t.last = now
			local out = string.gsub(mare.text.sanitize(ev.partial.output), "%s+$", "")
			U.update(t.id, { node = tool_node(t.call, nil, false, out) })
		end)

		ctx:on("agent/tool-end", function(ev)
			local call, res = ev.call, ev.result
			local t = cur.tools[call.id]
			if not t then
				return
			end
			cur.tools[call.id] = nil
			if ctx.tools and ctx.tools:readonly(call.name) and not res.is_error then
				if group then
					U.remove(t.id)
				else
					group = { id = t.id, items = {} }
				end
				table.insert(group.items, { call = call, res = res })
				U.update(group.id, { node = group_node(false), expanded = group_node(true) })
			else
				U.update(t.id, { node = tool_node(call, res, false), expanded = tool_node(call, res, true) })
				U.finish(t.id)
			end
			working("Thinking")
		end)

		ctx:on("agent/end", function(res)
			finish_thinking()
			finish_text()
			close_group()
			U.working(nil)
			for _, t in pairs(cur.tools) do
				U.finish(t.id)
			end
			cur.tools = {}
			if res and res.error and res.error ~= "aborted" then
				local shown = false
				for _, m in ipairs(res.messages or {}) do
					if m.stop_reason == "error" then
						shown = true
					end
				end
				if not shown then
					push_done("error", { node = U.Notice:render(tostring(res.error), "error") })
				end
			end
		end)

		ctx:on("llm/retry", function(ev)
			if ev.reset then
				-- the partial answer is discarded and the request re-sent: drop what was streamed
				if cur.text then
					U.remove(cur.text.id)
					cur.text = nil
				end
				if cur.thinking then
					U.remove(cur.thinking.id)
					cur.thinking = nil
				end
			end
			U.notify(("Retrying (%d) in %.0fs: %s"):format(ev.attempt, ev.delay_ms / 1000, ev.error), "warning")
		end)
		ctx:on("agent/notice", function(ev)
			U.notify(ev.message or ev.text or tostring(ev), ev.level or "warning")
		end)
		ctx:on("kernel/error", function(ev)
			U.notify(ev.message, "error")
		end)

		-- replay history after resume / tree navigation
		ctx:on("session/loaded", function(ev)
			U.clear()
			local title = ev.name and ("Resumed: " .. ev.name)
				or (ev.navigated and "Moved to branch" or "Resumed session")
			push_done("info", { node = ui.Line({ ui.Span("⎯ " .. title .. " ⎯"):hl("MareDim") }) })
			local pending = {}
			for _, m in ipairs(ev.messages or {}) do
				if m.role == "user" then
					if m.compaction then
						push_done("info", {
							node = ui.Line({ ui.Span("✻ Conversation compacted"):hl("MareDim") }),
							expanded = ui.Markdown(m.summary or user_text(m)),
						})
					else
						push_user(user_text(m))
					end
				elseif m.role == "assistant" then
					for _, b in ipairs(m.content or {}) do
						if b.type == "text" and b.text ~= "" then
							local render = U.AssistantMessage.render
							local node = render and render(U.AssistantMessage, b.text) or nil
							push_done("assistant", node and { node = node } or { markdown = b.text })
						elseif b.type == "tool_call" then
							pending[b.id] = b
						end
					end
				elseif m.role == "tool_result" then
					local call = pending[m.tool_call_id] or { name = m.tool_name, arguments = {} }
					local res = { content = m.content, is_error = m.is_error, details = m.details }
					push_done("tool", { node = tool_node(call, res, false), expanded = tool_node(call, res, true) })
				end
			end
		end)

		ctx:on("session/new", function()
			push_done("info", { node = ui.Line({ ui.Span("⎯ New session ⎯"):hl("MareDim") }) })
		end)

		---------------------------------------------------------------------------
		-- input routing (runs after commands, priority -100)
		---------------------------------------------------------------------------
		local function queued(label, text)
			push_done("info", {
				node = ui.Line({
					ui.Span("  ↳ " .. label .. ": "):hl("MareDim"),
					ui.Span(mare.text.trunc_width(text, 60)):hl("MareMuted"),
				}),
			})
		end

		ctx:on("input/submit", function(ev)
			if ev.handled or not ctx.agent then
				return
			end
			local text = ev.text
			if string.match(text, "^%s*$") and not (ev.images and #ev.images > 0) then
				return
			end
			if ctx.agent:busy() then
				ctx.agent:steer(text, { images = ev.images })
				queued("queued", text)
				return
			end
			ctx:spawn(function()
				ctx.agent:prompt(text, { images = ev.images })
			end)
		end, { priority = -100 })

		ctx:on("input/follow-up", function(ev)
			if not ctx.agent then
				return
			end
			if ctx.agent:busy() then
				ctx.agent:follow_up(ev.text, { images = ev.images })
				queued("follow-up", ev.text)
			else
				ctx:spawn(function()
					ctx.agent:prompt(ev.text, { images = ev.images })
				end)
			end
		end)

		ctx:on("key/interrupt", function()
			if ctx.agent and ctx.agent:busy() then
				ctx.agent:abort()
			end
		end)

		-- welcome line
		ctx:on("app/ready", function()
			local m = ctx.llm and ctx.llm:current()
			local home = mare.fs.home or "~"
			local cwd = mare.cwd
			if string.sub(cwd, 1, #home) == home then
				cwd = "~" .. string.sub(cwd, #home + 1)
			end
			push_done("info", {
				node = ui.Lines({
					ui.Line({
						ui.Span("✻ "):hl("MareAccent"),
						ui.Span("mare"):bold(),
						ui.Span(" " .. mare.version):hl("MareDim"),
						ui.Span("  " .. cwd):hl("MareMuted"),
					}),
					ui.Line({
						ui.Span(m and ("  " .. m.ref) or "  no model configured — /login to get started")
							:hl("MareDim"),
						ui.Span("   /help for commands · ctrl+t transcript"):hl("MareSubtle"),
					}),
					ui.Gap(),
				}),
			})
			redraw_status()
		end, { priority = 50 })
	end,
}
