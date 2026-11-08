-- tools-apply-patch: Codex's apply_patch format (default edit tool for GPT models).
local DESCRIPTION =
	[[Use the `apply_patch` tool to edit files. The patch language is a stripped-down, file-oriented diff format:

*** Begin Patch
[ one or more file sections ]
*** End Patch

Each file section starts with one of:
*** Add File: <path>      — every following line starts with `+` (the new file's content)
*** Delete File: <path>   — nothing follows
*** Update File: <path>   — optionally followed by `*** Move to: <new path>`, then one or more hunks

Each hunk starts with `@@` (optionally followed by a class/function header to locate the change),
then lines prefixed with ` ` (context), `-` (removed) or `+` (added). Show ~3 lines of context
around each change; do not use line numbers. Paths are relative to the working directory.

Example:
*** Begin Patch
*** Update File: src/app.py
@@ def greet():
-    print("Hi")
+    print("Hello, world!")
*** End Patch]]

return {
	name = "tools-apply-patch",
	inject = { "tools" },
	optional = { "context" },
	apply = function(ctx)
		local tools = ctx.tools
		-- usage guide as a system-prompt section, only for models that use apply_patch (GPT family)
		if ctx.context then
			ctx.context:section({
				name = "apply_patch",
				order = 150,
				text = DESCRIPTION,
				when = function(model)
					return tools:edit_mode(model) == "apply_patch"
				end,
			})
			-- GPT family: a few rules from Codex's base prompt (codex-rs/core, Apache-2.0)
			ctx.context:section({
				name = "gpt_rules",
				order = 210,
				text = table.concat({
					"- Prefer `rg` / `rg --files` for searching text and files; they are much faster than grep/find.",
					"- The worktree may contain changes you did not make. Never revert or discard them unless the user asks.",
					"- Never run destructive git commands such as `git reset --hard` or `git checkout --` unless the user explicitly asks.",
				}, "\n"),
				when = function(model)
					local id = model and string.lower(model.id or "") or ""
					return (model and model.provider == "openai") or id:find("gpt", 1, true) ~= nil
				end,
			})
		end
		tools:register("apply_patch", {
			enabled = function(_, mode)
				return mode == "apply_patch"
			end,
			snippet = "Edit files with patches (add, update, delete, move)",
			description = "Edit files with a patch (*** Begin Patch … *** End Patch). See the apply_patch section for the format.",
			parameters = {
				type = "object",
				properties = {
					input = { type = "string", description = "The entire patch, from *** Begin Patch to *** End Patch" },
				},
				required = { "input" },
			},
			summary = function(a)
				local files = {}
				for kind, path in string.gmatch(a.input or "", "%*%*%* (%a+) File: ([^\r\n]-)%s*\r?\n") do
					files[#files + 1] = path
				end
				return ("Patch(%s)"):format(table.concat(files, ", "))
			end,
			execute = function(a)
				local res, err = mare.text.apply_patch(a.input)
				if not res then
					return { content = "apply_patch failed: " .. tostring(err), is_error = true }
				end
				return {
					content = "Success. Updated the following files:\n" .. res.summary,
					details = { changes = res.changes },
				}
			end,
			render = function(a, res)
				if res.is_error or not res.details then
					return nil
				end
				local out = {}
				for _, ch in ipairs(res.details.changes) do
					local path = ch.move_to or ch.path
					local cwd = mare.cwd .. "/"
					if string.sub(path, 1, #cwd) == cwd then
						path = string.sub(path, #cwd + 1)
					end
					if ch.kind == "delete" then
						out[#out + 1] = ui.Line({ ui.Span("Deleted " .. path):hl("MareMuted") })
					else
						out[#out + 1] = ui.Diff({ old = ch.old or "", new = ch.new or "", path = path })
					end
				end
				return ui.Lines(out)
			end,
		})
	end,
}
