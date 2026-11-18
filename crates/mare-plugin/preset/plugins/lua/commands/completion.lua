-- commands.completion: input routing and completion for `/` commands and path arguments;
-- part of the `commands` plugin (plugins/commands.lua).
local avail = require("commands.availability")

local M = {}

local function complete_commands(ctx, commands, ev)
	local tok = ev.token or ""
	if ev.start ~= 0 or string.sub(tok, 1, 1) ~= "/" or ev.line_index ~= 0 then
		return nil
	end
	local items = {}
	local running = avail.busy(ctx)
	for _, d in ipairs(commands:list()) do
		if string.find("/" .. d.name, tok, 1, true) == 1 then
			-- `args` = grey hint ("[model]"); `auto_execute` defaults to true for commands
			-- without arguments: Enter runs them, otherwise Enter just completes
			local auto = d.auto_execute
			if auto == nil then
				auto = d.args == nil
			end
			local _, blocked = avail.refusal(ctx, d, running)
			local detail = d.description
			if blocked == "idle" then
				detail = (d.description or "") .. " (after this turn)"
			elseif blocked then
				detail = (d.description or "") .. " (unavailable here)"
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

local function complete_paths(ev)
	local tok = ev.token or ""
	if ev.start == 0 and ev.line_index == 0 then
		return nil
	end
	if not (string.find(tok, "/", 1, true) or string.find(tok, "^~") or string.find(tok, "^%.")) then
		return nil
	end
	if string.sub(tok, 1, 1) == "@" then
		return nil -- file-ref owns @mentions
	end
	local dir, base = string.match(tok, "^(.*/)([^/]*)$")
	if not dir then
		dir, base = "", tok
	end
	local list_dir = dir == "" and "." or dir
	if string.sub(list_dir, 1, 1) == "~" then
		list_dir = (os.getenv("HOME") or "") .. string.sub(list_dir, 2)
	end
	local items = {}
	for _, e in ipairs(mare.fs.list(list_dir) or {}) do
		if
			string.sub(e.name, 1, #base) == base
			and (string.sub(base, 1, 1) == "." or string.sub(e.name, 1, 1) ~= ".")
		then
			local p = dir .. e.name .. (e.kind == "dir" and "/" or "")
			items[#items + 1] = { label = p, insert = p, icon = ui.file_icon(p), style = ui.filetype_style(p) }
			if #items >= 50 then
				break
			end
		end
	end
	return #items > 0 and items or nil
end

function M.register(ctx, commands)
	-- route input: a step of ui's ordered submit chain (handoff cke-interface "Ordered chains"),
	-- registered while the ui service is up
	ctx:inject({ "ui" }, function(sub)
		sub.ui:handler("submit", "commands", { order = 20 }, function(ev)
			local text = ev.text or ""
			if string.sub(text, 1, 1) == "/" and not string.find(string.sub(text, 1, 40), "^/%S*/") then
				local handled, res = commands:run(text)
				ev.handled = handled
				if res ~= nil then
					ev.result = res
				end
			end
			return ev.handled == true
		end)
	end)

	-- completion for "/..."
	ctx:on("input/complete", function(ev)
		return complete_commands(ctx, commands, ev)
	end)

	-- path completion for arguments (Tab): ./x, ../x, ~/x, /x, dir/x
	ctx:on("input/complete", function(ev)
		return complete_paths(ev)
	end)
end

return M
