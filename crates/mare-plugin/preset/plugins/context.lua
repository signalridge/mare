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
		-- per directory, the first existing name wins: AGENTS.override.md (local override, Codex),
		-- then AGENTS.md, then CLAUDE.md
		files = { "AGENTS.override.md", "AGENTS.md", "CLAUDE.md" },
		project_root_markers = { ".git" }, -- Codex default; {} = only the cwd
		project_doc_max_bytes = 32 * 1024, -- Codex DEFAULT_PROJECT_DOC_MAX_BYTES
		skill_dirs = { "~/.config/mare/skills", "~/.agents/skills", ".mare/skills", ".agents/skills" },
		append = nil, -- extra text appended to the system prompt
		system = nil, -- replace the preamble entirely
		rules = {}, -- extra rule bullets
	},
	apply = function(ctx, cfg)
		local cache = nil

		--- Codex core/src/agents_md.rs: the user-level file (config dir) plus every instruction
		--- file from the project root (nearest ancestor with a root marker, default `.git`) down
		--- to the cwd, in that order; never past the project root; the project part is capped at
		--- `project_doc_max_bytes`. Each entry: {path, content, scope = "user"|"project"}.
		local function read_context_files()
			local out, seen = {}, {}
			local budget = cfg.project_doc_max_bytes or 32 * 1024
			local function add_dir(dir, scope)
				for _, name in ipairs(cfg.files) do
					local p = dir .. "/" .. name
					local s = mare.fs.read(p)
					if s and not seen[p] then
						seen[p] = true
						if scope == "project" then
							if budget <= 0 then
								return
							end
							if #s > budget then
								s = string.sub(s, 1, budget)
									.. "\n[truncated: project instructions exceed the size limit]"
							end
							budget = budget - #s
						end
						out[#out + 1] = { path = p, content = s, scope = scope }
						return
					end
				end
			end
			add_dir(mare.paths.config, "user")
			-- ancestors of cwd up to (and including) the project root
			local chain, root = {}, nil
			local d = mare.cwd
			while d and d ~= "" do
				table.insert(chain, 1, d)
				for _, m in ipairs(cfg.project_root_markers or {}) do
					if mare.fs.exists(d .. "/" .. m) then
						root = d
					end
				end
				if root then
					break
				end
				d = string.match(d, "^(.*)/[^/]+$")
			end
			if not root then
				chain = { mare.cwd } -- no marker found: only the cwd (Codex)
			end
			for _, dir in ipairs(chain) do
				add_dir(dir, "project")
			end
			return out
		end

		--- Freshness stamp of everything the system prompt is built from (SPEC §3.6 part 6):
		--- instruction-file candidates and every SKILL.md, by mtime + size. Checked before the
		--- first request of each prompt — cheap stats, no reads when nothing changed.
		local function freshness_stamp()
			local parts = {}
			local function stat(p)
				local st = mare.fs.stat(p)
				parts[#parts + 1] = st and (p .. "@" .. st.mtime .. ":" .. st.size) or ""
			end
			local d = mare.cwd
			local dirs = { mare.paths.config }
			while d and d ~= "" do
				dirs[#dirs + 1] = d
				local root = false
				for _, m in ipairs(cfg.project_root_markers or {}) do
					root = root or mare.fs.exists(d .. "/" .. m)
				end
				if root then
					break
				end
				d = string.match(d, "^(.*)/[^/]+$")
			end
			for _, dir in ipairs(dirs) do
				for _, name in ipairs(cfg.files) do
					stat(dir .. "/" .. name)
				end
			end
			for _, dir in ipairs(cfg.skill_dirs) do
				local root = mare.fs.resolve(dir)
				for _, e in ipairs(mare.fs.list(root)) do
					if e.kind == "dir" then
						stat(root .. "/" .. e.name .. "/SKILL.md")
					end
				end
			end
			return table.concat(parts, "|")
		end

		local warned = {} -- SKILL.md paths already reported as unreadable

		local function load_skills()
			local skills, seen = {}, {}
			for _, dir in ipairs(cfg.skill_dirs) do
				-- project-level skill dirs (relative paths) load only in trusted projects
				local project = string.sub(dir, 1, 1) ~= "~" and string.sub(dir, 1, 1) ~= "/"
				local root = mare.fs.resolve(dir)
				for _, e in ipairs((project and not mare.trusted) and {} or mare.fs.list(root)) do
					local p = root .. "/" .. e.name .. "/SKILL.md"
					local s, err
					if e.kind == "dir" then
						s, err = mare.fs.read(p)
						-- a dir without SKILL.md isn't a skill; an unreadable SKILL.md is skipped
						-- with a notice (SPEC §3.6) — once per path, not on every rescan
						if not s and mare.fs.exists(p) and not warned[p] then
							warned[p] = true
							ctx:log("warn", "skipping skill " .. p .. ": " .. tostring(err))
							if mare.ui.connected() then
								mare.ui.notify("Skipped skill " .. e.name .. ": " .. tostring(err), "warning")
							end
						end
					end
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
				-- user-level and project-level instructions are separated like Codex
				-- (AGENTS_MD_SEPARATOR "--- project-doc ---")
				local user, project = {}, {}
				for _, f in ipairs(files) do
					local block = ('<project_instructions path="%s">\n%s\n</project_instructions>'):format(
						f.path,
						f.content
					)
					if f.scope == "user" then
						user[#user + 1] = block
					else
						project[#project + 1] = block
					end
				end
				local parts = { "Project-specific instructions and guidelines:" }
				if #user > 0 then
					parts[#parts + 1] = table.concat(user, "\n\n")
				end
				if #user > 0 and #project > 0 then
					parts[#parts + 1] = "--- project-doc ---"
				end
				if #project > 0 then
					parts[#parts + 1] = table.concat(project, "\n\n")
				end
				return table.concat(parts, "\n\n")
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
		-- OS and shell (SPEC §2.2), so commands follow the platform's conventions
		context.section(context, ctx, {
			name = "environment",
			order = 10001,
			text = function()
				local names = { macos = "macOS", linux = "Linux", windows = "Windows" }
				local lines = { "OS: " .. (names[mare.os] or mare.os) }
				local sh = ctx.tools and ctx.tools:shell()
				if sh then
					local kind = sh.kind == "wsl" and "bash (legacy WSL launcher)" or sh.kind
					lines[#lines + 1] = ("Shell for commands: %s (%s)"):format(kind, sh.path)
					if mare.os == "windows" and sh.kind ~= "wsl" then
						lines[#lines + 1] = "Commands run in Git Bash: use POSIX syntax and forward slashes;"
							.. " Windows paths like C:\\x are /c/x there."
					end
				end
				return table.concat(lines, "\n")
			end,
		})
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
		-- sandbox (SPEC §5.9, dsh): the current level and writable roots, plus the nudge dsh found
		-- necessary — without it models often skip a needed change instead of trying the tool
		context.section(context, ctx, {
			name = "sandbox",
			order = 10010,
			text = function()
				local p = mare.proc.sandbox.current()
				if not p then
					return nil
				end
				local lines = { "Sandbox mode: " .. p.level }
				if p.level == "workspace-write" then
					lines[#lines + 1] = "Writable directories: " .. table.concat(p.roots, ", ")
				elseif p.level == "read-only" then
					lines[#lines + 1] = "No file writes are allowed."
				end
				if p.network == false then
					lines[#lines + 1] = "Network access is blocked."
				elseif type(p.network) == "table" then
					lines[#lines + 1] = "Network access is limited to allowed domains."
				end
				lines[#lines + 1] = "Don't give up on a necessary change just because of the sandbox: call the tool "
					.. "normally first, and only if it is denied, request the needed permission as the denial "
					.. "message describes."
				return table.concat(lines, "\n")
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
		-- before the first request of a prompt: rebuild only if an instruction file or skill
		-- changed; the provider's prompt cache is invalidated once, and /profile records it.
		-- Mid-prompt changes wait for the next prompt (the prompt is built once per prompt).
		local stamp = nil
		ctx:on("request/prepare", function()
			local now = freshness_stamp()
			if stamp and now ~= stamp then
				cache = nil
				ctx:profile_mark("prompt cache invalidated: instruction files or skills changed")
			end
			stamp = now
		end)
		ctx:on("session/changed", function()
			cache = nil
		end)
		ctx:on("sandbox/changed", function()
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
