-- context: system prompt assembly, pi-style (SPEC §5.5): a short preamble, one-line tool
-- snippets, rules, AGENTS.md / CLAUDE.md, skills as name + description only, cwd.
-- The prompt is built once per session/model and never changes mid-session (cache-friendly):
-- no dates or other per-turn data.

local PREAMBLE = "You are a coding assistant running inside mare, a coding agent harness. "
	.. "Help users inspect files, run commands, and modify code."

--- frontmatter(text) -> fields, body, warning?: SKILL.md and prompt templates share one real YAML
--- parser (SPEC §5.5, Agent Skills spec): `>` / `|` blocks, quoted escapes, maps, comments.
--- Unknown keys (tier, surface, …) are kept as they are.
local function frontmatter(text)
	return mare.text.frontmatter(text or "")
end

--- `s` with every invalid UTF-8 sequence replaced by U+FFFD (Codex from_utf8_lossy)
local function lossy(s)
	if utf8.len(s) then
		return s
	end
	local out, i = {}, 1
	while i <= #s do
		local ok, bad = utf8.len(s, i)
		if ok then
			out[#out + 1] = s:sub(i)
			break
		end
		out[#out + 1] = s:sub(i, bad - 1) .. "\u{FFFD}"
		i = bad + 1
	end
	return table.concat(out)
end

--- a one-line form of a (possibly multi-line YAML) description for menus
local function one_line(s)
	return (tostring(s or ""):gsub("%s+", " "):gsub("^ ", ""):gsub(" $", ""))
end

-- Agent Skills spec limits (pi skills.ts MAX_NAME_LENGTH / MAX_DESCRIPTION_LENGTH)
local MAX_NAME, MAX_DESCRIPTION, MAX_COMPATIBILITY = 64, 1024, 500

--- pi skills.ts validateName: warnings only, the skill still loads
local function name_problems(name)
	local out = {}
	if #name > MAX_NAME then
		out[#out + 1] = ("name exceeds %d characters (%d)"):format(MAX_NAME, #name)
	end
	if not name:match("^[a-z0-9-]+$") then
		out[#out + 1] = "name contains invalid characters (must be lowercase a-z, 0-9, hyphens only)"
	end
	if name:match("^%-") or name:match("%-$") then
		out[#out + 1] = "name must not start or end with a hyphen"
	end
	if name:find("--", 1, true) then
		out[#out + 1] = "name must not contain consecutive hyphens"
	end
	return out
end

local function xml(s)
	return (
		string.gsub(
			s or "",
			"[&<>\"']",
			{ ["&"] = "&amp;", ["<"] = "&lt;", [">"] = "&gt;", ['"'] = "&quot;", ["'"] = "&apos;" }
		)
	)
end

local function section(name, body)
	return ("<%s>\n%s\n</%s>"):format(name, body, name)
end

return {
	name = "context",
	provide = { "context" },
	optional = { "tools", "commands" },
	config = {
		-- per directory, the first existing name wins: AGENTS.override.md (local override, Codex),
		-- then AGENTS.md, then CLAUDE.md
		files = { "AGENTS.override.md", "AGENTS.md", "CLAUDE.md" },
		project_root_markers = { ".git" }, -- Codex default; {} = only the cwd
		project_doc_max_bytes = 32 * 1024, -- Codex DEFAULT_PROJECT_DOC_MAX_BYTES
		skill_dirs = { "~/.config/mare/skills", "~/.agents/skills", ".mare/skills", ".agents/skills" },
		append = nil, -- extra text appended to the system prompt
		system = nil, -- replace the preamble entirely
		-- prompt templates (pi prompt-templates.md): `<dir>/<name>.md` → `/name`; project ones
		-- (relative paths) load only in trusted projects (SPEC §3.3)
		-- (nil = `<config dir>/prompts` plus `.mare/prompts`)
		prompt_dirs = nil,
		rules = {}, -- extra rule bullets
	},
	apply = function(ctx, cfg)
		local cache = nil

		---------------------------------------------------------------------------
		-- Sections (dsh-style): plugins contribute ordered sections; an agent-scoped section
		-- shadows the global one of the same name; a `complete` section replaces everything.
		-- Content stays pi-short; volatile runtime facts go last (order >= 10000).
		---------------------------------------------------------------------------
		local sections = {} -- name -> list of defs (last registered wins)

		local context = {}

		--- section{ name, order, text = string|fun(model, info): string?, when = fun(model): boolean,
		---          agent = "name"?, complete = bool?, raw = bool? }
		function context.section(_, caller, def)
			assert(def.name, "section needs a name")
			def.order = def.order or 500
			local list = sections[def.name] or {}
			table.insert(list, def)
			sections[def.name] = list
			cache = nil
			caller:on_dispose(function()
				local l = sections[def.name] or {}
				local i = table.find(l, def)
				if i then
					table.remove(l, i)
				end
				cache = nil
			end)
		end

		local removed = {} -- name -> count of active removals

		--- remove(name): hide a section in every scope (global and agent-specific) until the
		--- caller is disposed — sections registered later under that name stay hidden too.
		function context.remove(_, caller, name)
			removed[name] = (removed[name] or 0) + 1
			cache = nil
			caller:on_dispose(function()
				removed[name] = (removed[name] or 1) - 1
				if removed[name] <= 0 then
					removed[name] = nil
				end
				cache = nil
			end)
		end

		local function assemble(model, agent)
			local chosen = {}
			for name, list in pairs(sections) do
				if removed[name] then
					goto continue
				end
				local pick
				for i = #list, 1, -1 do
					local d = list[i]
					if d.agent == agent and agent ~= nil then
						pick = d
						break
					end
				end
				if not pick then
					for i = #list, 1, -1 do
						if list[i].agent == nil then
							pick = list[i]
							break
						end
					end
				end
				if pick and (not pick.when or pick.when(model)) then
					local text = pick.text
					if type(text) == "function" then
						text = text(model, { agent = agent })
					end
					if text and text ~= "" then
						if pick.complete then
							return text
						end
						chosen[#chosen + 1] = { name = name, order = pick.order, text = text, raw = pick.raw }
					end
				end
				::continue::
			end
			table.sort(chosen, function(x, y)
				if x.order ~= y.order then
					return x.order < y.order
				end
				return x.name < y.name
			end)
			local parts = {}
			for _, c in ipairs(chosen) do
				parts[#parts + 1] = c.raw and c.text or section(c.name, c.text)
			end
			return table.concat(parts, "\n\n")
		end

		-- structural submodules (plugins/lua/context/), loaded here in dependency order; they
		-- share the file-level helpers above and the `context` service table
		local D = { ctx = ctx, cfg = cfg, context = context }
		D.PREAMBLE, D.frontmatter, D.lossy, D.one_line, D.xml = PREAMBLE, frontmatter, lossy, one_line, xml
		D.name_problems, D.MAX_DESCRIPTION, D.MAX_COMPATIBILITY = name_problems, MAX_DESCRIPTION, MAX_COMPATIBILITY
		D.instructions = require("context.instructions")(D)
		D.skills = require("context.skills")(D)
		require("context.sections")(D)
		local read_context_files = D.instructions.read_context_files
		local load_skills, freshness_stamp = D.skills.load_skills, D.skills.freshness_stamp

		function context.files(_, _)
			return read_context_files()
		end
		function context.skills(_, _)
			return load_skills()
		end
		function context.invalidate(_, _)
			cache = nil
		end

		--- Built once per session/model/agent; never changes mid-session (cache-friendly).
		function context.system_prompt(_, _, model, agent)
			local key = (model and model.ref or "") .. "|" .. (agent or "")
			if cache and cache.key == key then
				return cache.text
			end
			local text = assemble(model, agent)
			text = ctx:waterfall("context/system", text, model) or text
			cache = { key = key, text = text }
			return text
		end

		ctx:on("workspace/changed", function()
			cache = nil
		end)
		-- before the first request of a prompt: rebuild only if an instruction file or skill
		-- changed, and build it now so a prompt that can't be built is "not sent" (context/
		-- readiness). Mid-prompt changes wait for the next prompt (built once per prompt).
		local ready_state
		local function readiness()
			ready_state = ready_state
				or require("context.readiness").new({
					active = function()
						return ctx:service("context") == context
					end,
					stamp = freshness_stamp,
					invalidate = function()
						cache = nil
					end,
					build = function(model)
						context.system_prompt(context, ctx, model)
					end,
					mark = function(text)
						ctx:profile_mark(text)
					end,
				})
			return ready_state
		end
		local band = require("mare_lib").READY_PRIORITY.context
		ctx:on("request/prepare", function(event)
			readiness().prepare(event)
		end, { priority = band })
		ctx:on("request/ready", function()
			return readiness().ready()
		end, { priority = band })
		ctx:on("session/changed", function()
			cache = nil
		end)
		-- the sandbox section lists what the preset allows: a preset switch rebuilds the prompt
		-- (once; the model must not keep asking for what it now has, or think it still has it)
		ctx:on("permission/changed", function()
			cache = nil
		end)
		ctx:on("sandbox/changed", function()
			cache = nil
		end)
		ctx:provide("context", context)

		-- subdirectory instruction files (SPEC §3.3; context.instructions), registered here so
		-- each listener keeps its place among this plugin's session/changed listeners
		ctx:on("session/changed", D.instructions.reset_included)
		ctx:on("tool/after", D.instructions.subdir_instructions)

		require("context.slash")(D)
		require("context.report")(D)
	end,
}
