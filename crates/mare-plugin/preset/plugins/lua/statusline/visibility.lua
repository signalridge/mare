-- statusline.visibility: segment visibility state and `/statusline` picker;
-- part of the `statusline` plugin (plugins/statusline.lua).
local M = {}

local SEGMENTS = {
	{ "mode", "permission mode capsule (READ / AUTO / FULL)" },
	{ "model", "model name" },
	{ "effort", "reasoning effort next to the model" },
	{ "context", "context window gauge" },
	{ "cwd", "working directory (wide terminals)" },
	{ "branch", "git branch" },
	{ "pr", "the branch's pull request (gh)" },
	{ "changes", "number of changed files" },
	{ "cost", "session cost" },
	{ "quota", "subscription quota left" },
}

local function load_hidden(cfg)
	local hidden = {}
	for _, n in ipairs(type(cfg.hidden) == "table" and cfg.hidden or {}) do
		hidden[n] = true
	end
	local ok, st = pcall(mare.state.read)
	local saved = ok and type(st) == "table" and st.statusline_hidden
	if type(saved) == "table" then
		hidden = {}
		for _, n in ipairs(saved) do
			hidden[n] = true
		end
	end
	return hidden
end

function M.invalidate_all(ctx)
	for _, id in ipairs({ "left", "right", "cost", "quota" }) do
		ctx.ui:invalidate(id)
	end
end

function M.setup(ctx, cfg)
	local hidden = load_hidden(cfg)
	local function shown(n)
		return not hidden[n]
	end

	-- registered while the optional `commands` service is up (a child fiber on the cordis tree)
	ctx:inject({ "commands" }, function(ctx)
		ctx.commands:register("statusline", {
			description = "Choose the status bar's segments (saved)",
			run = function()
				ctx:spawn(function()
					local at = 1
					while true do
						local items = {}
						for i, sg in ipairs(SEGMENTS) do
							items[i] = { label = (shown(sg[1]) and "[x] " or "[ ] ") .. sg[1], detail = sg[2] }
						end
						local i = ui.select({
							title = "Status bar segments (Enter toggles, Esc closes)",
							items = items,
							selected = at,
						})
						if not i then
							break
						end
						at = i
						local n = SEGMENTS[i][1]
						hidden[n] = not hidden[n] or nil
						local list = {}
						for _, sg in ipairs(SEGMENTS) do
							if hidden[sg[1]] then
								list[#list + 1] = sg[1]
							end
						end
						require("mare_lib").save_state(ctx, "statusline_hidden", list, true)
						M.invalidate_all(ctx)
					end
				end)
			end,
		})
	end)

	return shown
end

return M
