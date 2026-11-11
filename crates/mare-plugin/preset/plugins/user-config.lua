-- user-config: init.lua customizations that act on other plugins through their public services
-- (SPEC §9.1): tool descriptions, prompt sections, command aliases.
--   mare.tool.describe("bash", "...")            -- replace a tool's description
--   mare.prompt.section { name =, order =, text = } / mare.prompt.remove("name")
--   mare.command.alias("m", "model")
return {
	name = "user-config",
	optional = { "tools", "context", "commands" },
	config_api = {
		["tool.describe"] = function(C, name, text)
			C.tool_descriptions = C.tool_descriptions or {}
			C.tool_descriptions[name] = text
		end,
		["prompt.section"] = function(C, def)
			assert(type(def) == "table" and def.name, "mare.prompt.section needs a name")
			C.prompt_sections = C.prompt_sections or {}
			C.prompt_sections[def.name] = { name = def.name, order = def.order, text = def.text }
		end,
		["prompt.remove"] = function(C, name)
			C.prompt_removed = C.prompt_removed or {}
			C.prompt_removed[name] = true
		end,
		["command.alias"] = function(C, short, target)
			C.command_aliases = C.command_aliases or {}
			C.command_aliases[short] = target
		end,
	},
	apply = function(ctx)
		local C = mare.config
		-- tool descriptions: wrap the registered definitions (applied at request time, so tools
		-- registered later — e.g. by packages — are covered too)
		if ctx.tools and C.tool_descriptions then
			for name, text in pairs(C.tool_descriptions) do
				local def = ctx.tools:get(name)
				if def then
					def.description = text
				else
					ctx:log("warn", "mare.tool.describe: no tool named " .. name)
				end
			end
		end
		if ctx.context then
			for _, sec in pairs(C.prompt_sections or {}) do
				-- the user layer shadows a plugin's section of the same name; user text is verbatim
				ctx.context:section({
					name = sec.name,
					order = sec.order or 500,
					text = sec.text,
					scope = "user",
					interpolate = false,
				})
			end
			-- hides the section in every scope, including agent-specific ones and sections
			-- registered later (e.g. after a plugin reload)
			for name in pairs(C.prompt_removed or {}) do
				ctx.context:remove(name)
			end
		end
		if ctx.commands and C.command_aliases then
			for short, target in pairs(C.command_aliases) do
				if ctx.commands.alias then
					ctx.commands:alias(short, target)
				else
					local def = ctx.commands:get(target)
					if def then
						ctx.commands:register(
							short,
							{ description = "alias of /" .. target, run = def.run, complete = def.complete }
						)
					end
				end
			end
		end
	end,
}
