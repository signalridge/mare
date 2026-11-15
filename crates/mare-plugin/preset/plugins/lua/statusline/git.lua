-- statusline.git: branch detection and background git/PR stats refresh;
-- part of the `statusline` plugin (plugins/statusline.lua).
local M = {}

function M.branch()
	local dir = mare.cwd
	while dir and dir ~= "" do
		local head = mare.fs.read(dir .. "/.git/HEAD")
		if head then
			return string.match(head, "ref: refs/heads/(%S+)") or string.sub(head, 1, 7)
		end
		local gitfile = mare.fs.read(dir .. "/.git")
		if gitfile then
			local gd = string.match(gitfile, "gitdir: (%S+)")
			local h = gd and mare.fs.read(mare.fs.resolve(gd) .. "/HEAD")
			if h then
				return string.match(h, "ref: refs/heads/(%S+)") or string.sub(h, 1, 7)
			end
		end
		-- the parent: Windows paths use `\` (and may mix in `/`), as in context/instructions.lua
		dir = string.match(dir, mare.os == "windows" and "^(.*)[/\\][^/\\]*$" or "^(.*)/[^/]*$")
	end
	return nil
end

function M.setup(ctx, cfg, S)
	S.branch = M.branch()
	S.changed = nil -- number of changed files
	S.pr = nil -- { number, url } of the branch's pull request
	S.pr_branch = nil -- the branch `pr` was looked up for

	local refreshing = false
	local function refresh_git()
		if refreshing or not S.branch or not ui.connected() then
			return
		end
		refreshing = true
		ctx:spawn(function()
			local dirty = false
			if cfg.changed_files then
				local ok, r = pcall(mare.proc.run, {
					cmd = "git",
					args = { "status", "--porcelain=v1", "--untracked-files=normal" },
					timeout_ms = cfg.git_timeout_ms,
					max_output = 1024 * 1024,
				})
				if ok and r and r.code == 0 and not r.timed_out then
					local n = 0
					for _ in string.gmatch(r.stdout or "", "[^\n]+") do
						n = n + 1
					end
					dirty = dirty or n ~= S.changed
					S.changed = n
				end
			end
			-- the pull request only when the branch changed (gh asks GitHub)
			if cfg.pr and S.pr_branch ~= S.branch and mare.proc.which and mare.proc.which("gh") then
				local looked = S.branch
				local ok, r = pcall(mare.proc.run, {
					cmd = "gh",
					args = { "pr", "view", "--json", "number,url" },
					timeout_ms = cfg.pr_timeout_ms,
					max_output = 64 * 1024,
				})
				local found = nil
				if ok and r and r.code == 0 and not r.timed_out then
					local okj, j = pcall(mare.json.decode, r.stdout or "")
					if okj and type(j) == "table" and j.number then
						found = { number = j.number, url = j.url }
					end
				end
				S.pr, S.pr_branch = found, looked
				dirty = true
			end
			refreshing = false
			if dirty then
				ctx.ui:invalidate("right")
			end
		end)
	end

	ctx:on("app/ready", refresh_git)
	return refresh_git
end

return M
