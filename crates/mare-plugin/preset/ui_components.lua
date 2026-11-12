-- Default UI components (Yazi-style) and UI functions (Neovim vim.ui-style).
-- Kept as one file on purpose: it is the single reference users read when overriding components (SPEC §6.6).
-- Installed by the core before init.lua runs, so users can override or wrap any of them:
--
--   function mare.ui.ToolCall:header(call, state) ... end          -- override
--   local old = mare.ui.UserMessage.render                         -- wrap
--   function mare.ui.UserMessage:render(text) return ui.Lines({ old(self, text), ui.Gap() }) end
--   mare.ui.Status:children_add(function() return ui.Span("hi") end, 500, mare.ui.Status.RIGHT)
--   mare.ui.renderer("tool:bash", { compact = fn(call, result), expanded = fn(call, result) })
--   mare.ui.select = my_fuzzy_select                                -- like dressing.nvim
--   mare.ui.style("MareToolName", { fg = "#7aa2f7", bold = true })  -- like nvim_set_hl
--   mare.keymap.set("editor", "<C-o>", "transcript")                 -- like vim.keymap.set
--
-- Components are called at message start/finish and on invalidate — never per streamed token.

local mare = ...
local ui = mare.ui

-- Config Lua can yield; only registrations made by its own coroutine belong to its reload.
local function in_config()
	return rawget(mare, "_in_config") and rawget(mare, "_config_coroutine") == coroutine.running()
end

-- user style overrides survive theme (re)application: themes set defaults, then replay these
ui._style_overrides = {}
local raw_style = ui.style
ui._raw_style = raw_style
function ui.style(name, spec)
	if spec ~= nil then
		ui._style_overrides[name] = spec
	end
	return raw_style(name, spec)
end
--- theme_style(name, spec): set a theme default; unlike style() it is not recorded as an
--- explicit override, so it never wins over the user's mare.ui.style calls
ui.theme_style = raw_style
--- style_overrides() -> { name = spec }: explicit mare.ui.style calls, replayed over themes
function ui.style_overrides()
	local out = {}
	for k, v in pairs(ui._style_overrides) do
		out[k] = v
	end
	return out
end
--- reset_style(name, spec): drop the explicit override of name and restore spec as its default
function ui.reset_style(name, spec)
	ui._style_overrides[name] = nil
	raw_style(name, spec)
end

---------------------------------------------------------------------------
-- renderer registry: "tool:<name>", "message:user", "message:assistant", "message:thinking"
---------------------------------------------------------------------------
-- kind -> stack of renderers; ui._renderers[kind] reads the topmost
ui._renderer_stacks = {}
ui._renderers = setmetatable({}, {
	__index = function(_, kind)
		local st = ui._renderer_stacks[kind]
		return st and st[#st] or nil
	end,
})
--- get_renderer(kind) -> the topmost renderer registered for kind, or nil
function ui.get_renderer(kind)
	return ui._renderers[kind]
end
--- renderer(kind, { compact = fn, expanded = fn }) -> remove()
function ui.renderer(kind, r)
	local st, cancelled
	local function commit()
		if cancelled then
			return
		end
		st = ui._renderer_stacks[kind] or {}
		ui._renderer_stacks[kind] = st
		table.insert(st, r)
	end
	local function remove()
		cancelled = true
		if not st then
			return
		end
		local i = table.find(st, r)
		if i then
			table.remove(st, i)
		end
	end
	if in_config() and rawget(mare, "_config_components") then
		table.insert(mare._config_components, remove)
	end
	if in_config() and rawget(mare, "_config_stage") then
		table.insert(mare._config_stage, { commit = commit })
	else
		commit()
	end
	return remove
end

---------------------------------------------------------------------------
-- messages
---------------------------------------------------------------------------
ui.UserMessage = {}
function ui.UserMessage:render(text)
	local r = ui._renderers["message:user"]
	if r and r.compact then
		return r.compact(text)
	end
	-- a full-width bar in the selection color (Claude Code / Codex mark the user's turn with a
	-- background), the ❯ prompt kept; every source line wraps with a 2-cell indent
	local items = {}
	for line in (tostring(text) .. "\n"):gmatch("(.-)\n") do
		local lead = #items == 0 and ui.Span("❯ "):hl("MareUserPrompt") or ui.Span("  "):hl("MareUserMessage")
		items[#items + 1] = ui.Line({ lead, ui.Span(line):hl("MareUserMessage") })
			:wrapped({ ui.Span("  "):hl("MareUserMessage") })
			:filled("MareSelection")
	end
	return #items == 1 and items[1] or ui.Lines(items)
end

--- The assistant's streaming text is rendered by the core (Markdown, highlighting) with
--- `marker()` as its gutter. Override `render(text)` to replace the finished message.
ui.AssistantMessage = { render = nil }
function ui.AssistantMessage:marker()
	return "● "
end

ui.Thinking = {}
--- collapsed (scrollback) form, shown once thinking ends
function ui.Thinking:render(text, secs)
	local r = ui._renderers["message:thinking"]
	if r and r.compact then
		return r.compact(text, secs)
	end
	return ui.Line({
		ui.Span("◇ "):hl("MareThinking"),
		ui.Span(("Thought for %.1fs"):format(secs)):hl("MareThinking"),
	})
end
--- expanded form (Ctrl+T)
function ui.Thinking:expanded(text, secs)
	local r = ui._renderers["message:thinking"]
	if r and r.expanded then
		return r.expanded(text, secs)
	end
	return ui.Lines({ ui.Line({ ui.Span("◇ Thinking"):hl("MareThinking") }), ui.Indent("  ", ui.Markdown(text)) })
end

--- The dim line closing each turn. info = { secs, interrupted, failed, output_tokens, clock };
--- return nil to show nothing.
ui.TurnEnd = {}
function ui.TurnEnd.duration(secs)
	secs = math.max(0, math.floor(secs + 0.5))
	if secs < 60 then
		return secs .. "s"
	end
	return ("%dm %02ds"):format(secs // 60, secs % 60)
end
function ui.TurnEnd.tokens(n)
	if n >= 1e6 then
		return ("%.1fM"):format(n / 1e6)
	end
	if n >= 1000 then
		return ("%.1fk"):format(n / 1000)
	end
	return tostring(math.floor(n))
end
function ui.TurnEnd:render(info)
	local d = ui.TurnEnd.duration(info.secs or 0)
	local text
	if info.interrupted then
		text = "interrupted after " .. d
	elseif info.failed then
		text = "stopped after " .. d
	else
		local parts = { "worked " .. d }
		if (info.output_tokens or 0) > 0 then
			parts[#parts + 1] = ui.TurnEnd.tokens(info.output_tokens) .. " tokens"
		end
		parts[#parts + 1] = info.clock
		text = table.concat(parts, " · ")
	end
	return ui.Line({ ui.Span(text):hl("MareDim") })
end

ui.Notice = {}
function ui.Notice:render(text, level)
	local hl = ({ error = "MareError", warning = "MareWarning", success = "MareSuccess" })[level] or "MareMuted"
	return ui.Paragraph(ui.Line({ ui.Span("● "):hl(hl), ui.Span(text):hl(hl) }), { ui.Span("  ") })
end

---------------------------------------------------------------------------
-- tool calls: "● Name(args)" header + "⎿ result" body
---------------------------------------------------------------------------
ui.ToolCall = { preview_lines = 2 }

--- header(summary, state) — state: "running" | "ok" | "error"
--- tools whose summary argument is a path (colored by file type)
ui.ToolCall.file_tools = { read = true, edit = true, write = true, update = true, create = true, ls = true }

--- tense of a tool's verb (SPEC §6.8 工具调用的显示): present while running, past when done —
--- "Reading a.rs" → "Read a.rs". Keyed by the lower-cased tool name of the summary; a tool not
--- listed keeps its "Name(args)" form. Add or replace entries to cover other tools.
ui.ToolCall.tenses = {
	read = { "Reading", "Read" },
	write = { "Writing", "Wrote" },
	edit = { "Editing", "Edited" },
	patch = { "Patching", "Patched" },
	list = { "Listing", "Listed" },
	ls = { "Listing", "Listed" },
	grep = { "Searching", "Searched" },
	search = { "Searching", "Searched" },
	find = { "Finding", "Found" },
	glob = { "Finding", "Found" },
	fetch = { "Fetching", "Fetched" },
	web_fetch = { "Fetching", "Fetched" },
}

--- running(label) -> the head of a running call: a spinner, or (`still`, set from
--- `mare.o.working_indicator`, so the working line is the only thing that moves) a steady
--- pending dot
ui.ToolCall.still = false
function ui.ToolCall:running(label)
	if not self.still then
		return ui.Spinner(label)
	end
	local spans = { ui.Span("● "):hl("MareToolPending") }
	for _, s in ipairs(label) do
		spans[#spans + 1] = s
	end
	return ui.Line(spans)
end

--- verb(name, state) -> the tool's verb in the tense for `state`, or nil when it has none
function ui.ToolCall:verb(name, state)
	local t = name and self.tenses and self.tenses[string.lower(name)]
	return t and (state == "running" and t[1] or t[2]) or nil
end

function ui.ToolCall:header(summary, state)
	local name, rest = string.match(summary, "^([%w_%-%.:]+)(%(.*)$")
	local verb = self:verb(name, state)
	-- a tool with a verb reads as a sentence: "Reading a.rs" (no parentheses)
	local args = verb and string.match(rest, "^%((.*)%)$")
	local label
	if args then
		label = { ui.Span(verb):hl("MareToolName"), ui.Span(args == "" and "" or " " .. args):hl("MareToolArgs") }
	else
		label = name and { ui.Span(name):hl("MareToolName"), ui.Span(rest):hl("MareToolArgs") }
			or { ui.Span(summary):hl("MareToolName") }
	end
	-- file tools: the path in the file-type color (same as completion, SPEC §6.3.1)
	local path = name and ui.ToolCall.file_tools[string.lower(name)] and string.match(rest, "^%(([^%s()]+)%)$")
	if path and args then
		label = { ui.Span(verb .. " "):hl("MareToolName"), ui.Span(path):hl(ui.filetype_style(path)) }
	elseif path then
		label = {
			ui.Span(name):hl("MareToolName"),
			ui.Span("("):hl("MareToolArgs"),
			ui.Span(path):hl(ui.filetype_style(path)),
			ui.Span(")"):hl("MareToolArgs"),
		}
	end
	if state == "running" then
		return self:running(label)
	end
	local spans = { ui.Span("● "):hl(state == "error" and "MareToolError" or "MareToolOk") }
	for _, s in ipairs(label) do
		spans[#spans + 1] = s
	end
	return ui.Paragraph(ui.Line(spans), { ui.Span("  ") })
end

--- body(node) — hang a result under the header
function ui.ToolCall:body(node)
	return ui.Indent({ ui.Span("  ⎿  "):hl("MareToolGutter") }, node, { ui.Span("     ") })
end

--- default result text when a tool has no renderer
function ui.ToolCall:result_text(text, is_error, expanded)
	text = string.gsub(text or "", "%s+$", "")
	if text == "" then
		text = "(no output)"
	end
	local node = ui.Paragraph(ui.Line({ ui.Span(text):hl(is_error and "MareError" or "MareToolResult") }))
	if expanded then
		return node
	end
	return ui.Clip(node, self.preview_lines or 2)
end

--- render(call, result, expanded, ctx) → full node. ctx = { summary, tool (definition) }
--- rows a compact diff keeps before "… N more lines" (nil: diffs always show in full, today)
ui.ToolCall.diff_fold = nil

--- has_diff(node) -> the node is, or holds, a diff (edit / write / apply_patch results)
function ui.ToolCall:has_diff(node)
	if type(node) ~= "table" then
		return false
	end
	if node.type == "diff" or node.type == "unified" then
		return true
	end
	for _, c in ipairs(node.items or node) do
		if type(c) == "table" and (c.type == "diff" or c.type == "unified") then
			return true
		end
	end
	return false
end

function ui.ToolCall:render(call, result, expanded, info)
	local state = result == nil and "running" or (result.is_error and "error" or "ok")
	local head = self:header(info.summary, state)
	if result == nil then
		if info.live then
			return ui.Lines({
				head,
				self:body(
					ui.Clip(
						ui.Paragraph(ui.Line({ ui.Span(info.live):hl("MareToolResult") })),
						self.preview_lines or 2,
						true
					)
				),
			})
		end
		return head
	end
	local r = ui._renderers["tool:" .. call.name]
	local node
	if r then
		local f = expanded and (r.expanded or r.compact) or r.compact
		if f then
			node = f(call, result)
		end
	end
	if node == nil and info.tool and info.tool.render then
		local ok, n = pcall(info.tool.render, call.arguments or {}, result, expanded)
		if ok then
			node = n
		end
	end
	-- a long diff folds like command output (`diff_fold` rows, then "… N more lines"; nil keeps
	-- today's full diff). The expanded view (ctrl+o, the Ctrl+T transcript) always shows it all.
	if node ~= nil and not expanded and self.diff_fold and self:has_diff(node) then
		node = ui.Clip(node, self.diff_fold, false)
	end
	if node == nil then
		node = self:result_text(info.text, result.is_error, expanded)
	elseif result.is_error then
		node = ui.Lines({ self:result_text(info.text, true, expanded), node })
	end
	return ui.Lines({ head, self:body(node) })
end

---------------------------------------------------------------------------
-- status bar (Yazi Status with children_add / children_remove)
---------------------------------------------------------------------------
ui.Status = { LEFT = 0, RIGHT = 1, _inc = 1000, _left = {}, _right = {}, sep = " · " }

--- children_add(fn, order, side) -> id.  fn() returns a node/Line/Span or nil to hide.
function ui.Status:children_add(fn, order, side)
	self._inc = self._inc + 1
	local id = self._inc
	local cancelled = false
	local function commit()
		if cancelled then
			return
		end
		local list = side == self.RIGHT and self._right or self._left
		list[#list + 1] = { fn, id = id, order = order or 1000 }
		table.sort(list, function(a, b)
			return a.order < b.order
		end)
		if ui.Status._redraw then
			ui.Status._redraw()
		end
	end
	if in_config() and rawget(mare, "_config_components") then
		table.insert(mare._config_components, function()
			cancelled = true
			self:children_remove(id, side)
		end)
	end
	if in_config() and rawget(mare, "_config_stage") then
		table.insert(mare._config_stage, {
			commit = commit,
			status_id = id,
			status_side = side == self.RIGHT and self.RIGHT or self.LEFT,
			cancel = function()
				cancelled = true
			end,
		})
	else
		commit()
	end
	return id
end

--- Status.set_redraw(fn): the function that pushes the rendered status bar to the core
--- (installed by the ui plugin; a replacement UI plugin installs its own)
function ui.Status.set_redraw(fn)
	ui.Status._redraw = fn
end

function ui.Status:children_remove(id, side)
	if in_config() and rawget(mare, "_config_stage") then
		for _, item in ipairs(mare._config_stage) do
			if item.status_id == id and (side == nil or item.status_side == side) then
				item.cancel()
			end
		end
	end
	for _, list in ipairs({ self._left, self._right }) do
		if side == nil or list == (side == self.RIGHT and self._right or self._left) then
			for i, c in ipairs(list) do
				if c.id == id then
					table.remove(list, i)
					break
				end
			end
		end
	end
	if ui.Status._redraw then
		ui.Status._redraw()
	end
end

local function as_spans(v)
	if v == nil then
		return nil
	end
	if type(v) == "string" then
		return { ui.Span(v) }
	end
	if v.type == "span" then
		return { v }
	end
	if v.type == "line" then
		return v.spans
	end
	return nil
end

function ui.Status:children_redraw(side)
	local spans = {}
	for _, c in ipairs(side == self.RIGHT and self._right or self._left) do
		local ok, v = pcall(c[1], self)
		local s = ok and as_spans(v)
		if s and #s > 0 then
			if #spans > 0 then
				spans[#spans + 1] = ui.Span(self.sep):hl("MareSubtle")
			end
			for _, x in ipairs(s) do
				spans[#spans + 1] = x
			end
		end
	end
	return ui.Line(spans)
end

--- render() -> left line, right line
function ui.Status:render()
	return self:children_redraw(self.LEFT), self:children_redraw(self.RIGHT)
end

---------------------------------------------------------------------------
-- interface-shell pieces the core draws for its overlays (SPEC §6.3.1 "都是 Lua 组件"): the key
-- hint line, tab titles, the select panel's frame and the confirm dialog. Lua describes, the core
-- draws: each method runs only when its input changes (an overlay opens, the selection or a tab
-- changes, a search starts) and the core caches the result; the list rows, filtering and virtual
-- scrolling stay in the core, so typing a filter never calls Lua. Override a method, or a style
-- field, like any other component:
--   function mare.ui.KeyHints:render(hints) ... end
--   mare.ui.Confirm.title = "Sure?"
---------------------------------------------------------------------------

--- KeyHints: the status bar while an overlay is open (lazygit options bar).
--- render(hints) -> Line, hints = { {key=, desc=}, ... }
--- the working line (SPEC §6.3): nil = the core's built-in line (today's braille spinner). The
--- ui plugin installs a renderer for `mare.o.working_indicator` (plugins/lua/ui/working.lua);
--- info = { label, detail, secs, hints, color = "truecolor" | "256" | "none", still } (still:
--- reduce_motion, only still frames are drawn)
ui.Working = {}
function ui.Working:render(_info)
	return nil
end

ui.KeyHints = { lead = " ", sep = " │ ", key_style = "MareKeyHint", desc_style = "MareDim", sep_style = "MareSubtle" }
function ui.KeyHints:render(hints)
	local spans = { ui.Span(self.lead) }
	for i, h in ipairs(hints) do
		if i > 1 then
			spans[#spans + 1] = ui.Span(self.sep):hl(self.sep_style)
		end
		spans[#spans + 1] = ui.Span(h.key):hl(self.key_style)
		spans[#spans + 1] = ui.Span(" " .. h.desc):hl(self.desc_style)
	end
	return ui.Line(spans)
end

--- Tabs: the views of one panel as its border title (`Running │ All`, lazygit).
--- render(names, active (1-based), title?) -> Line
ui.Tabs = {
	sep = " │ ",
	sep_style = "MareBorder",
	active_style = "MareTitle",
	inactive_style = "MareDim",
	title_style = "MareMuted",
}
function ui.Tabs:render(names, active, title)
	local spans = {}
	if title and title ~= "" then
		spans[1] = ui.Span(title .. "  "):hl(self.title_style)
	end
	for i, name in ipairs(names) do
		if i > 1 then
			spans[#spans + 1] = ui.Span(self.sep):hl(self.sep_style)
		end
		spans[#spans + 1] = ui.Span(name):hl(i == active and self.active_style or self.inactive_style)
	end
	return ui.Line(spans)
end

--- Select: the frame of a list overlay (`mare.ui.select`, the `?` key list). The core fills in
--- the rows, the search text and the `3 of 42` count.
--- frame(s) -> { title = Line, border = style, search = Line (before the typed text),
---               cursor = Line (after it), empty = Line, footer_style = style,
---               preview_title = Line, preview_border = style }
--- s = { title, tabs = {names}, tab (1-based), searching (bool) }
ui.Select = { search_prompt = "/ ", search_cursor = "▏", empty = "(no matches)", preview = "Preview" }
function ui.Select:frame(s)
	local title = #(s.tabs or {}) > 1 and ui.Tabs:render(s.tabs, s.tab, s.title)
		or ui.Line({ ui.Span(s.title or ""):hl("MareTitle") })
	return {
		title = title,
		border = s.searching and "MareBorderSearch" or "MareBorderActive",
		search = ui.Line({ ui.Span(self.search_prompt):hl("MareBorderSearch") }),
		cursor = ui.Line({ ui.Span(self.search_cursor):hl("MareBorderSearch") }),
		empty = ui.Line({ ui.Span(self.empty):hl("MareDim") }),
		footer_style = "MareDim",
		preview_title = ui.Line({ ui.Span(self.preview):hl("MareMuted") }),
		preview_border = "MareBorder",
	}
end

--- Confirm: the centered yes / no dialog (Yazi confirm; permission approvals use it too).
--- render(c) -> node drawn `c.width` cells wide (normally a ui.Block);
--- c = { prompt, yes, no, selected (1 = yes, 2 = no), width }
ui.Confirm = { title = "Confirm", gap = "   " }
--- "yes" -> "[Y]es"
function ui.Confirm.label(s)
	local first = s:match("^" .. utf8.charpattern) or ""
	return first == "" and "" or ("[" .. first:upper() .. "]" .. s:sub(#first + 1))
end
function ui.Confirm:render(c)
	local function btn(label, on)
		local sp = ui.Span(" " .. self.label(label) .. " ")
		return on and sp:hl("MareSelection"):bold():reverse() or sp:hl("MareMuted")
	end
	local yes, no = btn(c.yes or "Yes", c.selected == 1), btn(c.no or "No", c.selected == 2)
	local inner = math.max(1, (c.width or 40) - 4)
	local used = mare.text.width(yes.text) + mare.text.width(self.gap) + mare.text.width(no.text)
	local pad = string.rep(" ", math.max(0, (inner - used) // 2))
	return ui.Block(
		ui.Lines({
			ui.Gap(1),
			ui.Paragraph(ui.Line({ ui.Span(c.prompt or "") })),
			ui.Gap(1),
			ui.Line({ ui.Span(pad), yes, ui.Span(self.gap), no }),
		}),
		{ title = { ui.Span(self.title):hl("MareTitle") }, border_style = "MareBorderActive" }
	)
end

---------------------------------------------------------------------------
-- editor decoration
---------------------------------------------------------------------------
ui.Editor = {
	prompt = "❯ ", -- SPEC §6.3.2 (accent); mare.o.prompt overrides
	placeholder = "Ask mare anything… (@ files, / commands)",
	busy_placeholder = "Queue a message… (ctrl+s to steer now · esc to interrupt)",
	border = "MareBorder",
}
--- push the current decoration to the core (call after changing fields)
function ui.Editor:apply()
	ui.editor_config({
		prompt = self.prompt,
		placeholder = self.placeholder,
		busy_placeholder = self.busy_placeholder,
		border = self.border,
	})
end

---------------------------------------------------------------------------
-- replaceable UI functions (vim.ui-style). select/input/notify are core functions on this
-- table; confirm is built on select. Replace any of them and every caller uses yours.
---------------------------------------------------------------------------
--- confirm(prompt, default?) -> boolean
function ui.confirm(prompt, default)
	-- centered dialog with [Y]es [N]o (Yazi confirm); y / n answer directly
	local i =
		ui.select({ title = prompt, kind = "confirm", items = { "Yes", "No" }, selected = default == false and 2 or 1 })
	return i == 1
end

-- "waiting for the user" around select/input/confirm, whoever implements them: the functions
-- live behind a metatable so replacements (init.lua, RPC forwarding) are wrapped too. The host
-- installs ui._wait_hook, which emits the public `ui/wait-start` / `ui/wait-end` events
-- ({kind, title, id}); nested calls (confirm → select) in one coroutine report only the
-- outermost one.
do
	local WAIT = { select = true, input = true, confirm = true }
	local impl, cache = {}, {}
	local wrapped = setmetatable({}, { __mode = "k" }) -- wrapper -> implementation
	-- nesting is per coroutine: two plugins asking at once are two waits, each ending its own
	-- (a shared counter folded them into one, and `ui/wait-end` closed the wrong one)
	local depth = setmetatable({}, { __mode = "k" }) -- coroutine -> nesting depth
	local next_id = 0
	local function hook(phase, info)
		local h = rawget(ui, "_wait_hook")
		if h then
			pcall(h, phase, info)
		end
	end
	local function wrap(kind, f)
		local w = function(...)
			local a = ...
			local title = type(a) == "table" and (a.title or a.prompt) or a
			-- callers can name what they wait for (`wait_kind = "approval"`, "sudo", …)
			local k = type(a) == "table" and a.wait_kind or kind
			local co = coroutine.running()
			local d = (depth[co] or 0) + 1
			depth[co] = d
			local info
			if d == 1 then
				next_id = next_id + 1
				-- `id` pairs the end with its start (status keeps a stack of open waits)
				info = { kind = k, title = title ~= nil and tostring(title) or nil, id = next_id }
				hook("start", info)
			end
			local res = table.pack(pcall(f, ...))
			depth[co] = d > 1 and d - 1 or nil
			if info then
				hook("end", info)
			end
			if not res[1] then
				error(res[2], 0)
			end
			return table.unpack(res, 2, res.n)
		end
		wrapped[w] = f
		return w
	end
	for k in pairs(WAIT) do
		impl[k] = rawget(ui, k)
		rawset(ui, k, nil)
	end
	setmetatable(ui, {
		__index = function(_, k)
			if WAIT[k] and impl[k] then
				cache[k] = cache[k] or wrap(k, impl[k])
				return cache[k]
			end
		end,
		__newindex = function(t, k, v)
			if WAIT[k] then
				-- restoring a value read earlier hands back our own wrapper: unwrap it
				impl[k] = wrapped[v] or v
				cache[k] = nil
			else
				rawset(t, k, v)
			end
		end,
	})
end

---------------------------------------------------------------------------
-- interface shell (SPEC §6.3.1, after Yazi / lazygit): icons, file-type colors, status bar
-- segments with Powerline caps. All overridable: replace ui.icons[set][name], ui.filetypes, or
-- ui.Segments itself.
---------------------------------------------------------------------------
ui.icons = {
	nerd = {
		file = "\u{f15b}",
		dir = "\u{f07b}",
		command = "\u{f120}",
		branch = "\u{e0a0}",
		model = "\u{f2db}",
		jobs = "\u{f013}",
		workflow = "\u{f0e8}",
		info = "\u{f05a}",
		warn = "\u{f071}",
		error = "\u{f057}",
		sep_left = "\u{e0b6}",
		sep_right = "\u{e0b4}",
		pr = "\u{f407}",
		changes = "\u{f440}",
	},
	unicode = {
		file = "▪",
		dir = "▸",
		command = "›",
		branch = "⎇",
		model = "◆",
		jobs = "⚙",
		workflow = "⇶",
		info = "ℹ",
		warn = "⚠",
		error = "✖",
		pr = "⇄",
		changes = "±",
	},
	ascii = {
		file = "-",
		dir = "+",
		command = ">",
		branch = "@",
		model = "*",
		jobs = "&",
		workflow = "=",
		info = "i",
		warn = "!",
		error = "x",
		pr = "PR",
		changes = "+-",
	},
}

--- icon(name) -> glyph for the active icon set (mare.o.icons), "" if unknown
function ui.icon(name)
	local set = ui.icons[ui.icon_set and ui.icon_set() or "unicode"] or ui.icons.unicode
	return set[name] or ""
end

--- Detect the icon set: nerd fonts in terminals that usually ship them configured, unicode
--- with a UTF-8 locale, ascii otherwise (lazygit nerdFontsVersion / Yazi icon). `caps` is the
--- capability table (default: mare.ui.caps()).
function ui.detect_icons(caps)
	local env = mare.env or function()
		return nil
	end
	if env("MARE_NERD_FONT") == "1" or env("NERD_FONT") == "1" then
		return "nerd"
	end
	local locale = (env("LC_ALL") or env("LC_CTYPE") or env("LANG") or ""):upper()
	if not locale:find("UTF%-?8") and (env("TERM") or "") == "linux" then
		return "ascii"
	end
	-- a terminal that draws emoji one cell wide (Terminal.app before macOS Tahoe, screen)
	-- misaligns columns with emoji-ish icons: use the ASCII-safe set (SPEC §8.1 part two
	-- 字符宽度; jcode TERMINAL_CAPABILITIES §2). The capability table says so (`emoji_wide`,
	-- overridable with `terminal_caps`); before it is published, Terminal.app is recognised by
	-- its version the same way the table does.
	if caps == nil and ui.caps then
		local ok, c = pcall(ui.caps)
		caps = ok and c or nil
	end
	if type(caps) == "table" and caps.emoji_wide ~= nil then
		return caps.emoji_wide == false and "ascii" or "unicode"
	end
	if
		env("TERM_PROGRAM") == "Apple_Terminal"
		and (tonumber(string.match(env("TERM_PROGRAM_VERSION") or "", "^%d+")) or 0) < 460
	then
		return "ascii"
	end
	return "unicode"
end

--- Terminal color depth: "truecolor" | "256" | "16" | "none" (MARE_COLOR overrides; NO_COLOR
--- gives "none", SPEC §6.5). Used e.g. by the logo, which needs real colors for its accent /
--- accent2 drop shadow.
function ui.color_depth()
	local env = mare.env or function()
		return nil
	end
	local nc = env("NO_COLOR")
	if nc and nc ~= "" then
		return "none"
	end
	local forced = env("MARE_COLOR")
	if forced == "truecolor" or forced == "256" or forced == "16" then
		return forced
	end
	local ct = env("COLORTERM") or ""
	if ct == "truecolor" or ct == "24bit" then
		return "truecolor"
	end
	local term = env("TERM") or ""
	if term:find("256", 1, true) then
		return "256"
	end
	local prog = env("TERM_PROGRAM")
	if prog == "Apple_Terminal" then
		return "256"
	elseif prog and prog ~= "" then
		return "truecolor"
	end
	if term == "" or term == "dumb" or term == "linux" or term == "vt100" or term == "ansi" or term == "xterm" then
		return "16"
	end
	return "256"
end

---------------------------------------------------------------------------
-- startup logo (SPEC §6.3.2): pixel letters, drop shadow in the second accent color. Replace
-- `ui.Logo.bitmap` with your own (rows of "x" = pixel, anything else = empty), or override
-- `ui.Logo:render` / `ui.Logo:compact` entirely.
---------------------------------------------------------------------------
ui.Logo = {
	bitmap = {
		".xxxx...xxxx.. .xxxxxxx.. xx.xxxx. .xxxxxxx..",
		"xxxxxx.xxxxxx. xxxxxxxxx. xxxxxxxx xxxxxxxxx.",
		"xx..xxxxx..xx. ......xxx. xxx...xx xx.....xx.",
		"xx...xx....xx. .xxxxxxxx. xx...... xx.....xx.",
		"xx...xx....xx. xxxxxxxxx. xx...... xxxxxxxxx.",
		"xx...xx....xx. xx....xxx. xx...... xxxxxxxxx.",
		"xx...xx....xx. xx....xxx. xx...... xx........",
		"xx...xx....xx. xxxxxxxxx. xx...... xx.....xx.",
		"xx...xx....xx. .xxxxx.xxx xx...... xxxxxxxxx.",
		"xx...xx....xx. ........xx xx...... .xxxxxxx..",
	},
	min_width = 52,
}

local LOGO_STYLE =
	{ b = "MareLogo", s = "MareLogoShadow", bs = "MareLogoBodyOverShadow", sb = "MareLogoShadowOverBody" }

--- the bitmap as text rows: two pixel rows per row with ▀ ▄ █; the shadow is the body shifted one
--- pixel right and down, kept only where it lands on empty pixels (clipped to the bitmap height)
--- key hints under the full logo (SPEC §6.3.2): { key, what? }, key muted, what and the " · "
--- separators dim: "/help · ! bash · ctrl+o"
ui.Logo.hints = { { "/help" }, { "!", "bash" }, { "ctrl+o" } }

function ui.Logo:lines()
	local rows, h, w = self.bitmap, #self.bitmap, 0
	for _, r in ipairs(rows) do
		w = math.max(w, #r)
	end
	local function body(r, c)
		local row = rows[r]
		return row ~= nil and c >= 1 and c <= #row and row:sub(c, c) == "x"
	end
	local function px(r, c) -- nil | "b" | "s"
		if r > h then
			return nil
		end
		if body(r, c) then
			return "b"
		end
		if body(r - 1, c - 1) then
			return "s"
		end
		return nil
	end
	local out = {}
	for t = 1, h, 2 do
		local spans, cur_style, buf = {}, false, {}
		local function flush()
			if #buf > 0 then
				local sp = ui.Span(table.concat(buf))
				spans[#spans + 1] = cur_style and sp:hl(cur_style) or sp
				buf = {}
			end
		end
		for c = 1, w + 1 do
			local up, lo = px(t, c), px(t + 1, c)
			local ch, st
			if not up and not lo then
				ch, st = " ", nil
			elseif up == lo then
				ch, st = "█", LOGO_STYLE[up]
			elseif up and not lo then
				ch, st = "▀", LOGO_STYLE[up]
			elseif lo and not up then
				ch, st = "▄", LOGO_STYLE[lo]
			else
				ch, st = "▀", LOGO_STYLE[up .. lo]
			end
			if st ~= cur_style then
				flush()
				cur_style = st
			end
			buf[#buf + 1] = ch
		end
		flush()
		out[#out + 1] = ui.Line(spans)
	end
	return out
end

--- one-line form: narrow terminals, 16 colors, ascii icons, resumed sessions, logo = "compact"
--- info = { version, cwd, model }
function ui.Logo:compact(info)
	return ui.Line({
		ui.Span("◆ "):hl("MareMark"),
		ui.Span("mare"):bold(),
		ui.Span(" " .. info.version):hl("MareDim"),
		ui.Span("  " .. info.cwd):hl("MareMuted"),
		ui.Span("  " .. (info.model or "no model — /login")):hl("MareDim"),
	})
end

--- full form: the pixel logo, then `mare <version>  <cwd>`, then model and key hints
function ui.Logo:render(info)
	local items = self:lines()
	table.insert(items, 1, ui.Gap())
	items[#items + 1] = ui.Gap()
	items[#items + 1] = ui.Line({
		ui.Span("mare"):bold(),
		ui.Span(" " .. info.version):hl("MareDim"),
		ui.Span("  " .. info.cwd):hl("MareMuted"),
	})
	-- model, then the key hints with dim separators ("/help · ! bash · ctrl+o")
	local hint = { ui.Span((info.model or "no model configured — /login") .. "   "):hl("MareDim") }
	for i, h in ipairs(ui.Logo.hints) do
		if i > 1 then
			hint[#hint + 1] = ui.Span(" · "):hl("MareDim")
		end
		hint[#hint + 1] = ui.Span(h[1]):hl("MareMuted")
		if h[2] then
			hint[#hint + 1] = ui.Span(" " .. h[2]):hl("MareDim")
		end
	end
	items[#items + 1] = ui.Line(hint)
	return ui.Lines(items)
end

--- File-type styles (Yazi filetype): first matching rule wins; `dir` for paths ending in "/".
ui.filetypes = {
	{ pattern = "/$", style = "MareFileDir" },
	{
		pattern = "%.([%w]+)$",
		ext = {
			rs = "MareFileCode",
			lua = "MareFileCode",
			py = "MareFileCode",
			ts = "MareFileCode",
			tsx = "MareFileCode",
			js = "MareFileCode",
			go = "MareFileCode",
			c = "MareFileCode",
			h = "MareFileCode",
			cpp = "MareFileCode",
			java = "MareFileCode",
			rb = "MareFileCode",
			sh = "MareFileCode",
			zig = "MareFileCode",
			md = "MareFileDoc",
			txt = "MareFileDoc",
			rst = "MareFileDoc",
			toml = "MareFileConfig",
			json = "MareFileConfig",
			yaml = "MareFileConfig",
			yml = "MareFileConfig",
			lock = "MareFileConfig",
			ini = "MareFileConfig",
			png = "MareFileMedia",
			jpg = "MareFileMedia",
			jpeg = "MareFileMedia",
			gif = "MareFileMedia",
			svg = "MareFileMedia",
			webp = "MareFileMedia",
			zip = "MareFileArchive",
			gz = "MareFileArchive",
			tar = "MareFileArchive",
			xz = "MareFileArchive",
		},
	},
}

--- filetype_style(path) -> named style for a path (completion, read/edit summaries)
function ui.filetype_style(path)
	path = tostring(path or "")
	for _, rule in ipairs(ui.filetypes) do
		local m = string.match(path, rule.pattern)
		if m then
			if rule.ext then
				local st = rule.ext[string.lower(m)]
				if st then
					return st
				end
			else
				return rule.style
			end
		end
	end
	return "MareFileDefault"
end

--- file_icon(path) -> icon for a path (dir vs file)
function ui.file_icon(path)
	return ui.icon(string.sub(tostring(path or ""), -1) == "/" and "dir" or "file")
end

--- Segments(list, side) -> spans: Yazi-style status capsules. list = { {text=, style=} }; with a
--- Nerd Font each segment gets Powerline half-circle caps, otherwise padding + background.
function ui.Segments(list, side)
	local spans = {}
	local caps = ui.icon_set and ui.icon_set() == "nerd"
	local prev_bg = nil
	for _, seg in ipairs(list) do
		if seg.text and seg.text ~= "" then
			local spec = seg.style and ui.style(seg.style) or {}
			if #spans > 0 then
				-- capsules sit apart; plain text segments get a quiet separator
				spans[#spans + 1] = (spec.bg or prev_bg) and ui.Span(" ") or ui.Span(" · "):hl("MareSubtle")
			end
			prev_bg = spec.bg
			if spec.bg and caps then
				spans[#spans + 1] = ui.Span(ui.icon("sep_left")):fg(spec.bg)
				spans[#spans + 1] = ui.Span(seg.text):hl(seg.style)
				spans[#spans + 1] = ui.Span(ui.icon("sep_right")):fg(spec.bg)
			elseif spec.bg then
				spans[#spans + 1] = ui.Span(" " .. seg.text .. " "):hl(seg.style)
			else
				spans[#spans + 1] = ui.Span(seg.text):hl(seg.style or "MareStatus")
			end
		end
	end
	return spans
end

--- Gauge(fraction, width) -> "▰▰▰▱▱" (context usage bar)
function ui.Gauge(frac, width)
	width = width or 8
	local n = math.max(0, math.min(width, math.floor((frac or 0) * width + 0.5)))
	return string.rep("▰", n) .. string.rep("▱", width - n)
end
