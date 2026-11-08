-- context: system prompt assembly, pi-style (SPEC §5.5): a short preamble, one-line tool
-- snippets, rules, AGENTS.md / CLAUDE.md, skills as name + description only, cwd.
-- The prompt is built once per session/model and never changes mid-session (cache-friendly):
-- no dates or other per-turn data.

local PREAMBLE = "You are a coding assistant running inside mare, a coding agent harness. "
	.. "Help users inspect files, run commands, and modify code."

local function frontmatter(text)
	local fm = string.match(text, "^%-%-%-\r?\n(.-)\r?\n%-%-%-")
	local out = {}
	if fm then
		for line in string.gmatch(fm, "[^\n]+") do
			local k, v = string.match(line, "^([%w_-]+):%s*(.-)%s*$")
			if k then
				out[k] = (string.gsub(v, "^[\"'](.*)[\"']$", "%1"))
			end
		end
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
		files = { "AGENTS.md", "CLAUDE.md" },
		skill_dirs = { "~/.config/mare/skills", "~/.agents/skills", ".mare/skills", ".agents/skills" },
		append = nil, -- extra text appended to the system prompt
		system = nil, -- replace the preamble entirely
		rules = {}, -- extra rule bullets
	},
	apply = function(ctx, cfg)
		local cache = nil

		local function read_context_files()
			local out, seen = {}, {}
			local function add_dir(dir)
				-- first matching name per directory wins (AGENTS.md preferred over CLAUDE.md)
				for _, name in ipairs(cfg.files) do
					local p = dir .. "/" .. name
					local s = mare.fs.read(p)
					if s and not seen[p] then
						seen[p] = true
						out[#out + 1] = { path = p, content = s }
						break
					end
				end
			end
			add_dir(mare.paths.config)
			local dirs = {}
			local d = mare.cwd
			while d and d ~= "" do
				table.insert(dirs, 1, d)
				d = string.match(d, "^(.*)/[^/]+$")
			end
			for _, dir in ipairs(dirs) do
				add_dir(dir)
			end
			return out
		end

		local function load_skills()
			local skills, seen = {}, {}
			for _, dir in ipairs(cfg.skill_dirs) do
				-- project-level skill dirs (relative paths) load only in trusted projects
				local project = string.sub(dir, 1, 1) ~= "~" and string.sub(dir, 1, 1) ~= "/"
				local root = mare.fs.resolve(dir)
				for _, e in ipairs((project and not mare.trusted) and {} or mare.fs.list(root)) do
					local p = root .. "/" .. e.name .. "/SKILL.md"
					local s = e.kind == "dir" and mare.fs.read(p)
					if s then
						local fm = frontmatter(s)
						local name = fm.name or e.name
						if not seen[name] then
							seen[name] = true
							skills[#skills + 1] = {
								name = name,
								description = fm.description or "",
								path = p,
								model_invocation = fm["disable-model-invocation"] ~= "true",
							}
						end
					end
				end
			end
			return skills
		end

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

		local function assemble(model, agent)
			local chosen = {}
			for name, list in pairs(sections) do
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

		-- built-in sections (pi content)
		local function rules_and_tools(model)
			local rules, seen, lines = {}, {}, {}
			local function rule(r)
				if r and not seen[r] then
					seen[r] = true
					rules[#rules + 1] = "- " .. r
				end
			end
			if ctx.tools then
				for _, t in ipairs(ctx.tools:snippets(model)) do
					lines[#lines + 1] = ("- %s: %s"):format(t.name, t.snippet)
					for _, g in ipairs(t.guidelines or {}) do
						rule(g)
					end
				end
			end
			for _, r in ipairs(cfg.rules or {}) do
				rule(r)
			end
			rule("Be concise in your responses")
			rule("Show file paths clearly when working with files")
			return lines, rules
		end
		context.section(context, ctx, {
			name = "preamble",
			order = 0,
			raw = true,
			text = function()
				return cfg.system or PREAMBLE
			end,
		})
		context.section(context, ctx, {
			name = "tools",
			order = 100,
			text = function(model)
				local lines = rules_and_tools(model)
				return #lines > 0 and (table.concat(lines, "\n") .. "\n\nAdditional tools may be available.") or nil
			end,
		})
		context.section(context, ctx, {
			name = "rules",
			order = 200,
			text = function(model)
				local _, rules = rules_and_tools(model)
				return table.concat(rules, "\n")
			end,
		})
		context.section(context, ctx, {
			name = "addendum",
			order = 800,
			text = function()
				return cfg.append
			end,
		})
		context.section(context, ctx, {
			name = "project_context",
			order = 900,
			text = function()
				local files = read_context_files()
				if #files == 0 then
					return nil
				end
				local s = { "Project-specific instructions and guidelines:" }
				for _, f in ipairs(files) do
					s[#s + 1] = ('<project_instructions path="%s">\n%s\n</project_instructions>'):format(
						f.path,
						f.content
					)
				end
				return table.concat(s, "\n\n")
			end,
		})
		context.section(context, ctx, {
			name = "skills",
			order = 950,
			text = function()
				local visible = {}
				for _, sk in ipairs(load_skills()) do
					if sk.model_invocation then
						visible[#visible + 1] = sk
					end
				end
				if #visible == 0 then
					return nil
				end
				local s = {
					"The following skills provide specialized instructions for specific tasks.",
					"Use the read tool to load a skill's file when the task matches its description.",
					"Resolve relative paths against the skill's directory (parent of SKILL.md).",
					"",
					"<available_skills>",
				}
				for _, sk in ipairs(visible) do
					s[#s + 1] = ("  <skill>\n    <name>%s</name>\n    <description>%s</description>\n    <location>%s</location>\n  </skill>"):format(
						xml(sk.name),
						xml(sk.description),
						xml(sk.path)
					)
				end
				s[#s + 1] = "</available_skills>"
				return table.concat(s, "\n")
			end,
		})
		-- runtime facts last, so everything above stays a stable cacheable prefix
		context.section(context, ctx, {
			name = "cwd",
			order = 10000,
			text = function()
				local extra = {}
				for _, d in ipairs(mare.workspace and mare.workspace.dirs() or {}) do
					if d ~= mare.cwd then
						extra[#extra + 1] = d
					end
				end
				if #extra == 0 then
					return mare.cwd
				end
				return mare.cwd .. "\n\nAdditional workspace directories:\n" .. table.concat(extra, "\n")
			end,
		})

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
		ctx:on("session/changed", function()
			cache = nil
		end)
		ctx:provide("context", context)

		-- /skill:name [args] — force-load a skill: its instructions go in as a user message
		if ctx.commands then
			for _, sk in ipairs(load_skills()) do
				ctx.commands:register("skill:" .. sk.name, {
					description = mare.text.trunc_width(sk.description, 60),
					run = function(args)
						local body = mare.fs.read(sk.path) or ""
						body = string.gsub(body, "^%-%-%-\r?\n.-\r?\n%-%-%-\r?\n?", "")
						local dir = string.match(sk.path, "^(.*)/[^/]+$")
						local text = ('<skill name="%s" location="%s">\nReferences are relative to %s.\n\n%s\n</skill>'):format(
							sk.name,
							sk.path,
							dir,
							body
						)
						if args and args ~= "" then
							text = text .. "\n\n" .. args
						end
						if ctx.agent then
							ctx:spawn(function()
								ctx.agent:prompt(text)
							end)
						end
					end,
				})
			end
		end
	end,
}
