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
	config = {
		-- compact view (Ctrl+O toggles): lines of command / output shown per tool call
		preview_lines = 2,
		-- an exploration group keeps this many merged lines; older ones become "N earlier"
		group_lines = 4,
		working_interval_ms = 250, -- status "Thinking/Responding" refresh while streaming
		tool_update_interval_ms = 100, -- live tool output refresh
		double_esc_ms = 600, -- Esc Esc window (the /undo picker when idle)
		-- rows the widget area may use (render's max_height): this share of the terminal height,
		-- minus the input box and status bar
		widget_area_ratio = 0.5,
		widget_reserved_rows = 4,
	},
	apply = function(ctx, cfg)
		local U = mare.ui
		U.ToolCall.preview_lines = cfg.preview_lines
		local widgets = {} -- id -> def

		local service = {}

		--- rows currently available to the widget area (re-evaluated on every draw / resize)
		local function widget_max_height()
			local h = U.height()
			return math.max(1, math.floor(h * cfg.widget_area_ratio) - cfg.widget_reserved_rows)
		end

		--- widget(id, {slot="above-editor"|"below-editor", order=,
		---              render=function(width, max_height) -> node})
		function service.widget(_, caller, id, def)
			widgets[id] = def
			def.draw = function()
				local ok, node = pcall(def.render, U.width(), widget_max_height())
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
		U.Status.set_redraw(redraw_status)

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
				mare.keymap.remove(h)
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
				U.reset_style(name, prev)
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

		-- interface shell options (SPEC §6.3.1): border charset and icon set
		local function apply_shell()
			local o = mare.o or mare.config or {}
			U.set_border(o.border or "rounded")
			local icons = o.icons
			if icons == nil or icons == "auto" then
				icons = U.detect_icons()
			end
			U.set_icons(icons)
			-- Markdown glyphs / line numbers and ambiguous-width characters (SPEC §6.5.3)
			U.set_markdown(o.markdown or {})
			U.set_ambiwidth(o.ambiwidth or "single")
			-- no spinner animation: a static marker and static status text (SPEC §6.5)
			U.flag("reduce_motion", o.reduce_motion == true)
			redraw_all()
		end
		apply_shell()
		local SHELL_OPTS = { border = true, icons = true, markdown = true, ambiwidth = true, reduce_motion = true }
		ctx:on("option/changed", function(ev)
			if SHELL_OPTS[ev.name] then
				apply_shell()
			end
		end)
		ctx:on("kernel/reloaded", redraw_all)
		-- the capability table arrives after the first frame: a terminal that draws emoji one
		-- cell wide (`emoji_wide = false`) gets the ASCII icons when icons = "auto"
		ctx:on("ui/caps", function(caps)
			local o = mare.o or mare.config or {}
			if (o.icons == nil or o.icons == "auto") and type(caps) == "table" then
				local icons = U.detect_icons(caps)
				if icons ~= U.icon_set() then
					U.set_icons(icons)
					redraw_all()
				end
			end
		end)

		-- Lua functions bound with mare.keymap.set
		ctx:on("key/press", function(ev)
			local fn = mare.keymap.callback(ev.action)
			if fn then
				local ok, err = pcall(fn)
				if not ok then
					U.notify("keymap: " .. tostring(err), "error")
				end
			end
		end)
		-- mare.setup { keys = { ["<C-o>"] = "transcript" } } shorthand. Two spellings of one key
		-- with different actions ("<C-o>" and "ctrl+o") are ambiguous — Lua tables have no order,
		-- so which one won would be random: an error at load, and neither is bound (SPEC §8.1)
		local by_key, names = {}, {}
		for key, action in pairs(mare.config.keys or {}) do
			local k = U.normalize_key(key)
			by_key[k] = by_key[k] or {}
			table.insert(by_key[k], { key = key, action = action })
		end
		for k in pairs(by_key) do
			names[#names + 1] = k
		end
		table.sort(names)
		for _, k in ipairs(names) do
			local list = by_key[k]
			local actions = {}
			for _, e in ipairs(list) do
				actions[tostring(e.action)] = true
			end
			if next(actions, next(actions)) ~= nil then
				local spell = {}
				for _, e in ipairs(list) do
					spell[#spell + 1] = ("%s = %s"):format(e.key, tostring(e.action))
				end
				table.sort(spell)
				local msg = ("ambiguous key binding in `keys`: %s are the same key — neither is bound"):format(
					table.concat(spell, ", ")
				)
				ctx:log("error", msg)
				U.notify(msg, "error")
			else
				local action = list[1].action
				if action == false or action == "none" then
					mare.keymap.del("editor", list[1].key)
				else
					mare.keymap.set("editor", list[1].key, action)
				end
			end
		end

		if not U.connected() then
			return
		end
		-- prompt symbol (SPEC §6.3.2): ❯ in accent by default, mare.o.prompt overrides
		local function apply_prompt()
			local p = (mare.o or mare.config or {}).prompt
			if type(p) == "string" and p ~= "" then
				U.Editor.prompt = p:sub(-1) == " " and p or (p .. " ")
			end
			U.Editor:apply()
		end
		apply_prompt()
		ctx:on("option/changed", function(ev)
			if ev.name == "prompt" then
				apply_prompt()
			end
		end)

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
		local result_text -- forward declaration (defined below)

		-- Exploration grouping (Codex tui/src/exec_cell/render.rs + shell-command parse_command.rs):
		-- each call is classified Read / ListFiles / Search / Unknown; consecutive non-Unknown calls
		-- form one group shown as "Exploring" while running and "Explored" when done. Ctrl+T keeps
		-- every call.
		local function first_arg(words, from)
			for i = from or 2, #words do
				local w = words[i]
				if not string.find(w, "^%-") then
					return w, i
				end
			end
			return nil
		end
		local function classify(call)
			local a = call.arguments or {}
			local n = call.name
			if n == "read" then
				return "Read", a.path
			elseif n == "ls" then
				return "ListFiles", a.path or "."
			elseif n == "grep" or n == "search" or n == "rg" then
				return "Search", a.pattern or a.query
			elseif n == "find" or n == "glob" or n == "fd" then
				return "ListFiles", a.pattern or a.path
			elseif n ~= "bash" then
				return "Unknown"
			end
			local cmd = a.command or ""
			-- ignore a leading `cd dir &&` and anything after a pipe into head/tail/wc
			cmd = string.gsub(cmd, "^%s*cd%s+[^;&|]+%s*&&%s*", "")
			cmd = string.gsub(cmd, "%s*|%s*(head|tail|wc)[^|]*$", "")
			if string.find(cmd, "[;&|><`$]") then
				return "Unknown"
			end
			local words = {}
			for w in string.gmatch(cmd, "%S+") do
				words[#words + 1] = (string.gsub(w, "^['\"](.*)['\"]$", "%1"))
			end
			local p = words[1]
			if not p then
				return "Unknown"
			end
			if p == "cat" or p == "head" or p == "tail" or p == "less" or p == "bat" or p == "nl" then
				return "Read", words[#words]
			elseif p == "sed" and table.find(words, "-n") then
				return "Read", words[#words]
			elseif p == "ls" or p == "tree" or p == "eza" or p == "exa" or p == "fd" or p == "find" then
				return "ListFiles", first_arg(words) or "."
			elseif p == "rg" and table.find(words, "--files") then
				return "ListFiles", first_arg(words) or "."
			elseif p == "rg" or p == "grep" or p == "ag" or p == "ack" then
				local q, i = first_arg(words)
				return "Search", q and (q .. ((words[(i or 0) + 1] and (" in " .. words[i + 1])) or "")) or nil
			elseif p == "git" and words[2] == "grep" then
				return "Search", first_arg(words, 3)
			end
			return "Unknown"
		end

		--- " (exit N)" for a failed command (Kimi shows the exit code in red; Codex "✗ (N)"),
		--- " (failed)" for any other failed call, "" otherwise
		local function failure_note(res)
			if not (res and res.is_error) then
				return ""
			end
			local code = type(res.details) == "table" and tonumber(res.details.code) or nil
			if code and code ~= 0 then
				return (" (exit %d)"):format(code)
			end
			return " (failed)"
		end

		local group = nil -- { id, items = { {call, res, kind, label} } }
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
			local running, failed = false, false
			for _, it in ipairs(group.items) do
				if not it.res then
					running = true
				elseif it.res.is_error then
					failed = true
				end
			end
			-- merge consecutive calls of the same kind into one line ("Read a.rs, b.rs")
			local lines, prev = {}, nil
			local verbs = { Read = "Read", ListFiles = "List", Search = "Search" }
			for _, it in ipairs(group.items) do
				local label = it.label and tostring(it.label) or it.call.name
				local note = failure_note(it.res)
				if note ~= "" then
					-- a failed call gets a line of its own, in the error style, with its exit code
					prev = nil
					lines[#lines + 1] = { kind = it.kind, labels = { label }, note = note }
				elseif prev and prev.kind == it.kind and it.kind == "Read" then
					prev.labels[#prev.labels + 1] = label
				else
					prev = { kind = it.kind, labels = { label } }
					lines[#lines + 1] = prev
				end
			end
			local body = {}
			local hidden = math.max(0, #lines - cfg.group_lines)
			if hidden > 0 then
				local rest = {}
				for i = hidden + 1, #lines do
					rest[#rest + 1] = lines[i]
				end
				lines = rest
			end
			for i, l in ipairs(lines) do
				body[#body + 1] = ui.Line({
					ui.Span(i == 1 and "  └ " or "    "):hl("MareToolGutter"),
					ui.Span(verbs[l.kind] .. " "):hl(l.note and "MareError" or "MareToolName"),
					ui.Span(table.concat(l.labels, ", ")):hl(l.note and "MareError" or "MareToolArgs"),
					ui.Span(l.note or ""):hl("MareError"),
				})
			end
			local head = running and ui.Spinner({ ui.Span("Exploring"):hl("MareToolName") })
				or ui.Line({
					ui.Span("● "):hl(failed and "MareToolError" or "MareToolOk"),
					ui.Span("Explored"):hl("MareToolName"),
				})
			if hidden > 0 then
				table.insert(body, 1, ui.Line({ ui.Span(("    … %d earlier"):format(hidden)):hl("MareDim") }))
			end
			table.insert(body, 1, head)
			return ui.Lines(body)
		end

		--- single command (Codex): "Running cmd" → "Ran cmd", wrapped lines prefixed "  │ ",
		--- output clipped to its last lines with a "… N more lines" hint above them (ctrl+o / ctrl+t
		--- show everything); a failed command has the error style and its exit code
		local function bash_node(call, res, expanded, live)
			local cmd = (call.arguments or {}).command or ""
			local cmd_lines = {}
			for l in string.gmatch(cmd .. "\n", "(.-)\n") do
				cmd_lines[#cmd_lines + 1] = l
			end
			local state = res == nil and "running" or (res.is_error and "error" or "ok")
			local head_spans =
				{ ui.Span(state == "running" and "Running " or "Ran "):hl("MareToolName"), ui.Span(cmd_lines[1] or "") }
			if state == "error" then
				head_spans[#head_spans + 1] = ui.Span(failure_note(res)):hl("MareError")
			end
			local out = {}
			out[1] = state == "running" and ui.Spinner(head_spans)
				or ui.Line({
					ui.Span("● "):hl(state == "error" and "MareToolError" or "MareToolOk"),
					table.unpack(head_spans),
				})
			local max_cmd = expanded and #cmd_lines or math.min(#cmd_lines, cfg.preview_lines)
			for i = 2, max_cmd do
				out[#out + 1] = ui.Line({ ui.Span("  │ "):hl("MareToolGutter"), ui.Span(cmd_lines[i]) })
			end
			if max_cmd < #cmd_lines then
				out[#out + 1] = ui.Line({
					ui.Span("  │ "):hl("MareToolGutter"),
					ui.Span(
						("… %d more line%s (ctrl+o to expand)"):format(
							#cmd_lines - max_cmd,
							#cmd_lines - max_cmd == 1 and "" or "s"
						)
					):hl("MareDim"),
				})
			end
			local text = live or (res and result_text(res)) or ""
			text = string.gsub(mare.text.sanitize(text), "%s+$", "")
			if text ~= "" then
				local para =
					ui.Paragraph(ui.Line({ ui.Span(text):hl(state == "error" and "MareError" or "MareToolResult") }))
				-- the last lines, not the first (Codex): the end of a command's output is what tells
				-- how it went
				out[#out + 1] = U.ToolCall:body(expanded and para or ui.Clip(para, cfg.preview_lines, true))
			elseif res then
				out[#out + 1] = U.ToolCall:body(ui.Line({ ui.Span("(no output)"):hl("MareDim") }))
			end
			return ui.Lines(out)
		end

		local function push_done(kind, t)
			close_group()
			U.finish(U.push(kind, t))
		end

		-- "⎿ Interrupted" already shown for the turn the next `<turn_aborted>` marker ends
		local interrupted_shown = false

		local function push_user(text)
			interrupted_shown = false
			push_done("user", { node = U.UserMessage:render(text) })
		end

		--- "⎿ Interrupted" under what the interrupted turn left (live and replayed alike)
		local function push_interrupted()
			interrupted_shown = true
			push_done("info", {
				node = ui.Line({
					ui.Span("  ⎿  "):hl("MareToolGutter"),
					ui.Span("Interrupted"):hl("MareWarning"),
				}),
			})
		end

		--- `!cmd` as the model sees it (shell-mode's `<bash command="…" exit_code="N">` message,
		--- appended or steered) → command, exit code, output; nil for any other text
		local function parse_shell(text)
			local cmd, code, body =
				string.match(text or "", '^<bash command="(.-)" exit_code="(%-?%d+)">\n?(.-)\n?</bash>%s*$')
			if not cmd then
				return nil
			end
			return (string.gsub(cmd, "&quot;", '"')), tonumber(code), body
		end

		--- a replayed `!cmd`: "! cmd" with its output hanging below, the way shell-mode showed it
		--- live — never the raw tag (SPEC §6.8.1: no internal markers on screen)
		local function push_shell(cmd, code, body)
			local head = ui.Line({
				ui.Span("! "):hl(code == 0 and "MareAccent" or "MareError"),
				ui.Span(cmd):hl("MareToolName"),
			})
			local text = string.gsub(body or "", "%s+$", "")
			if text == "" then
				text = "(no output)"
			end
			local function node(expanded)
				local b = U.ToolCall:result_text(text, code ~= 0, true)
				if not expanded then
					b = ui.Clip(b, cfg.preview_lines)
				end
				return ui.Lines({ head, U.ToolCall:body(b) })
			end
			push_done("tool", { node = node(false), expanded = node(true) })
		end

		--- a user-role message that isn't the user's prompt, shown as a notice: its first line
		--- (a finished background job, …). The interrupt marker (`<turn_aborted>`, for the model
		--- only) never shows its text: it reads "Interrupted", unless the answer it follows
		--- already does (a turn stopped mid-tool or before any reply has no such answer).
		local function push_notification(m)
			if m.turn_aborted then
				if not interrupted_shown then
					push_interrupted()
				end
				interrupted_shown = false
				return
			end
			local first = string.match(user_text(m) or "", "^[^\n]*") or ""
			push_done("info", { node = U.Notice:render(first, "info") })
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
			local r = U.get_renderer("message:assistant")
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

		result_text = function(res)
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

		--- an error for the screen: no mlua "runtime error: " prefix and no stack traceback (a
		--- dozen lines of plugin internals for an unreachable proxy)
		local function clean_error(e)
			e = tostring(e)
			e = string.match(e, "^(.-)%s*stack traceback:") or e
			while string.find(e, "^runtime error: ") do
				e = string.sub(e, 16)
			end
			return (string.gsub(e, "%s+$", ""))
		end

		ctx:on("agent/start", function(ev)
			interrupted_shown = false
			-- the user's prompt, given back to the input box if it isn't sent
			cur.prompt = type(ev) == "table" and not ev.source and ev.text or nil
			cur.out_chars = 0
			cur.started = mare.task.now()
			working("Thinking")
		end)

		ctx:on("agent/message", function(ev)
			local m = ev.message
			if m.role == "user" and (m.shell or parse_shell(user_text(m))) then
				-- `!cmd` output (appended, or steered into a running turn): shell-mode showed it
			elseif m.role == "user" and (m.notification or m.turn_aborted) then
				push_notification(m)
			elseif m.role == "user" then
				push_user(user_text(m))
			elseif m.role == "assistant" then
				finish_thinking()
				finish_text()
				if m.stop_reason == "error" then
					push_done("error", { node = U.Notice:render(clean_error(m.error or "error"), "error") })
				elseif m.stop_reason == "aborted" then
					push_interrupted()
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
			if now - cur.last_working > cfg.working_interval_ms then
				cur.last_working = now
				working(cur.thinking and "Thinking" or "Responding")
			end
		end)

		ctx:on("agent/tool-start", function(ev)
			local call = ev.call
			local kind, label = classify(call)
			if kind ~= "Unknown" then
				-- joins (or starts) the exploration group; no separate block
				local item = { call = call, kind = kind, label = label }
				if not group then
					group = { id = U.push("tool", {}), items = {} }
				end
				table.insert(group.items, item)
				U.update(group.id, { node = group_node(false) })
				cur.tools[call.id] = { id = group.id, call = call, last = 0, item = item }
				working("Exploring")
				return
			end
			close_group()
			local node = call.name == "bash" and bash_node(call, nil, false) or tool_node(call, nil, false)
			local id = U.push("tool", { node = node })
			cur.tools[call.id] = { id = id, call = call, last = 0 }
			-- the tool's verb in the present tense when it has one ("Editing", SPEC §6.8)
			working(U.ToolCall:verb(call.name, "running") or ("Running " .. call.name))
		end)

		ctx:on("agent/tool-update", function(ev)
			local t = cur.tools[ev.call.id]
			if not t or not ev.partial or not ev.partial.output then
				return
			end
			-- live output throttled (default ~10 times per second)
			local now = mare.task.clock()
			if now - t.last < cfg.tool_update_interval_ms then
				return
			end
			t.last = now
			if t.item then
				return -- exploration calls show no live output
			end
			local out = string.gsub(mare.text.sanitize(ev.partial.output), "%s+$", "")
			local node = t.call.name == "bash" and bash_node(t.call, nil, false, out)
				or tool_node(t.call, nil, false, out)
			U.update(t.id, { node = node })
		end)

		ctx:on("agent/tool-end", function(ev)
			local call, res = ev.call, ev.result
			local t = cur.tools[call.id]
			if not t then
				return
			end
			cur.tools[call.id] = nil
			if t.item then
				t.item.res = res
				if group and group.id == t.id then
					U.update(group.id, { node = group_node(false), expanded = group_node(true) })
				end
			elseif call.name == "bash" then
				U.update(t.id, { node = bash_node(call, res, false), expanded = bash_node(call, res, true) })
				U.finish(t.id)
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
					local text = clean_error(res.error)
					push_done(
						"error",
						{ node = U.Notice:render(res.not_sent and ("not sent: " .. text) or text, "error") }
					)
				end
			end
			-- a dim closing line per turn (Codex "Worked for 5s • 02:45", Claude Code "Crunched
			-- for 4s"): "worked 4s · 1.2k tokens · 02:46", or "interrupted after 4s"
			-- nothing was sent: no "stopped after 0s" line under the "not sent" notice
			if res and res.not_sent then
				cur.started = nil
				-- "not sent: <reason>" above, the prompt back in the input box, in front of
				-- anything typed since (SPEC §3.6 part five; Claude Code, Kimi restoreInput)
				if cur.prompt and cur.prompt ~= "" then
					U.set_editor(cur.prompt, { prepend = true })
				end
			end
			cur.prompt = nil
			if cur.started then
				local secs = (mare.task.now() - cur.started) / 1000
				cur.started = nil
				local node = U.TurnEnd:render({
					secs = secs,
					interrupted = res and res.error == "aborted",
					failed = res and res.error and res.error ~= "aborted",
					output_tokens = res and res.usage and res.usage.output or 0,
					clock = os.date("%H:%M"),
				})
				if node then
					push_done("info", { node = node })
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
		-- a failing handler: under the turn's prompt during a turn, a notice outside one
		-- (plugins/lua/ui/handler_errors.lua); the traceback is in /plugins, doctor and the log
		local handler_errors
		local function errors()
			handler_errors = handler_errors
				or require("ui.handler_errors")({ U = U, push_done = push_done, clean_error = clean_error })
			return handler_errors
		end
		ctx:on("kernel/error", function(ev)
			errors().on_error(ev)
		end)
		ctx:on("agent/start", function()
			errors().turn_start()
		end)
		ctx:on("agent/end", function()
			errors().turn_end()
		end)

		-- replay history after resume / tree navigation
		ctx:on("session/loaded", function(ev)
			U.clear()
			group = nil -- its block went with the clear
			interrupted_shown = false
			local title = ev.name and ("Resumed: " .. ev.name)
				or (ev.navigated and "Moved to branch" or "Resumed session")
			push_done("info", { node = ui.Line({ ui.Span("⎯ " .. title .. " ⎯"):hl("MareDim") }) })
			local pending = {}
			-- render only the most recent messages (SPEC §3.2.1); start at a user message so
			-- tool results never lose their calls; older ones stay in the session / Ctrl+T
			local all_msgs = ev.messages or {}
			local first = 1
			local limit = 30
			if #all_msgs > limit then
				first = #all_msgs - limit + 1
				while first > 1 and all_msgs[first].role ~= "user" do
					first = first - 1
				end
				push_done("info", {
					node = ui.Line({
						ui.Span(("… %d earlier messages (/tree to browse)"):format(first - 1)):hl("MareDim"),
					}),
				})
			end
			for idx, m in ipairs(all_msgs) do
				if idx < first then
					goto continue
				end
				if m.role == "user" then
					if m.compaction then
						push_done("info", {
							node = ui.Line({
								ui.Span("◆ "):hl("MareMark"),
								ui.Span("Conversation compacted"):hl("MareDim"),
							}),
							expanded = ui.Markdown(m.summary or user_text(m)),
						})
					elseif m.notification or m.turn_aborted then
						push_notification(m)
					else
						local cmd, code, body = parse_shell(user_text(m))
						if cmd then
							push_shell(cmd, code, body)
						else
							push_user(user_text(m))
						end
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
					if m.stop_reason == "aborted" then
						push_interrupted()
					end
				elseif m.role == "tool_result" then
					local call = pending[m.tool_call_id] or { name = m.tool_name, arguments = {} }
					local res = { content = m.content, is_error = m.is_error, details = m.details }
					-- the same blocks the live view drew: exploration groups, "Ran cmd", tool cards
					local kind, label = classify(call)
					if kind ~= "Unknown" then
						if not group then
							group = { id = U.push("tool", {}), items = {} }
						end
						table.insert(group.items, { call = call, kind = kind, label = label, res = res })
						U.update(group.id, { node = group_node(false), expanded = group_node(true) })
					elseif call.name == "bash" then
						push_done("tool", { node = bash_node(call, res, false), expanded = bash_node(call, res, true) })
					else
						push_done("tool", { node = tool_node(call, res, false), expanded = tool_node(call, res, true) })
					end
				end
				::continue::
			end
			close_group()
		end)

		ctx:on("session/new", function()
			push_done("info", { node = ui.Line({ ui.Span("⎯ New session ⎯"):hl("MareDim") }) })
		end)

		---------------------------------------------------------------------------
		-- input routing (runs after commands, priority -100)
		---------------------------------------------------------------------------
		-- Queued messages (Claude Code / Kimi): Enter while the agent works queues the message; it is
		-- shown above the input until the agent takes it, then appears in the transcript as a
		-- normal user message. Ctrl+S (input/steer) injects it into the running turn instead.
		local function queue_items()
			local q = ctx.agent and ctx.agent:queued() or { steer = {}, follow = {} }
			local out = {}
			for _, kind in ipairs({ "steer", "follow" }) do
				for _, e in ipairs(q[kind] or {}) do
					out[#out + 1] = { kind = kind, text = type(e) == "table" and e.text or e }
				end
			end
			return out
		end
		service.widget(service, ctx, "queued-messages", {
			slot = "above-editor",
			order = -10,
			render = function(width)
				local items = queue_items()
				if #items == 0 then
					return nil
				end
				local lines = {}
				for _, it in ipairs(items) do
					local text = string.gsub(it.text or "", "%s+", " ")
					lines[#lines + 1] = ui.Line({
						ui.Span("  ↳ "):hl("MareDim"),
						ui.Span(mare.text.trunc_width(text, math.max(10, width - 24))):hl("MareMuted"),
						ui.Span(it.kind == "steer" and "  (steering)" or "  (queued)"):hl("MareDim"),
					})
				end
				return ui.Lines(lines)
			end,
		})
		local function refresh_queue()
			service.invalidate(service, ctx, "queued-messages")
			if U.set_queued then
				U.set_queued(#queue_items())
			end
		end

		--- remove and return the newest queued message (follow-ups first, then steers)
		local function pop_queued()
			local q = ctx.agent and ctx.agent:queued()
			if not q then
				return nil
			end
			for _, kind in ipairs({ "follow", "steer" }) do
				local list = q[kind]
				if list and #list > 0 then
					local e = table.remove(list)
					return type(e) == "table" and e or { text = e }
				end
			end
		end

		-- ↑ on an empty input: edit the newest queued message in place (Enter re-queues it)
		ctx:on("input/queue-edit", function()
			local e = pop_queued()
			if e then
				U.set_editor(e.text or "")
			end
			refresh_queue()
		end)

		-- Enter on an empty input while messages wait: send now / steer / interrupt and send
		ctx:on("input/queue-menu", function()
			ctx:spawn(function()
				local i = U.select({
					title = "Queued messages",
					items = {
						{ label = "Steer now", detail = "inject them into the running turn" },
						{ label = "Interrupt and send", detail = "stop the current turn, then send them" },
						{ label = "Keep queued", detail = "send when the turn finishes" },
					},
				})
				if not i or i == 3 or not ctx.agent then
					return
				end
				local q = ctx.agent:queued()
				local all = {}
				for _, kind in ipairs({ "steer", "follow" }) do
					while q[kind] and #q[kind] > 0 do
						local e = table.remove(q[kind], 1)
						all[#all + 1] = type(e) == "table" and e or { text = e }
					end
				end
				if i == 1 then
					for _, e in ipairs(all) do
						ctx.agent:steer(e.text, { images = e.images })
					end
				else
					local texts, images = {}, {}
					for _, e in ipairs(all) do
						texts[#texts + 1] = e.text
						for _, img in ipairs(e.images or {}) do
							images[#images + 1] = img
						end
					end
					ctx.agent:abort()
					-- abort puts queued text back in the editor; we already took it out
					U.set_editor("")
					while ctx.agent:busy() do
						mare.task.sleep(20)
					end
					ctx.agent:prompt(table.concat(texts, "\n\n"), { images = images })
				end
				refresh_queue()
			end)
		end)
		ctx:on("agent/message", refresh_queue)
		ctx:on("agent/end", refresh_queue)
		ctx:on("agent/start", refresh_queue)

		ctx:on("input/submit", function(ev)
			if ev.handled or not ctx.agent then
				return
			end
			local text = ev.text
			if string.match(text, "^%s*$") and not (ev.images and #ev.images > 0) then
				return
			end
			if ctx.agent:busy() then
				ctx.agent:follow_up(text, { images = ev.images })
				refresh_queue()
				return
			end
			ctx:spawn(function()
				ctx.agent:prompt(text, { images = ev.images })
			end)
		end, { priority = -100 })

		-- steer: inject into the running turn (delivered after the current tool calls)
		ctx:on("input/steer", function(ev)
			if not ctx.agent or not ev.text or string.match(ev.text, "^%s*$") then
				return
			end
			if ctx.agent:busy() then
				ctx.agent:steer(ev.text, { images = ev.images })
				refresh_queue()
			else
				ctx:spawn(function()
					ctx.agent:prompt(ev.text, { images = ev.images })
				end)
			end
		end)

		-- kept for compatibility (Alt+Enter): same as Enter while busy — queue
		ctx:on("input/follow-up", function(ev)
			if not ctx.agent then
				return
			end
			if ctx.agent:busy() then
				ctx.agent:follow_up(ev.text, { images = ev.images })
				refresh_queue()
			else
				ctx:spawn(function()
					ctx.agent:prompt(ev.text, { images = ev.images })
				end)
			end
		end)

		-- Esc: interrupt while working; pressed twice quickly while idle, open the /undo picker
		-- (SPEC §6.8.1 row 1: Kimi's undo selector, Claude Code's double-Esc rewind selector).
		-- Runs after the plugins that stop their own work (a running `!cmd`, a compaction): they
		-- set `ev.handled`, and that press is neither an interrupt of the agent nor half a double-Esc.
		local last_esc = 0
		ctx:on("key/interrupt", function(ev)
			if type(ev) == "table" and ev.handled then
				last_esc = 0
				return
			end
			if ctx.agent and ctx.agent:busy() then
				ctx.agent:abort()
				last_esc = 0
				return
			end
			-- only with an empty input (Codex app_backtrack.rs:150 composer_is_empty): Esc on a
			-- draft never rewinds, and /undo would put the old prompt over it
			if type(ev) == "table" and ev.editor_empty == false then
				last_esc = 0
				return
			end
			local now = mare.task.clock()
			if now - last_esc < cfg.double_esc_ms then
				last_esc = 0
				if ctx.commands then
					ctx.commands:run("/undo") -- the picker; `/undo N` steps back without asking
				end
			else
				last_esc = now
			end
		end, { priority = -100 })

		-- welcome line: local data only, so it goes into the very first frame when the UI is
		-- already attached (SPEC §6.7: nothing visible should arrive after the first frame)
		local function welcome()
			local m = ctx.llm and ctx.llm:current()
			-- `~` and middle elision (`…/uxlab/repo`): the rule shared with the status bar and the
			-- trust question; what's left of the line after `mare <version>  ` and the model
			local cwd = U.display_path(mare.cwd, math.max(16, math.min(48, U.width() - 40)))
			local info = { version = mare.version, cwd = cwd, model = m and m.ref or nil }
			-- SPEC §6.3.2: the pixel logo only opens a new, empty session (Neovim intro); resumed
			-- sessions, narrow / 16-color terminals, ascii icons and logo = "compact" get one line
			local o = mare.o or mare.config or {}
			local args = mare.args or {}
			local logo = o.logo
			if logo == nil then
				logo = true
			end
			local resumed = args.continue or args.resume ~= nil
			local full = logo == true
				and not resumed
				and U.width() >= (ui.Logo.min_width or 52)
				and ui.color_depth() ~= "16"
				and ui.color_depth() ~= "none"
				and (U.icon_set and U.icon_set() or "unicode") ~= "ascii"
			local node
			if logo == false then
				node = nil
			elseif full then
				node = ui.Logo:render(info)
			else
				node = ui.Logo:compact(info)
			end
			if node then
				push_done("info", { node = ui.Lines({ node, ui.Gap() }) })
			end
			redraw_status()
		end
		if U.connected() then
			welcome()
		else
			ctx:on("app/ready", welcome, { priority = 50 })
		end
	end,
}
