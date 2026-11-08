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

-- Codex's Lark grammar for the freeform apply_patch tool, verbatim
-- (codex-rs/core/src/tools/handlers/apply_patch.lark, Apache-2.0 — see THIRD_PARTY_NOTICES.md)
local APPLY_PATCH_LARK = [==[
start: begin_patch hunk+ end_patch
begin_patch: "*** Begin Patch" LF
end_patch: "*** End Patch" LF?

hunk: add_hunk | delete_hunk | update_hunk
add_hunk: "*** Add File: " filename LF add_line+
delete_hunk: "*** Delete File: " filename LF
update_hunk: "*** Update File: " filename LF change_move? change?

filename: /(.+)/
add_line: "+" /(.*)/ LF -> line

change_move: "*** Move to: " filename LF
change: (change_context | change_line)+ eof_line?
change_context: ("@@" | "@@ " /(.+)/) LF
change_line: ("+" | "-" | " ") /(.*)/ LF
eof_line: "*** End of File" LF

%import common.LF
]==]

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
				-- excerpts from Codex core/gpt_5_codex_prompt.md (General, Editing constraints, final
				-- answer formatting); no plan-tool rules since mare has no update_plan tool
				text = table.concat({
					"## General",
					"- When searching for text or files, prefer `rg` or `rg --files`; they are much faster than grep/find.",
					"",
					"## Editing constraints",
					"- Default to ASCII when editing or creating files unless the file already uses other characters.",
					"- Use apply_patch for single-file edits; not for generated changes (formatters, lockfiles) or bulk search-and-replace.",
					"- You may be in a dirty git worktree. Never revert changes you did not make unless the user asks; if they are in files you must touch, work with them.",
					"- If you notice unexpected changes you didn't make, stop and ask the user how to proceed.",
					"- Never use destructive commands like `git reset --hard` or `git checkout --` unless the user asks. Do not amend commits unless asked.",
					"",
					"## Final answer",
					"- Plain text; be concise. Use short headers or `-` bullets only when they help scanning; no nested bullets.",
					"- Wrap commands, paths and identifiers in backticks; reference files as `path:line`.",
					"- Don't dump large files you wrote; summarize what changed and suggest next steps (tests, build) when relevant.",
				}, "\n"),
				when = function(model)
					local id = model and string.lower(model.id or "") or ""
					return (model and model.provider == "openai") or id:find("gpt", 1, true) ~= nil
				end,
			})
		end
		tools:register("apply_patch", {
			side_effect = "write",
			idempotent = false,
			enabled = function(_, mode)
				return mode == "apply_patch"
			end,
			snippet = "Edit files with patches (add, update, delete, move)",
			description = "Edit files with a patch (*** Begin Patch … *** End Patch). See the apply_patch section for the format.",
			-- Providers that support custom tools (OpenAI Responses) declare this as a freeform
			-- grammar tool (Codex apply_patch_spec.rs); others fall back to the JSON schema below,
			-- with the patch text in `input`. The provider decides — nothing is hard-wired here.
			freeform = {
				description = "The `apply_patch` tool can be used to edit files. This is a FREEFORM tool, so do not wrap the patch in JSON.",
				syntax = "lark",
				definition = APPLY_PATCH_LARK,
			},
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
