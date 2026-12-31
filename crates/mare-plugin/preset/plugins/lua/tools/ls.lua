-- tools.ls: the `ls` tool, registered after the shell tools; part of the `tools` plugin. `h` are the
-- helpers it shares with `read` (tools.file_tools).
return function(D, h)
	local LS_LIMIT = 500
	local lib = require("mare_lib")
	local tools, ctx = D.registry.tools, D.ctx
	local abs = D.file_guard.abs
	tools.register(tools, ctx, "ls", {
		access = function(a)
			return { { kind = "file", op = "read", path = a.path or ".", recursive = false } }
		end,
		target = { "fs" },
		side_effect = "read",
		snippet = "List directory contents",
		description = "List a directory (dirs end with /). Includes dotfiles; up to "
			.. LS_LIMIT
			.. " entries by default.",
		parameters = {
			type = "object",
			additionalProperties = false,
			properties = {
				path = { type = "string", description = "Directory (default: cwd)" },
				limit = { type = "integer", description = "Maximum entries (default " .. LS_LIMIT .. ")" },
			},
		},
		summary = function(a)
			return h.tool_summary("List", a.path or ".")
		end,
		execute = function(a, t)
			local verr = lib.validate_positive_int("ls", "limit", a.limit)
			if verr then
				return verr
			end
			---@type mare.Target?
			local target = nil
			if t and t.target and not t.target:is_local() then
				target = t.target
			end
			local fs = target and target.fs or mare.fs
			local dir = target and target.fs.resolve(a.path or ".", t.cwd) or abs(a.path or ".")
			local st, serr, skind = fs.stat(dir)
			if target and h.is_env_err(skind) then
				return h.env_error_result(target:id(), serr, skind)
			end
			if not st then
				return { content = "Not found: " .. (a.path or "."), is_error = true }
			end
			if st.kind ~= "dir" then
				return { content = "Not a directory: " .. (a.path or "."), is_error = true }
			end
			local entries, err_res = h.list_dir_checked(dir, a.path or ".", target)
			if not entries then
				return err_res
			end
			local limit = a.limit or LS_LIMIT
			local out, n = {}, 0
			for _, e in ipairs(entries) do
				n = n + 1
				if n <= limit then
					out[#out + 1] = e.name .. (e.kind == "dir" and "/" or "")
				end
			end
			if n > limit then
				out[#out + 1] = ("[… %d more entr%s]"):format(n - limit, n - limit == 1 and "y" or "ies")
			end
			if n == 0 then
				out[1] = "(empty directory)"
			end
			return { content = table.concat(out, "\n"), details = { count = n } }
		end,
		render = function(_, res)
			local count = res.details and res.details.count or 0
			return ui.Line({
				ui.Span(("Listed %d entr%s"):format(count, count == 1 and "y" or "ies")):hl("MareMuted"),
			})
		end,
	})
end
