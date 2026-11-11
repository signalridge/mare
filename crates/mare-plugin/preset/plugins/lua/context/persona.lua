-- context.persona: the identity at the top of the system prompt (`persona`, shown untagged) and
-- the user's suffix (`persona_suffix`, tagged `<addendum>`: APPEND_SYSTEM.md plus `append`);
-- part of the `context` plugin (plugins/context.lua), loaded at the start of its apply (SPEC §3.2.1).
-- Both are file or user text: passed verbatim, never interpolated (SPEC §5.5).
local PREAMBLE = "You are a coding assistant running inside mare, a coding agent harness. "
	.. "Help users inspect files, run commands, and modify code."

return function(D)
	local ctx, cfg, context = D.ctx, D.cfg, D.context

	--- `SYSTEM.md` replaces the preamble, `APPEND_SYSTEM.md` is appended (pi): the user's in the
	--- config dir, the project's in `.mare/` — the project's only in a trusted project (SPEC
	--- §3.3) and taking precedence over the user's.
	local function system_file(name)
		if mare.trusted then
			local s = mare.fs.read(mare.cwd .. "/.mare/" .. name)
			if s then
				return s
			end
		end
		return mare.fs.read(mare.paths.config .. "/" .. name)
	end
	context.section(context, ctx, {
		name = "persona",
		tag = "preamble",
		order = 0,
		raw = true,
		interpolate = false,
		text = function()
			return cfg.system or system_file("SYSTEM.md") or PREAMBLE
		end,
	})
	context.section(context, ctx, {
		name = "persona_suffix",
		tag = "addendum",
		order = 800,
		interpolate = false,
		text = function()
			local parts = {}
			parts[#parts + 1] = system_file("APPEND_SYSTEM.md")
			parts[#parts + 1] = cfg.append
			return #parts > 0 and table.concat(parts, "\n\n") or nil
		end,
	})
end
