-- context.skills: skill and package directories, the SKILL.md scan and its problems (/skills,
-- `mare doctor`), the skills section, and the freshness stamp of the prompt's sources;
-- part of the `context` plugin (plugins/context.lua), loaded at the start of its apply (SPEC §3.2.1).
return function(D)
	local ctx, cfg, context = D.ctx, D.cfg, D.context
	local frontmatter, name_problems = D.frontmatter, D.name_problems
	local MAX_DESCRIPTION, MAX_COMPATIBILITY = D.MAX_DESCRIPTION, D.MAX_COMPATIBILITY
	local xml = D.xml
	local lib = require("mare_lib")

	-- installed packages' `skills/` and `prompts/` (SPEC §3.3 part two); the package set
	-- changes only on /reload, which applies this plugin again
	local function package_dirs(kind)
		local ok, rows = pcall(function()
			return mare.pkg and mare.pkg.dirs and mare.pkg.dirs(kind)
		end)
		local out = {}
		for _, r in ipairs(ok and rows or {}) do
			out[#out + 1] = r.dir
		end
		return out
	end
	local pkg_skill_dirs, pkg_prompt_dirs = package_dirs("skills"), package_dirs("prompts")
	--- every skill directory as {root, project}: the configured ones (project-level =
	--- relative, loaded only in trusted projects), then the packages' (first name wins, so
	--- the user's own skills shadow a package's)
	local function skill_roots()
		local out = {}
		for _, dir in ipairs(cfg.skill_dirs or {}) do
			-- absolute on every platform: `~`, `/` and a Windows drive (`C:\`, `C:/`), as in slash.lua
			local project = not dir:match("^~") and not dir:match("^/") and not dir:match("^%a:[/\\]")
			local root = lib.resolve_project_dir(dir)
			if root then
				out[#out + 1] = { root = root, project = project }
			end
		end
		for _, dir in ipairs(pkg_skill_dirs) do
			out[#out + 1] = { root = dir, project = false }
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
				root = root or D.root_marker(d, m)
			end
			if root then
				break
			end
			-- the parent: Windows paths use `\` (and may mix in `/`), as in instructions.lua
			d = string.match(d, mare.os == "windows" and "^(.*)[/\\][^/\\]+$" or "^(.*)/[^/]+$")
		end
		for _, dir in ipairs(dirs) do
			for _, name in ipairs(cfg.files) do
				stat(dir .. "/" .. name)
			end
		end
		for _, name in ipairs({ "SYSTEM.md", "APPEND_SYSTEM.md" }) do
			stat(mare.paths.config .. "/" .. name)
			local proj_file = lib.project_file(".mare/" .. name)
			if proj_file then
				stat(proj_file)
			end
		end
		for _, d in ipairs(skill_roots()) do
			for _, e in ipairs(mare.fs.list(d.root) or {}) do
				if e.kind == "dir" then
					stat(d.root .. "/" .. e.name .. "/SKILL.md")
				end
			end
		end
		return table.concat(parts, "|")
	end

	local warned = {} -- path .. message -> true: skill problems already logged
	local skill_problems = {} -- {path, message, skipped?} of the latest scan (/skills, doctor)
	local function problem(list, path, message, skipped)
		list[#list + 1] = { path = path, message = message, skipped = skipped }
		local key = path .. "\0" .. message
		if not warned[key] then
			warned[key] = true
			mare.log("warn", ("skill %s: %s"):format(path, message))
		end
	end

	--- Agent Skills spec (agentskills.io; Claude Code, Codex, pi and Kimi share SKILL.md),
	--- validated leniently like pi skills.ts:310-330: no `name` → the directory name; a name
	--- off the spec is a warning; the name isn't compared with the directory; only a missing or
	--- empty `description` skips the skill; the first of two same-named skills wins and the
	--- collision is reported. Problems go to the log, /skills and `mare doctor` — never a
	--- startup interruption. Every frontmatter key is kept (`frontmatter`), the spec's optional
	--- ones also by name; `allowed-tools` is read but not enforced (experimental).
	local function load_skills()
		-- scans can overlap (reads yield): each collects its own list, published at the end
		local skills, seen, real_seen, probs = {}, {}, {}, {}
		for _, d in ipairs(skill_roots()) do
			local root = d.root
			for _, e in ipairs((d.project and not mare.trusted) and {} or (mare.fs.list(root) or {})) do
				local p = root .. "/" .. e.name .. "/SKILL.md"
				local s, err
				if e.kind == "dir" then
					s, err = mare.fs.read(p)
					-- a dir without SKILL.md isn't a skill; an unreadable SKILL.md is skipped
					-- with a notice (SPEC §3.6) — once per path, not on every rescan
					if not s and mare.fs.exists(p) then
						if not warned[p] and mare.ui.connected() then
							mare.ui.notify("Skipped skill " .. e.name .. ": " .. tostring(err), "warning")
						end
						problem(probs, p, "unreadable: " .. tostring(err), true)
						warned[p] = true
					end
				end
				local real = s and mare.fs.realpath(p)
				if s and not real_seen[real] then
					real_seen[real] = true -- the same file through a symlink: once, silently
					local fm, _, warn = frontmatter(s)
					if warn then
						problem(probs, p, warn)
					end
					local name = (type(fm.name) == "string" and fm.name ~= "") and fm.name or e.name
					local desc = type(fm.description) == "string" and fm.description:match("^%s*(.-)%s*$") or ""
					for _, msg in ipairs(name_problems(name)) do
						problem(probs, p, msg)
					end
					if #desc > MAX_DESCRIPTION then
						problem(probs, p, ("description exceeds %d characters (%d)"):format(MAX_DESCRIPTION, #desc))
					end
					if type(fm.compatibility) == "string" and #fm.compatibility > MAX_COMPATIBILITY then
						problem(probs, p, ("compatibility exceeds %d characters"):format(MAX_COMPATIBILITY))
					end
					if desc == "" then
						problem(probs, p, "description is required; skill skipped", true)
					elseif seen[name] then
						problem(
							probs,
							p,
							('name "%s" collides with %s; that one is used'):format(name, seen[name]),
							true
						)
					else
						seen[name] = p
						local dmi = fm["disable-model-invocation"]
						skills[#skills + 1] = {
							name = name,
							description = desc,
							path = p,
							model_invocation = dmi ~= true and dmi ~= "true",
							license = fm.license,
							compatibility = fm.compatibility,
							metadata = fm.metadata,
							allowed_tools = fm["allowed-tools"],
							argument_hint = type(fm["argument-hint"]) == "string" and fm["argument-hint"] or nil,
							frontmatter = fm,
						}
					end
				end
			end
		end
		skill_problems = probs
		return skills
	end

	--- skill_problems() -> {{path, message, skipped?}}: what the last skill scan warned about
	--- or skipped (pi diagnostics), for /skills and `mare doctor`
	function context.skill_problems(_, _)
		load_skills()
		return skill_problems
	end

	-- `mare doctor`: skills loaded, and every warning; fails only when a skill was dropped
	ctx:on("doctor", function(checks)
		local n = #load_skills()
		local skipped, lines = 0, {}
		for _, pr in ipairs(skill_problems) do
			skipped = skipped + (pr.skipped and 1 or 0)
			lines[#lines + 1] = pr.path .. ": " .. pr.message
		end
		checks[#checks + 1] = {
			name = "skills",
			ok = skipped == 0,
			detail = ("%d loaded, %d skipped, %d warning(s)"):format(n, skipped, #skill_problems - skipped)
				.. (#lines > 0 and ("; " .. table.concat(lines, "; ")) or ""),
		}
	end)

	-- the skills section: name, description and location of each model-invocable skill
	-- (descriptions are file text: verbatim, never interpolated)
	context.section(context, ctx, {
		name = "skills",
		order = 950,
		interpolate = false,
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

	return {
		pkg_prompt_dirs = pkg_prompt_dirs,
		freshness_stamp = freshness_stamp,
		load_skills = load_skills,
	}
end
