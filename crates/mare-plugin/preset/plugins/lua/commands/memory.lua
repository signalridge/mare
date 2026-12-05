-- /memory: implementation of the command registered by plugins/commands.lua; loaded on first use
-- . Runs in the commands plugin's env. The instruction files ("memory": AGENTS.md
-- and related instruction files) that the context plugin loads — the user file in
-- the config dir and the project chain — with sizes; Enter shows one. `/memory add [--user]
-- <text>` appends a bullet to the project's AGENTS.md (or the user one), creating it if needed.
-- The system prompt is built once per session: an added note
-- reaches the model from the next session (/new) on, and the command says so.

-- a path's parent directory: Windows paths (mare.cwd, the context plugin's file paths) use `\`
-- and may mix in `/`; elsewhere `\` is an ordinary file name character (as in
-- context/instructions.lua)
local PARENT = mare.os == "windows" and "^(.*)[/\\][^/\\]+$" or "^(.*)/[^/]+$"

local function project_root()
	local d = mare.cwd
	while d and d ~= "" do
		local gitdir, stop = mare.fs.git_dir(d)
		if gitdir then
			return d
		elseif stop then
			break -- an invalid `.git` file: not a repository, as Git's discovery sees it
		end
		d = string.match(d, PARENT)
	end
	return mare.cwd
end

local function add(ctx, args)
	local user = false
	if args == "--user" or string.find(args, "^%-%-user%s") then
		user = true
		args = string.match(args, "^%-%-user%s*(.*)$")
	end
	local text = string.match(args or "", "^%s*(.-)%s*$")
	if text == "" then
		local msg = "Usage: /memory add [--user] <text>"
		ui.notify(msg, "warning")
		return false, msg
	end
	text = string.gsub(text, "%s*\n%s*", " ")
	local path = (user and mare.paths.config or project_root()) .. "/AGENTS.md"
	local cur = mare.fs.read(path) or ""
	local sep = (cur == "" or string.sub(cur, -1) == "\n") and "" or "\n"
	local okw, err = pcall(mare.fs.write, path, cur .. sep .. "- " .. text .. "\n", { atomic = true })
	if not okw then
		local msg = "Not saved: " .. tostring(err)
		ui.notify(msg, "error")
		return false, msg
	end
	local msg = ("Added to %s — applies from the next session (/new)"):format(ui.display_path(path, 60))
	ui.notify(msg, "success")
	return msg
end

return function(ctx, args)
	local word, rest = string.match(args or "", "^(%S*)%s*(.-)$")
	if word == "add" then
		return add(ctx, rest)
	elseif word ~= "" then
		local msg = "Usage: /memory, or /memory add [--user] <text>"
		ui.notify(msg, "warning")
		return false, msg
	end
	local okc, C = pcall(ctx.get, ctx, "context")
	if not okc or not C then
		local msg = "The context plugin is off: no instruction files are loaded"
		ui.notify(msg, "info")
		return msg
	end
	local files = C:files() or {}
	---@type mare.SelectItem[]
	local items = {}
	local nodes = {}
	local have_user, have_root = false, false
	local root = project_root()
	for _, f in ipairs(files) do
		have_user = have_user or f.scope == "user"
		have_root = have_root or (string.match(f.path, PARENT) == root)
		items[#items + 1] = {
			label = ui.display_path(f.path, 60),
			detail = ("%s · %d bytes%s"):format(
				f.scope or "project",
				#(f.content or ""),
				f.omitted and " · over budget" or ""
			),
		}
		nodes[#nodes + 1] = f
	end
	if not have_user then
		items[#items + 1] =
			{ label = ui.display_path(mare.paths.config .. "/AGENTS.md", 60), detail = "user · not created yet" }
		nodes[#nodes + 1] = { path = mare.paths.config .. "/AGENTS.md", missing = true }
	end
	if not have_root then
		items[#items + 1] = { label = ui.display_path(root .. "/AGENTS.md", 60), detail = "project · not created yet" }
		nodes[#nodes + 1] = { path = root .. "/AGENTS.md", missing = true }
	end
	if (mare.mode == "rpc" or mare.mode == "acp") and not (ui.connected and ui.connected()) then
		local out = { "Memory (instruction files):" }
		for _, it in ipairs(items) do
			out[#out + 1] = ("- %s (%s)"):format(it.label, it.detail)
		end
		out[#out + 1] = "Use /memory add [--user] <text> to append."
		return table.concat(out, "\n")
	end
	local i = ui.select({ title = "Memory (instruction files) · /memory add <text> to append", items = items })
	local f = i and nodes[i]
	if not f then
		return
	end
	if f.missing then
		ui.notify(
			("%s doesn't exist yet: /memory add%s <text> creates it"):format(
				ui.display_path(f.path, 60),
				f.path == mare.paths.config .. "/AGENTS.md" and " --user" or ""
			)
		)
		return
	end
	ui.overlay(ui.display_path(f.path, 60), ui.Markdown(f.content or ""))
end
