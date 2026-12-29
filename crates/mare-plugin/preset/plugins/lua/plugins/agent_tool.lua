-- plugins.agent_tool: the `plugins` tool's work, loaded on its first call (plugins/plugins.lua
-- registers it). `list` reads the catalog; `enable` asks the user, records the choice and syncs.
-- The reload that loads the plugin waits for the end of the turn (plugins.pending_reload).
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

function M.create(ctx, run, queue_reload)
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
		queue_reload(entry.name)
		return reply({ ok = true, enabled = true, loads = "after this turn" })
	end

	return function(args, tctx)
		if args.action == "list" then
			return list(args)
		end
		return enable(args, tctx)
	end
end

return M
