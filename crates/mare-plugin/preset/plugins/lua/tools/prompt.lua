-- tools.prompt: the `tools` system prompt section — one line per tool that has a snippet (pi:
-- "- read: Read file contents"); part of the `tools` plugin (plugins/tools.lua), loaded at the
-- end of its apply (SPEC §3.2.1). The tools' guidelines go into context's `rules` section.
return function(D)
	local ctx, tools = D.ctx, D.registry.tools
	-- tools applies before context (an optional dependency of context): registered through
	-- mare_lib.prompt_section, so `/reload context` doesn't reload this plugin
	require("mare_lib").prompt_section(ctx, {
		name = "tools",
		order = 100,
		interpolate = false, -- snippets of plugin and user tools: verbatim
		text = function(model)
			local lines = {}
			for _, t in ipairs(tools.snippets(tools, ctx, model)) do
				lines[#lines + 1] = ("- %s: %s"):format(t.name, t.snippet)
			end
			return #lines > 0 and (table.concat(lines, "\n") .. "\n\nAdditional tools may be available.") or nil
		end,
	})
end
