-- commands.completion: input routing and completion for `/` commands and path arguments;
-- part of the `commands` plugin (plugins/commands.lua).
local T = mare.i18n.bind("commands")
-- availability checks load on the first completion, not at startup
local avail_module = require("mare_lib").lazy(function()
	return require("commands.availability")
end)
local avail = setmetatable({}, {
	__index = function(_, k)
		return avail_module()[k]
	end,
})

local M = {}

local function complete_commands(ctx, commands, ev)
	local tok = ev.token or ""
	local items = {}
	local running = avail.busy(ctx)
	for _, d in ipairs(commands:list().data) do
		if string.find("/" .. d.name, tok, 1, true) == 1 then
			-- `args` = grey hint ("[model]"); `auto_execute` defaults to true when there are
			-- no required arguments (no `args` or only optional `[...]` placeholders): Enter
			-- runs them right away, otherwise Enter completes and waits for the required argument.
			local auto = d.auto_execute
			if auto == nil then
				auto = d.args == nil or d.args:gsub("%b[]", ""):match("^%s*$") ~= nil
			end
			local _, blocked = avail.refusal(ctx, d, running)
			local detail = d.description
			if blocked == "idle" then
				detail = (d.description or "") .. T(" (after this turn)")
			elseif blocked then
				detail = (d.description or "") .. T(" (unavailable here)")
			end
			items[#items + 1] = {
				icon = ui.icon("command"),
				style = blocked and "MareDim" or "MareAccent",
				label = "/" .. d.name,
				insert = "/" .. d.name .. " ",
				detail = detail,
				hint = d.args,
				auto_execute = auto,
			}
		end
	end
	return items
end

--- Argument completion: a command's `complete(prefix)` answers Tab on its argument.
--- A failing `complete` offers nothing instead of breaking completion.
local function complete_arguments(reg, ev)
	if ev.line_index ~= 0 or (ev.start or 0) <= 0 then
		return nil
	end
	local name = string.match(ev.text or "", "^/([^/%s]+)%s")
	if not name then
		return nil
	end
	local def = reg.resolve(name)
	if not def or not def.complete then
		return nil
	end
	local ok, items = pcall(def.complete, ev.token or "")
	if not ok or type(items) ~= "table" then
		return nil
	end
	local out = {}
	for _, item in ipairs(items) do
		if type(item) == "table" and item.label then
			out[#out + 1] = {
				label = item.label,
				insert = item.insert or item.label,
				detail = item.detail,
				icon = item.icon or ui.icon("command"),
				style = item.style or "MareAccent",
			}
		end
	end
	return #out > 0 and out or nil
end

local function complete_paths(ev)
	local tok = ev.token or ""
	if tok == "" then
		return nil
	end
	local dir, base
	if tok == "~" then
		dir, base = mare.os == "windows" and "~\\" or "~/", ""
	else
		local pattern = mare.os == "windows" and "^(.*[/\\])([^/\\]*)$" or "^(.*/)([^/]*)$"
		dir, base = string.match(tok, pattern)
		if not dir then
			dir, base = "", tok
		end
	end
	local list_dir = dir == "" and "." or dir
	local dir_sep = (mare.os == "windows" and string.sub(dir, -1) == "\\") and "\\" or "/"
	local items = {}
	for _, e in ipairs(mare.fs.list(list_dir) or {}) do
		if
			string.sub(e.name, 1, #base) == base
			and (string.sub(base, 1, 1) == "." or string.sub(e.name, 1, 1) ~= ".")
		then
			local p = dir .. e.name .. (e.kind == "dir" and dir_sep or "")
			items[#items + 1] = { label = p, insert = p, icon = ui.file_icon(p), style = ui.filetype_style(p) }
			if #items >= 50 then
				break
			end
		end
	end
	return #items > 0 and items or nil
end

local function normalize_image(img)
	if type(img) ~= "table" then
		return nil
	end
	if (img.type == nil or img.type == "image") and type(img.mime) == "string" and type(img.data) == "string" then
		return {
			type = "image",
			mime = img.mime,
			data = img.data,
			path = type(img.path) == "string" and img.path or nil,
		}
	end
	return nil
end

local function normalize_markers(raw)
	if type(raw) ~= "table" then
		return nil
	end
	local out = {}
	for _, m in ipairs(raw) do
		if
			type(m) == "table"
			and type(m.text) == "string"
			and type(m.offset) == "number"
			and m.offset % 1 == 0
			and m.offset >= 0
		then
			out[#out + 1] = { text = m.text, offset = m.offset }
		end
	end
	return #out > 0 and out or nil
end

local function is_image_block(b)
	return type(b) == "table" and b.type == "image" and type(b.mime) == "string" and type(b.data) == "string"
end

local function inc_image_count(counts, b)
	if not is_image_block(b) then
		return
	end
	local path_key = type(b.path) == "string" and b.path or false
	local by_path = counts[b.mime]
	if not by_path then
		by_path = {}
		counts[b.mime] = by_path
	end
	local by_data = by_path[path_key]
	if not by_data then
		by_data = {}
		by_path[path_key] = by_data
	end
	by_data[b.data] = (by_data[b.data] or 0) + 1
end

local function take_image_match(counts, b)
	if not is_image_block(b) then
		return false
	end
	local path_key = type(b.path) == "string" and b.path or false
	local by_path = counts[b.mime]
	local by_data = by_path and by_path[path_key]
	local n = by_data and by_data[b.data] or 0
	if n > 0 then
		by_data[b.data] = n - 1
		return true
	end
	return false
end

function M.register(ctx, reg)
	local commands = reg.commands
	-- route input: a step of ui's ordered submit chain,
	-- registered while the ui service is up
	ctx:inject({ "ui" }, function(sub)
		sub.ui:handler("submit", "commands", { order = 20 }, function(ev)
			local text = ev.text or ""
			if string.match(text, "^/%s*$") then
				ui.notify(T("Type a command name after / (or /help)"), "info")
				ev.handled = true
				return true
			end
			if string.sub(text, 1, 1) == "/" and not string.find(string.sub(text, 1, 40), "^/%S*/") then
				local args = string.match(text, "^/%S*%s*(.-)%s*$") or ""
				local content = {}
				local content_image_counts = {}
				local placed_text = false
				if type(ev.content) == "table" then
					for _, b in ipairs(ev.content) do
						if type(b) == "table" and type(b.type) == "string" then
							if b.type == "text" then
								if not placed_text then
									content[#content + 1] = { type = "text", text = args }
									placed_text = true
								end
							else
								content[#content + 1] = b
								inc_image_count(content_image_counts, b)
							end
						end
					end
				end
				if not placed_text then
					table.insert(content, 1, { type = "text", text = args })
				end
				local images = {}
				for _, img in ipairs(ev.images or {}) do
					local norm = normalize_image(img)
					if norm then
						images[#images + 1] = norm
						if not take_image_match(content_image_counts, norm) then
							content[#content + 1] = {
								type = "image",
								mime = norm.mime,
								data = norm.data,
								path = norm.path,
							}
						end
					end
				end
				local draft_id = type(ev.draft_id) == "string" and ev.draft_id or nil
				local has_consumed_draft = draft_id ~= nil or (mare.mode ~= "rpc" and ev.draft_consumed ~= false)
				local input = {
					content = content,
					delivery = ev.mode or "auto",
					draft_text = has_consumed_draft and text or nil,
					images = #images > 0 and images or nil,
					image_markers = normalize_markers(ev.image_markers),
					draft_id = draft_id,
				}
				local handled, res = reg.run_local(text, input)
				ev.handled = handled
				if res ~= nil then
					ev.result = res
				end
			end
			return ev.handled == true
		end)

		-- completion for "/..."
		sub.ui:completion_register({
			name = "commands",
			triggers = { "/" },
			min_prefix = 0,
			score_offset = 10,
			enabled = function(ev)
				local tok = ev.token or ""
				return ev.start == 0 and ev.line_index == 0 and string.sub(tok, 1, 1) == "/"
			end,
			complete = function(ev)
				return complete_commands(ctx, commands, ev)
			end,
		})

		-- path completion for arguments (Tab): ./x, ../x, ~/x, /x, dir/x
		sub.ui:completion_register({
			name = "paths",
			triggers = {},
			score_offset = 0,
			enabled = function(ev)
				local tok = ev.token or ""
				if ev.start == 0 and ev.line_index == 0 then
					return false
				end
				if string.sub(tok, 1, 1) == "@" then
					return false
				end
				return string.find(tok, "/", 1, true) ~= nil
					or (mare.os == "windows" and string.find(tok, "\\", 1, true) ~= nil)
					or string.find(tok, "^~") ~= nil
					or string.find(tok, "^%.") ~= nil
			end,
			complete = function(ev)
				return complete_paths(ev)
			end,
		})
	end)

	-- argument completion for "/<command> <arg>"
	ctx:on("input/complete", function(ev)
		return complete_arguments(reg, ev)
	end)
end

return M
