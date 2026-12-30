-- plugins.agent_tool: the `plugins` tool's work, loaded on its first call (plugins/plugins.lua
-- registers it). `list` reads the catalog; `enable` asks the user, records the choice and syncs;
-- `reload` asks the user (unless remembered for this session) and queues a single-plugin or full
-- reload that runs after the turn (plugins.pending_reload).
local extras_list = require("plugins.extras_list")

local M = {}

local MAX_ROWS = 40
local MAX_TEXT = 200 -- characters of a catalog description, and of the model's reason

local function one_line(text)
	return mare.text.cut(((text or ""):gsub("%c+", " ")), MAX_TEXT, { unit = "chars" })
end

local function reply(payload, is_error)
	return { content = mare.json.encode(payload), details = payload, is_error = is_error == true }
end

local function refuse(code, message, extra)
	local payload = extra or {}
	payload.ok, payload.code, payload.message = false, code, message
	return reply(payload, true)
end

--- The enabled entry that `entry` cannot run beside: either side may declare the conflict.
local function conflict_of(entry, catalog)
	for _, other in ipairs(catalog) do
		if
			other.enabled
			and other.name ~= entry.name
			and (table.find(entry.conflicts, other.name) or table.find(other.conflicts, entry.name))
		then
			return other.name
		end
	end
	return nil
end

--- Catalog entries this mare or platform cannot run, by name: `mare.plugins.catalog()` leaves them
--- out and the diagnostics name the constraint they fail.
local function incompatible()
	local out = {}
	for _, d in ipairs(mare.plugins.diagnostics()) do
		if d.constraint then
			out[d.plugin] = d
		end
	end
	return out
end

local function matches(entry, query)
	local words = { entry.name, entry.category, entry.description }
	for _, names in pairs(entry.provides or {}) do
		words[#words + 1] = table.concat(names, " ")
	end
	return table.concat(words, "\n"):lower():find(query:lower(), 1, true) ~= nil
end

local function provided(entry)
	local out = {}
	for kind, names in pairs(entry.provides or {}) do
		if #names > 0 then
			out[kind] = names
		end
	end
	return next(out) and out or nil
end

local function list(args)
	local catalog = mare.plugins.catalog()
	local names = {}
	for _, e in ipairs(catalog) do
		names[e.name] = true
	end
	local hidden = 0
	for name in pairs(incompatible()) do
		if not names[name] then
			hidden = hidden + 1
		end
	end
	if #catalog == 0 and hidden == 0 then
		return reply({
			catalog = "not_fetched",
			message = "The plugin catalog has not been fetched. Ask the user to open /plugins → Sources and refresh it.",
		})
	end
	local query = args.query ~= "" and args.query or nil
	local usable = {}
	for _, e in ipairs(catalog) do
		if not e.enabled and conflict_of(e, catalog) then
			hidden = hidden + 1
		elseif not query or matches(e, query) then
			usable[#usable + 1] = e
		end
	end
	table.sort(usable, function(a, b)
		if a.recommended ~= b.recommended then
			return a.recommended
		end
		for _, key in ipairs({ "category", "name" }) do
			if a[key] ~= b[key] then
				return a[key] < b[key]
			end
		end
		return a.source < b.source
	end)
	local rows = {}
	for i = 1, math.min(#usable, MAX_ROWS) do
		local e = usable[i]
		rows[i] = {
			name = e.name,
			source = e.source,
			category = e.category,
			description = one_line(e.description),
			enabled = e.enabled,
			recommended = e.recommended,
			managed = e.managed,
			provides = provided(e),
		}
	end
	return reply({ plugins = mare.json.array(rows), total = #usable, hidden = hidden })
end

--- The catalog entry to enable, or nil and the refusal.
local function find_entry(args, catalog)
	local found, sources = {}, {}
	for _, e in ipairs(catalog) do
		if e.name == args.name and (not args.source or e.source == args.source) then
			if e.enabled then
				return e
			end
			found[#found + 1], sources[#sources + 1] = e, e.source
		end
	end
	if #found > 1 then
		return nil, refuse("ambiguous", "Several catalogs have this plugin; pass `source`.", { sources = sources })
	end
	if found[1] then
		return found[1]
	end
	local problem = incompatible()[args.name]
	if problem then
		local platform = problem.constraint:find("^platforms") ~= nil
		return nil, refuse(platform and "unsupported_platform" or "incompatible", problem.message)
	end
	return nil, refuse("unknown_plugin", "Not in the plugin catalog. Use a name (and source) that `list` returned.")
end

local function safe_entry_name(name)
	return type(name) == "string"
		and name ~= ""
		and not name:find("[/\\]")
		and name ~= "."
		and name ~= ".."
		and not name:find("%c")
end

local function find_plugin_file(dir, name)
	if not dir or not safe_entry_name(name) then
		return nil
	end
	for _, candidate in ipairs({ dir .. "/" .. name .. ".lua", dir .. "/" .. name .. "/init.lua" }) do
		if mare.fs.stat(candidate) then
			return candidate
		end
	end
	return nil
end

local function existing_plugin_row(ctx, name)
	for _, row in ipairs(ctx.kernel:plugins()) do
		if row.name == name then
			return row
		end
	end
	return nil
end

local function source_path_of(name, origin)
	local status = mare.plugins.status(name)
	local path
	for _, src in ipairs(status.sources or {}) do
		if src.origin == origin and src.path then
			path = src.path
		end
	end
	return path
end

local function describe_origin(origin, path)
	local label = origin == "builtin" and "Built-in plugin"
		or origin == "package" and "Package plugin"
		or origin == "user" and "User plugin"
		or origin == "project" and "Project plugin"
		or "Plugin"
	return path and (label .. ": " .. path) or label
end

local function project_plugin_file(name)
	local proj = mare.project
	local root = proj and (proj.root or proj.start) or nil
	return root and find_plugin_file(root .. "/.mare/plugins", name) or nil
end

local function find_new_plugin_source(name)
	if not name or mare.no_user_plugins then
		return {}
	end
	local out = {}
	out.user = find_plugin_file(mare.paths.config .. "/plugins", name)
	for _, pkg in ipairs(mare.plugins.dirs()) do
		local p = find_plugin_file(pkg.dir .. "/plugins", name)
		if p then
			out.package_name, out.package_path = pkg.name, p
			break
		end
	end
	out.project = project_plugin_file(name)
	return out
end

function M.create(ctx, run, pending)
	local function enable(args, tctx)
		if type(args.name) ~= "string" or args.name == "" then
			return refuse("invalid_arguments", "`enable` needs a plugin `name`.")
		end
		local catalog = mare.plugins.catalog()
		local entry, refusal = find_entry(args, catalog)
		if not entry then
			return refusal
		end
		if not entry.managed then
			return refuse("managed", "This plugin is managed in init.lua; the user changes it there.", {
				enabled = entry.enabled,
			})
		end
		if entry.enabled then
			return reply({ ok = true, already_enabled = true })
		end
		local with = conflict_of(entry, catalog)
		if with then
			return refuse("conflict", "It conflicts with a plugin that is enabled.", { with = with })
		end

		local body = {}
		for _, line in ipairs({ one_line(args.reason), one_line(entry.description) }) do
			if line:match("%S") then
				body[#body + 1] = line
			end
		end
		body[#body + 1] = "Plugins run with your permissions and can read your files and run commands."
		local preview = extras_list.preview(entry)
		local choice, why = ctx.ui:select({
			title = ("Enable plugin %s?"):format(entry.name),
			body = body,
			items = { { label = "Enable", preview = preview }, { label = "Not now", preview = preview } },
			allow_search = false,
			cancel = tctx.cancel,
		})
		if why == "unavailable" then
			return refuse("no_ui", "Nobody can answer here, so nothing changed. Tell the user to run /plugins.")
		end
		if choice ~= 1 then
			return reply({
				ok = false,
				declined = true,
				message = "The user said not now. Do not ask again in this turn.",
			})
		end

		local accepted, err = mare.plugins.set_enabled(entry.name, true, entry.source)
		if not accepted then
			return refuse("refused", tostring(err))
		end
		ctx.bus:emit("plugins/plugin", { name = entry.name, enabled = true })
		local sync = run("sync", nil, true, tctx.cancel)
		if not sync.ok then
			-- the choice stays saved, as in the first-open offer: the next reload or start installs it
			return refuse(
				"sync_failed",
				"The choice is saved, but the plugin is not installed. Tell the user to run /reload once the download can work; it installs and loads the plugin.",
				{ saved = true, error = (sync.error or "sync failed"):match("[^\r\n]+") }
			)
		end
		local session = ctx:get("session")
		if session and session:info().ephemeral then
			-- a reload reopens a saved session but ends this one: the user picks the moment
			return reply({
				ok = true,
				enabled = true,
				loads = "on /reload",
				message = "This session is not saved, and a reload ends it. Tell the user to run /reload when ready.",
			})
		end
		pending.queue(entry.name)
		return reply({ ok = true, enabled = true, loads = "after this turn" })
	end

	local function reload(args, tctx)
		if args.name ~= nil and type(args.name) ~= "string" then
			return refuse("invalid_arguments", "`name` must be a string.")
		end
		local name = (args.name and args.name ~= "") and args.name or nil
		if name and not safe_entry_name(name) then
			return refuse(
				"invalid_arguments",
				"`name` must not contain path separators or control characters, or be `.` or `..`."
			)
		end
		local row = name and existing_plugin_row(ctx, name) or nil
		local kind = "full"
		local title, body = "", {}
		if row and name and name ~= "plugins" then
			kind = "plugin"
			local path = source_path_of(name, row.origin)
			title = ("Reload plugin %s?"):format(name)
			body[#body + 1] = describe_origin(row.origin, path)
		else
			local session = ctx:get("session")
			if session and session:info().ephemeral and mare.mode ~= "print" and mare.mode ~= "json" then
				return reply({
					ok = false,
					code = "ephemeral_session",
					loads = "on /reload",
					message = "This session is not saved, and a full reload ends it. Tell the user to run /reload when ready.",
				})
			end
			if name and name ~= "plugins" then
				local found = find_new_plugin_source(name)
				if not mare.trusted and found.project and not found.user and not found.package_path then
					return refuse(
						"untrusted_project",
						("This folder is not trusted, so %s in .mare/plugins will not be loaded. Tell the user to trust the folder or move the plugin to %s/plugins."):format(
							name,
							mare.paths.config
						)
					)
				end
				title = ("Full reload to load %s?"):format(name)
				body[#body + 1] = "This requires a full reload (all plugins, init.lua, and packages reload)."
				if found.package_path then
					body[#body + 1] = ("Package %s: %s"):format(found.package_name, found.package_path)
				elseif found.user then
					body[#body + 1] = "User plugin: " .. found.user
				elseif mare.trusted and found.project then
					body[#body + 1] = "Project plugin: " .. found.project
				elseif mare.no_user_plugins then
					body[#body + 1] = "Running with --clean: user, package, and project plugins are not loaded."
				else
					body[#body + 1] =
						"No matching plugin file was found in the user, package, or trusted project plugin directories."
				end
				if not mare.trusted and found.project then
					body[#body + 1] = "This folder is not trusted, so .mare/plugins is skipped."
				end
			elseif name == "plugins" then
				title = "Full reload to reload plugins?"
				body[#body + 1] =
					"Reloading the plugins plugin requires a full reload (all plugins, init.lua, and packages reload)."
				if row then
					body[#body + 1] = describe_origin(row.origin, source_path_of(name, row.origin))
				end
			else
				title = "Full reload all plugins?"
				body[#body + 1] = "This runs a full reload (all plugins, init.lua, and packages reload)."
				if not mare.trusted then
					body[#body + 1] = "This folder is not trusted, so .mare/plugins is skipped."
				end
			end
		end

		if not pending.is_remembered(name, kind) then
			local reason = one_line(args.reason)
			if reason:match("%S") then
				body[#body + 1] = "Agent reason: " .. reason
			end
			body[#body + 1] = "Plugins run with your permissions and can read your files and run commands."
			local items = name
					and {
						{ label = "Reload" },
						{ label = "Reload for this session" },
						{ label = "Not now" },
					}
				or { { label = "Reload" }, { label = "Not now" } }
			local choice, why = ctx.ui:select({
				title = title,
				body = body,
				items = items,
				allow_search = false,
				cancel = tctx.cancel,
			})
			if why == "unavailable" then
				return refuse("no_ui", "Nobody can answer here, so nothing was reloaded. Tell the user to run /reload.")
			end
			if choice == 2 and name then
				pending.remember(name, kind)
			elseif choice ~= 1 then
				return reply({
					ok = false,
					declined = true,
					message = why == "cancelled" and "The reload was cancelled. Do not ask again in this turn."
						or "The user said not now. Do not ask again in this turn.",
				})
			end
		end

		pending.queue_reload(name, kind)
		return reply({ ok = true, kind = kind, reloads = "after this turn" })
	end

	return function(args, tctx)
		if args.action == "list" then
			return list(args)
		end
		if args.action == "reload" then
			return reload(args, tctx)
		end
		return enable(args, tctx)
	end
end

return M
