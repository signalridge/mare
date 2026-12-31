-- statusline.tips: rotating usage tips for the statusline `tips` segment.
local T = mare.i18n.bind("statusline")
local M = {}

M.DEFAULT_TIPS = {
	"Ctrl+T opens the full transcript",
	"/undo rewinds the conversation and file edits",
	"? lists all key bindings",
	"@ attaches files to your prompt",
	"! runs a shell command directly",
	"Ctrl+B moves a running command to the background",
	"/compact summarizes long conversations",
	"/model switches model or reasoning effort",
}

local function translate_tip(text)
	if text == "Ctrl+T opens the full transcript" then
		return T("Ctrl+T opens the full transcript")
	elseif text == "/undo rewinds the conversation and file edits" then
		return T("/undo rewinds the conversation and file edits")
	elseif text == "? lists all key bindings" then
		return T("? lists all key bindings")
	elseif text == "@ attaches files to your prompt" then
		return T("@ attaches files to your prompt")
	elseif text == "! runs a shell command directly" then
		return T("! runs a shell command directly")
	elseif text == "Ctrl+B moves a running command to the background" then
		return T("Ctrl+B moves a running command to the background")
	elseif text == "/compact summarizes long conversations" then
		return T("/compact summarizes long conversations")
	elseif text == "/model switches model or reasoning effort" then
		return T("/model switches model or reasoning effort")
	end
	return text
end

local function format_tip(text)
	if type(text) ~= "string" or text == "" then
		return nil
	end
	if string.sub(text, 1, 4) == "Tip:" then
		return text
	end
	return T("Tip: {text}", { text = translate_tip(text) })
end

local function resolve_list(opts)
	if opts == false then
		return nil, 12
	end
	local items = M.DEFAULT_TIPS
	local interval_s = 12
	if type(opts) == "table" then
		if type(opts.items) == "table" then
			items = opts.items
		elseif #opts > 0 then
			items = opts
		end
		if type(opts.interval_s) == "number" and opts.interval_s >= 1 then
			interval_s = opts.interval_s
		end
	end
	if #items == 0 then
		return nil, interval_s
	end
	return items, interval_s
end

function M.current(opts)
	local items, interval_s = resolve_list(opts)
	if not items then
		return nil
	end
	local step = math.max(1, interval_s)
	local idx = (math.floor(os.time() / step) % #items) + 1
	return format_tip(items[idx])
end

return M
