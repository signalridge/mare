-- context.persona: the identity at the top of the system prompt (`persona`, shown untagged), the
-- default `approach` and `deliverables` sections, and the user's suffix (`persona_suffix`, tagged
-- `<addendum>`: APPEND_SYSTEM.md plus `append`); part of the `context` plugin
-- (plugins/context.lua), loaded at the start of its apply (SPEC §3.2.1).
-- File and user text is passed verbatim, never interpolated (SPEC §5.5). The default text is the
-- prompt design's "P2" (§A–§C), chosen by the glm-5.3-flash A/B; its sources are listed in
-- THIRD_PARTY_NOTICES.md (dsh persona; Kimi Code and Codex sentences).

--- §A: dsh bundle/headless/cordis.patch.yml:9-12 `personaPrefix`, with "running in mare"
local function preamble(model)
	if model and model.id then
		return ("You are a coding agent powered by the %s model, running in mare."):format(model.id)
	end
	return "You are a coding agent running in mare."
end

-- §B: Codex gpt-5.5 "Autonomy and persistence" (adapted); Kimi Code system.md:45, :49, :17
local APPROACH = table.concat({
	"- Stay with the work until the task is handled end to end within the current turn whenever that"
		.. " is feasible. Do not stop at analysis or half-finished fixes; carry the work through"
		.. " implementation, verification, and a clear account of the outcome.",
	"- Unless the user asks for a plan, asks a question about the code, or is brainstorming approaches,"
		.. " assume they want you to make the change: do not stop at a proposal. If you hit a blocker, try"
		.. " to work through it yourself before handing the problem back.",
	"- Do what was asked — no less, no more, and nothing different. Leave out anything the ask does not"
		.. " call for.",
	"- When the standard way is blocked, do not quietly route around it, and do not shrink the"
		.. " deliverable on your own. Finish all the parts that are not blocked, and state plainly what"
		.. " remains; whether to accept a smaller result is the user's decision, not yours.",
	"- When you have evidence the user is wrong, say so and show the evidence. Defer once they have decided.",
}, "\n")

-- §C: Codex gpt-5.5 "Frontend guidance" (adapted); the second line is mare's own
local DELIVERABLES = table.concat({
	"- When you build something with a visual or interactive experience, think about its audience and"
		.. " make it feel rich and polished: build the complete set of features, states and details a user"
		.. " would naturally expect, not a minimal sketch.",
	"- Files, code and other artifacts you produce are the work itself. Short chat replies never mean a"
		.. " smaller deliverable.",
}, "\n")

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
		text = function(model)
			return cfg.system or system_file("SYSTEM.md") or preamble(model)
		end,
	})
	context.section(context, ctx, { name = "approach", order = 50, interpolate = false, text = APPROACH })
	context.section(context, ctx, { name = "deliverables", order = 60, interpolate = false, text = DELIVERABLES })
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
