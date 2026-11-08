-- Default UI components (Yazi-style) and UI functions (Neovim vim.ui-style).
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
--- renderer(kind, { compact = fn, expanded = fn }) -> remove()
function ui.renderer(kind, r)
	local st = ui._renderer_stacks[kind] or {}
	ui._renderer_stacks[kind] = st
	table.insert(st, r)
	return function()
		local i = table.find(st, r)
		if i then
			table.remove(st, i)
		end
	end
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
	return ui.Indent(
		{ ui.Span("> "):hl("MareUserPrompt") },
		ui.Paragraph(ui.Line({ ui.Span(text):hl("MareUserMessage") }))
	)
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
		ui.Span("✻ "):hl("MareThinking"),
		ui.Span(("Thought for %.1fs"):format(secs)):hl("MareThinking"),
	})
end
--- expanded form (Ctrl+T)
function ui.Thinking:expanded(text, secs)
	local r = ui._renderers["message:thinking"]
	if r and r.expanded then
		return r.expanded(text, secs)
	end
	return ui.Lines({ ui.Line({ ui.Span("✻ Thinking"):hl("MareThinking") }), ui.Indent("  ", ui.Markdown(text)) })
end

ui.Notice = {}
function ui.Notice:render(text, level)
	local hl = ({ error = "MareError", warning = "MareWarning", success = "MareSuccess" })[level] or "MareMuted"
	return ui.Paragraph(ui.Line({ ui.Span("● "):hl(hl), ui.Span(text):hl(hl) }), { ui.Span("  ") })
end

---------------------------------------------------------------------------
-- tool calls: "● Name(args)" header + "⎿ result" body
---------------------------------------------------------------------------
ui.ToolCall = {}

--- header(summary, state) — state: "running" | "ok" | "error"
function ui.ToolCall:header(summary, state)
	local name, rest = string.match(summary, "^([%w_%-%.:]+)(%(.*)$")
	local label = name and { ui.Span(name):hl("MareToolName"), ui.Span(rest):hl("MareToolArgs") }
		or { ui.Span(summary):hl("MareToolName") }
	if state == "running" then
		return ui.Spinner(label)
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
	return ui.Clip(node, 5)
end

--- render(call, result, expanded, ctx) → full node. ctx = { summary, tool (definition) }
function ui.ToolCall:render(call, result, expanded, info)
	local state = result == nil and "running" or (result.is_error and "error" or "ok")
	local head = self:header(info.summary, state)
	if result == nil then
		if info.live then
			return ui.Lines({
				head,
				self:body(ui.Clip(ui.Paragraph(ui.Line({ ui.Span(info.live):hl("MareToolResult") })), 5, true)),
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
	local list = side == self.RIGHT and self._right or self._left
	list[#list + 1] = { fn, id = self._inc, order = order or 1000 }
	table.sort(list, function(a, b)
		return a.order < b.order
	end)
	if ui.Status._redraw then
		ui.Status._redraw()
	end
	return self._inc
end

function ui.Status:children_remove(id, side)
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
-- editor decoration
---------------------------------------------------------------------------
ui.Editor = {
	prompt = "> ",
	placeholder = "Ask mare anything… (@ files, / commands)",
	busy_placeholder = "Steer the agent… (alt+enter: queue follow-up)",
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
	local i = ui.select({ title = prompt, items = { "Yes", "No" }, selected = default == false and 2 or 1 })
	return i == 1
end

---------------------------------------------------------------------------
-- keymaps (vim.keymap-style). Actions are core action names ("transcript", "interrupt",
-- "follow-up", "complete", "newline", "clear-or-quit", "quit-if-empty", "quit", "redraw")
-- or Lua functions.
---------------------------------------------------------------------------
mare.keymap = { _maps = {}, _fns = {}, _n = 0 }

local function rebind(key)
	local st = mare.keymap._maps[key]
	local top = st and st[#st]
	if top then
		ui.bind(key, top.action)
	else
		mare.keymap._maps[key] = nil
		ui.unbind(key)
	end
end

--- set(mode, key, action, opts) -> handle. mode: "editor". key: "<C-t>" or "ctrl+t".
--- Bindings stack per key: removing one (keymap.del or its owner being disposed) restores the
--- previous binding.
function mare.keymap.set(mode, key, action, opts)
	key = ui.normalize_key(key)
	local id = action
	if type(action) == "function" then
		mare.keymap._n = mare.keymap._n + 1
		id = "fn:" .. mare.keymap._n
		mare.keymap._fns[id] = action
	end
	local entry = {
		mode = mode or "editor",
		action = id,
		desc = opts and opts.desc or (type(action) == "string" and action or nil),
	}
	local st = mare.keymap._maps[key] or {}
	mare.keymap._maps[key] = st
	table.insert(st, entry)
	ui.bind(key, id)
	return { key = key, entry = entry }
end

--- del(mode, key): remove the current (topmost) binding of key; the previous one comes back.
function mare.keymap.del(_, key)
	key = ui.normalize_key(key)
	local st = mare.keymap._maps[key]
	if st and #st > 0 then
		local e = table.remove(st)
		mare.keymap._fns[e.action] = nil
	end
	rebind(key)
end

--- remove a specific binding (returned by set) — used for plugin-scoped keys
function mare.keymap._remove(handle)
	local st = mare.keymap._maps[handle.key]
	if not st then
		return
	end
	local i = table.find(st, handle.entry)
	if i then
		table.remove(st, i)
		mare.keymap._fns[handle.entry.action] = nil
	end
	rebind(handle.key)
end

--- list() -> { {key, mode, desc} } (active bindings)
function mare.keymap.list()
	local out = {}
	for k, st in pairs(mare.keymap._maps) do
		local m = st[#st]
		if m then
			out[#out + 1] = { key = k, mode = m.mode, desc = m.desc or m.action }
		end
	end
	table.sort(out, function(a, b)
		return a.key < b.key
	end)
	return out
end

-- default bindings go through the same API, so they can be changed or deleted
local defaults = {
	{ "<Esc>", "interrupt", "interrupt the agent" },
	{ "<C-t>", "transcript", "expanded transcript" },
	{ "<C-c>", "clear-or-quit", "clear input / quit" },
	{ "<C-d>", "quit-if-empty", "quit when input is empty" },
	{ "<C-l>", "redraw", "redraw" },
	{ "<M-CR>", "follow-up", "queue a follow-up message" },
	{ "<Tab>", "complete", "complete @file or /command" },
	{ "<C-g>", "external-editor", "edit the input in $EDITOR" },
	{ "<C-v>", "paste-image", "attach an image from the clipboard" },
}
for _, d in ipairs(defaults) do
	mare.keymap.set("editor", d[1], d[2], { desc = d[3] })
end
