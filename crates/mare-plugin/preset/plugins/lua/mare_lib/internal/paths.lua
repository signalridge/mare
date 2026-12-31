-- mare_lib.internal.paths: internal part of mare_lib, not public API; require("mare_lib") instead.
-- Paths: working-directory relative paths, session file/attachment paths and project-relative file
-- resolution. Called once per mare_lib load with its table `M`; installs these fields there.
return function(M)
	--- `p` relative to the working directory when it lies below it, else `p` unchanged (on Windows
	--- whatever the spelling: `\` or `/`, case, `\\?\`; mare.fs.relative).
	function M.rel(p)
		return mare.fs.relative(p)
	end

	--- Planned JSONL file path for a session `id` inside `dir`.
	function M.session_file_path(dir, id)
		local sep = mare.fs and mare.fs.sep or "/"
		local base = dir:sub(-1)
		local file = ("%s_%s.jsonl"):format(mare.date("%Y-%m-%dT%H-%M-%S"), string.sub(id, -8))
		if base == "/" or (mare.os == "windows" and base == "\\") then
			return dir .. file
		end
		return dir .. sep .. file
	end

	--- Sibling `.attachments` directory for a session JSONL `path`.
	function M.attachments_dir(path)
		local plain = (mare and mare.store and mare.store.plain_path) and mare.store.plain_path(path) or path
		return (plain:gsub("%.jsonl$", "")) .. ".attachments"
	end

	--- True when `path` is project-relative (not `~...`, `/...`, `\\...` on Windows, or a drive path `X:\`/`X:/`).
	function M.is_project_relative(path)
		if type(path) ~= "string" or path == "" then
			return false
		end
		if path:match("^~") or path:match("^/") or path:match("^%a:[/\\]") then
			return false
		end
		if mare.os == "windows" and path:match("^\\") then
			return false
		end
		return true
	end

	local function mare_dir_rejected(root)
		if mare.project and mare.project.rejected then
			for _, r in ipairs(mare.project.rejected) do
				if r == root .. "/.mare" or r == root .. "\\.mare" then
					return true
				end
			end
		end
		return false
	end

	--- Resolve `rel` inside `mare.project.root`, returning nil when no project resource root
	--- exists or when `rel` targets a rejected `.mare` symlink.
	function M.project_file(rel)
		local root = mare.project and mare.project.root
		if type(root) ~= "string" or root == "" or type(rel) ~= "string" or rel == "" then
			return nil
		end
		local norm = rel:gsub("^%.[/\\]", "")
		if (norm == ".mare" or norm:match("^%.mare[/\\]")) and mare_dir_rejected(root) then
			return nil
		end
		if norm:match("^%.mare[/\\]") then
			local entry = mare.fs.stat(root .. "/.mare")
			if entry and entry.kind == "file" then
				return nil
			end
		end
		return root .. "/" .. rel
	end

	--- Resolve a directory option entry: project-relative entries resolve inside `mare.project.root`
	--- (or nil when no root / rejected `.mare`), while `~`/absolute entries resolve via `mare.fs.resolve`.
	function M.resolve_project_dir(entry)
		if type(entry) ~= "string" or entry == "" then
			return nil
		end
		if M.is_project_relative(entry) then
			return M.project_file(entry)
		end
		return mare.fs.resolve(entry)
	end
end
