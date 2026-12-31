-- statusline.visibility: segment visibility state and `/statusline` picker;
-- part of the `statusline` plugin (plugins/statusline.lua).
local T = mare.i18n.bind("statusline")
local M = {}

local function segments()
	return {
		{ "mode", T("permission mode capsule (READ / AUTO / FULL)") },
		{ "model", T("model name") },
		{ "effort", T("reasoning effort next to the model") },
		{ "speed", T("the model's speed when it is not the standard one (Fast)") },
		{ "context", T("context window gauge") },
		{ "cwd", T("working directory (wide terminals)") },
		{ "branch", T("git branch") },
		{ "pr", T("the branch's pull request (gh)") },
		{ "changes", T("number of changed files") },
		{ "cost", T("session cost") },
		{ "quota", T("subscription quota left") },
		{ "tips", T("rotating usage tips") },
	}
end

function M.invalidate_all(ctx)
	for _, id in ipairs({ "left", "right" }) do
		ctx.ui:invalidate(id)
	end
end

function M.open_picker(ctx, hidden, shown)
	ctx:spawn(function()
		local list_segments = segments()
		---@type mare.SelectItem[]
		local items = {}
		for i, sg in ipairs(list_segments) do
			items[i] = { label = sg[1], detail = sg[2], checked = shown(sg[1]) }
		end
		local indices = ui.select({
			title = T("Status bar segments"),
			items = items,
			multi = true,
			accept_label = T("apply"),
		})
		if not indices then
			return
		end
		assert(type(indices) == "table", "multi-select must return an array")
		local selected = {}
		for _, i in ipairs(indices) do
			selected[i] = true
		end
		local list = {}
		for i, sg in ipairs(list_segments) do
			hidden[sg[1]] = not selected[i] or nil
			if hidden[sg[1]] then
				list[#list + 1] = sg[1]
			end
		end
		require("mare_lib").save_state(ctx, "statusline_hidden", list, true)
		M.invalidate_all(ctx)
	end)
end

return M
