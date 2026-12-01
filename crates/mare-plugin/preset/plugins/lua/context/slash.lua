-- context.slash: prompt templates and the /<template>, /skill:<name> and /skills commands;
-- part of the `context` plugin (plugins/context.lua), loaded at the start of its apply.
return function(D)
	local ctx, cfg, context = D.ctx, D.cfg, D.context
	local frontmatter, one_line = D.frontmatter, D.one_line
	local load_skills, pkg_prompt_dirs = D.skills.load_skills, D.skills.pkg_prompt_dirs
	local lib = require("mare_lib")

	-- prompt templates: `/name [args]` sends the template with
	-- $1…, $@ / $ARGUMENTS, ${1:-default}, ${@:-default}, ${@:N}, ${@:N:L} filled in
	local function expand_template(body, args)
		local argv = args and args ~= "" and mare.text.shell_split(args) or nil
		if not argv then
			argv = {}
			for w in (args or ""):gmatch("%S+") do
				argv[#argv + 1] = w
			end
		end
		local function slice(n, l)
			local out = {}
			for i = n, l and (n + l - 1) or #argv do
				if argv[i] then
					out[#out + 1] = argv[i]
				end
			end
			return table.concat(out, " ")
		end
		local out = {}
		local pos, len = 1, #body
		while pos <= len do
			local dollar = body:find("$", pos, true)
			if not dollar then
				out[#out + 1] = body:sub(pos)
				break
			end
			if dollar > pos then
				out[#out + 1] = body:sub(pos, dollar - 1)
			end
			local s, e, rep
			local c1, c2
			s, e, c1, c2 = body:find("^%${@:(%d+):(%d+)}", dollar)
			if s then
				rep = slice(tonumber(c1), tonumber(c2))
			else
				s, e, c1 = body:find("^%${@:(%d+)}", dollar)
				if s then
					rep = slice(tonumber(c1))
				else
					s, e, c1 = body:find("^%${@:%-(.-)}", dollar)
					if s then
						rep = #argv > 0 and slice(1) or c1
					else
						s, e, c1, c2 = body:find("^%${(%d+):%-(.-)}", dollar)
						if s then
							local v = argv[tonumber(c1)]
							rep = (v and v ~= "") and v or c2
						elseif body:sub(dollar, dollar + 9) == "$ARGUMENTS" then
							s, e = dollar, dollar + 9
							rep = slice(1)
						elseif body:sub(dollar, dollar + 1) == "$@" then
							s, e = dollar, dollar + 1
							rep = slice(1)
						else
							s, e, c1 = body:find("^%$(%d)", dollar)
							if s then
								rep = argv[tonumber(c1)] or ""
							end
						end
					end
				end
			end
			if s then
				out[#out + 1] = rep
				pos = e + 1
			else
				out[#out + 1] = "$"
				pos = dollar + 1
			end
		end
		return table.concat(out)
	end
	context.expand_template = function(_, _, body, args)
		return expand_template(body, args)
	end
	local function load_templates()
		local out, seen = {}, {}
		-- later directories win on a name clash (the project overrides the user, the user
		-- overrides a package)
		local dirs = {}
		for _, dir in ipairs(pkg_prompt_dirs) do
			dirs[#dirs + 1] = { dir = dir, package = true }
		end
		for _, dir in ipairs(cfg.prompt_dirs or { mare.paths.config .. "/prompts", ".mare/prompts" }) do
			dirs[#dirs + 1] = { dir = dir }
		end
		for _, d in ipairs(dirs) do
			local dir = d.dir
			-- The resolver does not enforce trust; package paths remain available without project trust.
			local project = not d.package and lib.is_project_relative(dir)
			if not project or mare.trusted then
				local root = d.package and mare.fs.resolve(dir) or lib.resolve_project_dir(dir)
				for _, e in ipairs(root and mare.fs.list(root) or {}) do
					local name = e.kind == "file" and e.name:match("^(.+)%.md$")
					if name then
						local path = root .. "/" .. e.name
						if not seen[name] then
							out[#out + 1] = name
						end
						seen[name] = path
					end
				end
			end
		end
		local list = {}
		for _, name in ipairs(out) do
			list[#list + 1] = { name = name, path = seen[name] }
		end
		return list
	end
	function context.templates(_, _)
		return load_templates()
	end

	local function prompt_with_attachments(expanded, input)
		local blocks = type(input) == "table" and type(input.content) == "table" and input.content or nil
		if not blocks then
			return expanded, nil
		end
		local out = {}
		local replaced = false
		local has_extra = false
		for _, b in ipairs(blocks) do
			if type(b) == "table" and b.type == "text" then
				if not replaced then
					out[#out + 1] = { type = "text", text = expanded }
					replaced = true
				end
			elseif type(b) == "table" and type(b.type) == "string" then
				has_extra = true
				out[#out + 1] = b
			end
		end
		if not replaced then
			table.insert(out, 1, { type = "text", text = expanded })
		end
		return has_extra and out or expanded, out
	end

	local function draft_images_from(input, blocks)
		if type(input) == "table" and type(input.images) == "table" and #input.images > 0 then
			return input.images
		end
		local imgs = {}
		for _, b in ipairs(blocks or {}) do
			if type(b) == "table" and b.type == "image" then
				imgs[#imgs + 1] = b
			end
		end
		return #imgs > 0 and imgs or nil
	end

	local function normalize_queue_markers(draft_text, raw_markers, draft_images)
		if
			type(draft_text) ~= "string"
			or type(raw_markers) ~= "table"
			or type(draft_images) ~= "table"
			or #raw_markers == 0
			or #raw_markers ~= #draft_images
		then
			return nil
		end
		local out = {}
		local cursor = 0
		for _, m in ipairs(raw_markers) do
			if
				type(m) == "table"
				and type(m.text) == "string"
				and m.text ~= ""
				and type(m.offset) == "number"
				and m.offset % 1 == 0
				and m.offset >= cursor
				and draft_text:sub(m.offset + 1, m.offset + #m.text) == m.text
			then
				out[#out + 1] = { text = m.text, offset = m.offset }
				cursor = m.offset + #m.text
			else
				local label = type(m) == "string" and m
					or (type(m) == "table" and (type(m.text) == "string" and m.text or m.label))
					or nil
				if type(label) ~= "string" or label == "" then
					return nil
				end
				local pos = string.find(draft_text, label, cursor + 1, true)
				if not pos then
					return nil
				end
				out[#out + 1] = { text = label, offset = pos - 1 }
				cursor = pos - 1 + #label
			end
		end
		return out
	end

	local function restore_slash_draft(draft_text, draft_images, draft_markers, rpc_draft_restore)
		if type(rpc_draft_restore) == "function" then
			pcall(rpc_draft_restore)
			return
		end
		if not (mare.ui and mare.ui.set_editor) then
			return
		end
		if mare.mode ~= "rpc" and not (mare.ui.connected and mare.ui.connected()) then
			return
		end
		if (type(draft_text) == "string" and draft_text ~= "") or (draft_images and #draft_images > 0) then
			mare.ui.set_editor(draft_text or "", {
				prepend = true,
				images = draft_images,
				image_markers = draft_markers,
			})
		end
	end

	local function message_blocks_from(blocks, expanded)
		local out = {}
		for _, b in ipairs(blocks or {}) do
			if type(b) == "table" and b.type == "file" and type(b.path) == "string" and b.path ~= "" then
				out[#out + 1] = {
					type = "mention",
					path = b.path,
					mime = type(b.mime) == "string" and b.mime or nil,
					name = type(b.name) == "string" and b.name or nil,
				}
			elseif type(b) == "table" and type(b.type) == "string" then
				out[#out + 1] = b
			end
		end
		if #out == 0 then
			out[1] = { type = "text", text = expanded }
		end
		return out
	end

	local function run_prompt(expanded, input)
		local agent = D.svc.agent
		if not agent then
			return
		end
		local payload, blocks = prompt_with_attachments(expanded, input)
		if mare.mode == "acp" then
			return agent:prompt(payload, { source = "acp" })
		end
		local draft_text = type(input) == "table" and type(input.draft_text) == "string" and input.draft_text or nil
		local draft_images = draft_images_from(input, blocks)
		local draft_markers =
			normalize_queue_markers(draft_text, type(input) == "table" and input.image_markers or nil, draft_images)
		local rpc_draft_restore = type(input) == "table" and input.rpc_draft_restore or nil
		local rpc_draft_discard = type(input) == "table" and input.rpc_draft_discard or nil
		if type(input) == "table" and type(input.claim_rpc_draft) == "function" then
			input.claim_rpc_draft()
		end
		ctx:spawn(function()
			local _release_draft <close> = lib.guard(function()
				if type(rpc_draft_discard) == "function" then
					pcall(rpc_draft_discard)
				end
			end)
			local ok, res
			if draft_text ~= nil then
				-- Pass the user's original slash command text and image metadata alongside the
				-- expanded `content` blocks so `turn/started` carries the original draft for
				-- `not_sent` restoration (e.g., unconfigured model or pre-admission cancel) while
				-- `build_user` still sends the expanded `content` blocks to the model.
				ok, res = pcall(agent.prompt, agent, draft_text, {
					content = message_blocks_from(blocks, expanded),
					images = draft_images,
					image_markers = draft_markers,
				})
			else
				ok, res = pcall(agent.prompt, agent, payload)
			end
			if not ok then
				ui.notify(type(res) == "table" and res.message or tostring(res), "warning")
				restore_slash_draft(draft_text, draft_images, draft_markers, rpc_draft_restore)
			elseif type(res) == "table" and res.error then
				ui.notify(res.error, "warning")
				restore_slash_draft(draft_text, draft_images, draft_markers, rpc_draft_restore)
			elseif
				draft_text ~= nil
				and mare.mode == "rpc"
				and type(res) == "table"
				and res.status == "started"
				and type(res.turn_id) == "string"
			then
				-- RPC mode does not load `ui/transcript.lua`, so wait for settlement and restore the
				-- original slash draft + attachments into the shared RPC editor when `not_sent`.
				local wait_ok, settled = pcall(agent.wait, agent, res.turn_id)
				if wait_ok and type(settled) == "table" and settled.not_sent then
					restore_slash_draft(draft_text, draft_images, draft_markers, rpc_draft_restore)
				end
			end
		end)
	end

	-- /skill:name [args] — force-load a skill: its instructions go in as a user message
	local function register_commands(commands)
		for _, tp in ipairs(load_templates()) do
			-- never shadow an existing command (built-in or another plugin's)
			if commands:get(tp.name) then
				mare.log("warn", ("prompt template /%s skipped: a command with that name exists"):format(tp.name))
				goto continue
			end
			local text = mare.fs.read(tp.path) or ""
			local fm, body, warn = frontmatter(text)
			if warn then
				mare.log("warn", ("prompt template %s: %s"):format(tp.path, warn))
			end
			local desc = type(fm.description) == "string" and fm.description ~= "" and fm.description
				or (body:match("^%s*([^\n]+)") or tp.name)
			commands:register(tp.name, {
				submits_prompt = true,
				description = mare.text.trunc_width(one_line(desc), 60),
				-- `argument-hint`: shown dim after the name in the `/` menu
				args = type(fm["argument-hint"]) == "string" and fm["argument-hint"] or nil,
				run = function(args, input)
					return run_prompt(expand_template(body, args), input)
				end,
			})
			::continue::
		end
		for _, sk in ipairs(load_skills()) do
			commands:register("skill:" .. sk.name, {
				submits_prompt = true,
				description = mare.text.trunc_width(one_line(sk.description), 60),
				args = sk.argument_hint,
				run = function(args, input)
					local _, body = frontmatter(mare.fs.read(sk.path) or "")
					local dir = string.match(sk.path, "^(.*)/[^/]+$")
					local text = require("mare_lib").data_block(
						"skill",
						{ name = sk.name, location = sk.path },
						("References are relative to %s.\n\n%s"):format(dir, body)
					)
					if args and args ~= "" then
						text = text .. "\n\n" .. args
					end
					return run_prompt(text, input)
				end,
			})
		end
		-- /skills also lists what the scan warned about or skipped (warnings are
		-- shown there and in doctor, never as a startup interruption)
		local base = commands:get("skills")
		if base then
			commands:register("skills", {
				description = base.description,
				availability = base.availability,
				acp_args = false,
				run = function()
					local probs = context.skill_problems(context, ctx)
					if #probs > 0 then
						local lines = { ("Skill warnings (%d):"):format(#probs) }
						for _, pr in ipairs(probs) do
							lines[#lines + 1] = ("%s %s: %s"):format(pr.skipped and "✗" or "!", pr.path, pr.message)
						end
						ui.notify(table.concat(lines, "\n"), "warning")
					end
					local list, items = {}, {}
					for _, d in ipairs(commands:list().data) do
						if string.sub(d.name, 1, 6) == "skill:" then
							list[#list + 1] = d
							items[#items + 1] = { label = "/" .. d.name, detail = d.description }
						end
					end
					if #list == 0 then
						ui.notify("Skills: nothing to show", "info")
						return
					end
					local i = ui.select({ title = "Skills (type to filter, Enter runs)", items = items })
					if i then
						local ok, err = pcall(commands.run, commands, "/" .. list[i].name)
						if
							not ok
							and err ~= nil
							and not (type(err) == "table" and err.code == "commands.command_unavailable")
						then
							ui.notify(tostring(err), "warning")
						end
					end
				end,
			})
		end
	end
	-- registered while the optional commands service is up, from a follower fiber (it may start
	-- after this plugin; reading the template files may yield there) — withdrawn with it
	ctx:inject({ "commands" }, function(sub)
		register_commands(sub.commands)
	end)
end
