-- context.slash: prompt templates and the /<template>, /skill:<name> and /skills commands;
-- part of the `context` plugin (plugins/context.lua), loaded at the start of its apply.
return function(D)
	local ctx, cfg, context = D.ctx, D.cfg, D.context
	local frontmatter, one_line = D.frontmatter, D.one_line
	local enabled_skills, pkg_prompt_dirs = D.skills.enabled_skills, D.skills.pkg_prompt_dirs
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

	---@return {text: string, offset: integer}[]|nil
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
		---@type {text: string, offset: integer}[]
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

	---@param draft_markers? {text: string, offset: integer}[]
	local function restore_slash_draft(draft_text, draft_images, draft_markers)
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
		local delivery = type(input) == "table" and type(input.delivery) == "string" and input.delivery or "auto"
		local draft_id = type(input) == "table" and type(input.draft_id) == "string" and input.draft_id or nil
		local ui_svc = draft_id and ctx:get("ui") or nil
		local claim_res = draft_id ~= nil and ui_svc ~= nil and ui_svc.claim_draft and ui_svc:claim_draft(draft_id)
			or nil
		local claimed_draft = type(claim_res) == "table" and claim_res.claimed == true
		local settled_draft = false
		local submitted = false
		local body_entered = false
		local handoff_armed = false
		local dispose_handoff
		local function settle(action)
			if claimed_draft and not settled_draft and ui_svc and ui_svc.settle_draft then
				local sok, sres = pcall(ui_svc.settle_draft, ui_svc, draft_id, action)
				if sok and type(sres) == "table" and sres.settled == true then
					settled_draft = true
					return true
				end
				if not sok then
					local msg = type(sres) == "table" and sres.message or tostring(sres)
					if type(sres) == "table" and sres.code == "busy" then
						ui.notify(msg, "warning")
					else
						mare.log("warn", "slash draft settle failed: " .. tostring(msg))
					end
				end
			end
			return false
		end
		local function settle_fallback()
			if claimed_draft and not settled_draft and ui_svc and ui_svc.settle_draft then
				if not submitted then
					if settle("restore") then
						return
					end
				end
				local dok, dres = pcall(ui_svc.settle_draft, ui_svc, draft_id, "discard")
				if dok and type(dres) == "table" and dres.settled == true then
					settled_draft = true
				end
			end
		end
		local function restore_unclaimed_draft()
			if mare.mode ~= "rpc" and draft_text ~= nil then
				restore_slash_draft(draft_text, draft_images, draft_markers)
			end
		end
		local _handoff_guard <close> = lib.guard(function()
			if not handoff_armed then
				if dispose_handoff then
					pcall(dispose_handoff)
					dispose_handoff = nil
				end
				settle_fallback()
			end
		end)
		local spawned, handle = pcall(ctx.spawn, ctx, function()
			body_entered = true
			if dispose_handoff then
				pcall(dispose_handoff)
				dispose_handoff = nil
			end
			local _release_draft <close> = lib.guard(settle_fallback)
			local ok, res = pcall(function()
				local use_steer = delivery == "steer" and agent.get and agent:get().busy and agent.steer
				if draft_text ~= nil then
					-- Pass the user's original slash command text and image metadata alongside the
					-- expanded `content` blocks so `turn/started` carries the original draft for
					-- `not_sent` restoration (e.g., unconfigured model or pre-admission cancel) while
					-- `build_user` still sends the expanded `content` blocks to the model.
					local prompt_opts = {
						content = message_blocks_from(blocks, expanded),
						images = draft_images,
						image_markers = draft_markers,
					}
					submitted = true
					if use_steer then
						return agent:steer(draft_text, prompt_opts)
					end
					if delivery == "follow_up" then
						prompt_opts.when_busy = "queue"
					end
					return agent:prompt(draft_text, prompt_opts)
				else
					local prompt_opts = {
						source = (mare.mode == "rpc" and "rpc") or (mare.mode ~= "acp" and "ui") or nil,
					}
					submitted = true
					if use_steer then
						return agent:steer(payload, prompt_opts)
					elseif delivery == "follow_up" then
						prompt_opts.when_busy = "queue"
						return agent:prompt(payload, prompt_opts)
					end
					return agent:prompt(payload, prompt_opts)
				end
			end)
			if not ok then
				ui.notify(type(res) == "table" and res.message or tostring(res), "warning")
				if not settle("restore") then
					restore_unclaimed_draft()
				end
			elseif type(res) == "table" and res.error then
				ui.notify(res.error, "warning")
				if not settle("restore") then
					restore_unclaimed_draft()
				end
			elseif
				(claimed_draft or (draft_text ~= nil and mare.mode == "rpc"))
				and type(res) == "table"
				and res.status == "started"
				and type(res.turn_id) == "string"
			then
				-- Wait for settlement when this handler owns the cleared draft (or in RPC mode,
				-- which does not load `ui/transcript.lua`) and restore on `not_sent`.
				local wait_ok, settled = pcall(agent.wait, agent, res.turn_id)
				if wait_ok and type(settled) == "table" and settled.not_sent then
					if not settle("restore") then
						restore_unclaimed_draft()
					end
				else
					settle("discard")
				end
			else
				settle("discard")
			end
		end)
		if spawned and handle then
			if claimed_draft and not body_entered then
				if type(ctx.effect) == "function" then
					local ok_eff, eff_dispose = pcall(ctx.effect, ctx, function()
						return function()
							if not body_entered then
								settle_fallback()
							end
						end
					end, "slash.claim_handoff")
					if ok_eff and type(eff_dispose) == "function" then
						dispose_handoff = eff_dispose
					end
				end
				if type(handle) == "table" or type(handle) == "userdata" then
					if type(handle.done) == "function" and handle:done() then
						if not body_entered then
							settle_fallback()
						end
					elseif type(handle.wait) == "function" then
						mare.task.spawn(function()
							pcall(handle.wait, handle)
							if not body_entered then
								if dispose_handoff then
									pcall(dispose_handoff)
									dispose_handoff = nil
								end
								settle_fallback()
							end
						end)
					end
				end
			end
			handoff_armed = true
		end
	end

	-- /<template> and /skill:name [args] (a skill's instructions go in as a user message), kept in
	-- step with the template and skill directories: `owned` maps each command name this plugin
	-- registered to { dispose, path, description, args }. A run reads the file as it is then.
	local function template_info(tp)
		local text = mare.fs.read(tp.path)
		if not text then
			return nil
		end
		local fm, body, warn = frontmatter(text)
		if warn then
			mare.log("warn", ("prompt template %s: %s"):format(tp.path, warn))
		end
		local desc = type(fm.description) == "string" and fm.description ~= "" and fm.description
			or (body:match("^%s*([^\n]+)") or tp.name)
		return {
			path = tp.path,
			description = mare.text.trunc_width(one_line(desc), 60),
			-- `argument-hint`: shown dim after the name in the `/` menu
			args = type(fm["argument-hint"]) == "string" and fm["argument-hint"] or nil,
		}
	end
	local function template_run(owned, name)
		return function(args, input)
			local path = owned[name] and owned[name].path
			local text = path and mare.fs.read(path)
			if not text then
				ui.notify(("prompt template /%s no longer exists"):format(name), "warning")
				return
			end
			local _, body = frontmatter(text)
			return run_prompt(expand_template(body, args), input)
		end
	end
	local function skill_run(owned, name, skill)
		return function(args, input)
			local path = owned[name] and owned[name].path
			local text = path and mare.fs.read(path)
			if not text then
				ui.notify(("skill %s was removed"):format(skill), "warning")
				return
			end
			local _, body = frontmatter(text)
			local dir = string.match(path, "^(.*)/[^/]+$")
			local prompt = require("mare_lib").data_block(
				"skill",
				{ name = skill, location = path },
				("References are relative to %s.\n\n%s"):format(dir, body)
			)
			if args and args ~= "" then
				prompt = prompt .. "\n\n" .. args
			end
			return run_prompt(prompt, input)
		end
	end
	local function sync_commands(commands, owned)
		local wanted = {}
		for _, tp in ipairs(load_templates()) do
			-- never shadow an existing command (built-in or another plugin's)
			if not owned[tp.name] and commands:get(tp.name) then
				mare.log("warn", ("prompt template /%s skipped: a command with that name exists"):format(tp.name))
			else
				local info = template_info(tp)
				if info then
					info.run = template_run(owned, tp.name)
					wanted[tp.name] = info
				end
			end
		end
		for _, sk in ipairs(enabled_skills()) do
			local name = "skill:" .. sk.name
			wanted[name] = {
				path = sk.path,
				description = mare.text.trunc_width(one_line(sk.description), 60),
				args = sk.argument_hint,
				run = skill_run(owned, name, sk.name),
			}
		end
		for name, cur in pairs(owned) do
			if not wanted[name] then
				owned[name] = nil
				cur.dispose()
			end
		end
		for name, want in pairs(wanted) do
			local cur = owned[name]
			if not cur then
				local dispose = commands:register(name, {
					submits_prompt = true,
					description = want.description,
					args = want.args,
					run = want.run,
				})
				owned[name] = { dispose = dispose, path = want.path, description = want.description, args = want.args }
			else
				cur.path = want.path
				-- a changed menu entry is registered again, unless another plugin's definition is
				-- stacked over ours (ours then stays underneath, its path updated)
				local info = commands:get(name)
				local ours_on_top = info and info.description == cur.description and info.args == cur.args
				if ours_on_top and (want.description ~= cur.description or want.args ~= cur.args) then
					local dispose = commands:register(name, {
						submits_prompt = true,
						description = want.description,
						args = want.args,
						run = want.run,
					})
					cur.dispose()
					cur.dispose, cur.description, cur.args = dispose, want.description, want.args
				end
			end
		end
	end
	local function register_commands(commands, sub)
		local owned, syncing, again = {}, false, false
		-- one sync at a time (the scans yield); a request while one runs repeats it once
		local function sync()
			if syncing then
				again = true
				return
			end
			syncing = true
			repeat
				again = false
				local ok, err = pcall(sync_commands, commands, owned)
				if not ok then
					mare.log("warn", "context: syncing template and skill commands failed: " .. tostring(err))
				end
			until not again
			syncing = false
		end
		sync()
		-- a skill the agent wrote, a git pull, a new workspace; the readiness check before a
		-- prompt calls D.sync_commands when an instruction file or skill changed. The scans
		-- yield, so event listeners run them in their own fiber, never inside the dispatch.
		local function sync_later()
			ctx:spawn(sync)
		end
		sub:on("turn/completed", sync_later)
		sub:on("workspace/changed", sync_later)
		D.sync_commands = sync
		sub:effect(function()
			return function()
				if D.sync_commands == sync then
					D.sync_commands = nil
				end
			end
		end, "context template and skill commands")
		-- /skills also lists what the scan warned about or skipped (warnings are
		-- shown there and in doctor, never as a startup interruption)
		local base = commands:get("skills")
		if base then
			commands:register("skills", {
				description = base.description,
				availability = base.availability,
				acp_args = false,
				run = function()
					sync()
					local probs = context.skill_problems(context, ctx)
					local note = D.skills.budget_note()
					if #probs > 0 or note then
						local lines = { ("Skill warnings (%d):"):format(#probs + (note and 1 or 0)) }
						for _, pr in ipairs(probs) do
							lines[#lines + 1] = ("%s %s: %s"):format(pr.skipped and "✗" or "!", pr.path, pr.message)
						end
						if note then
							lines[#lines + 1] = "! " .. note
						end
						ui.notify(table.concat(lines, "\n"), "warning")
					end
					local list = {}
					---@type mare.SelectItem[]
					local items = {}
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
		register_commands(sub.commands, sub)
	end)
end
