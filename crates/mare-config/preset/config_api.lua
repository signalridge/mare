local mare, C = ...
mare._sources = mare._sources or {}
mare._warnings = mare._warnings or {}
-- plugin -> the first invalid `on_invalid = "fail"` option: that plugin does not start (an
-- essential service failing to start fails startup); reset with the warnings per evaluation
mare._plugin_failed = mare._plugin_failed or {}
mare._plugin_error = mare._plugin_error or {}
mare._layer = mare._layer or "user"
mare._plugin_defaults = mare._plugin_defaults or {}
-- plugin name → its `config_schema` (SPEC 5.8.2 第 2 条): what check_plugin checks values against
mare._plugin_schemas = mare._plugin_schemas or {}
mare._pending_on = mare._pending_on or {}
-- Plugins may mark configuration paths as sensitive for user-facing diagnostics. Keep old
-- marks across reloads: failing to unmark a field is safer than showing a previously hidden key.
mare._sensitive_config = mare._sensitive_config or {}
function mare.config_sensitive(path)
	assert(type(path) == "string" and path ~= "", "config_sensitive expects a non-empty dotted path")
	mare._sensitive_config[path] = true
end
function mare.config_sensitive_paths()
	local out = {}
	for path in pairs(mare._sensitive_config) do
		out[path] = true
	end
	return out
end

--- Core options: name -> { type, default, desc, peer? }. `peer = true` lets a peer connection
--- granted `options.set` write it (SPEC 5.9 第零部分第 8 条); everything else is owner-only.
--- Plugins' options are declared in their `config_schema`.
mare.options = mare.options
	or {
		-- model and effort carry no `peer = true` by design: a peer sets them exactly when it holds
		-- `llm.set_model` / `llm.set_effort` (the operation is the authorization; 协调 b12 #1)
		model = { type = "string", desc = "model as provider/id" },
		agents = {
			type = "table",
			luals_type = "mare.AgentLimits",
			default = { max_active = 16, max_depth = 4 },
			desc = "root-shared subagent limits: non-negative integers max_active (all live descendant threads) and max_depth (edges from root); zero disables delegation",
		},
		effort = { invocation_only = true, type = "string", desc = "invocation-only model effort override" },
		theme = {
			type = "table",
			luals_type = "table<mare.StyleName, string|mare.Style>",
			desc = "named style overrides { MareX = spec }",
		},
		editor = { type = "string", desc = "editor for Ctrl+G (default $VISUAL / $EDITOR)" },
		keys = { type = "table", luals_type = "table<string, string|false>", desc = "key -> action shorthand" },
		perf = {
			type = "table",
			desc = "cache sizes (entries, SPEC §6.7) { highlight_cache = 256, markdown_cache = 128, wrap_cache = 1024, preview_cache = 256 }",
		},
		models = { type = "table", luals_type = "table<string, table>", desc = "per-model overrides" },
		providers = {
			type = "table",
			luals_type = "table<string, mare.ProviderOpts>",
			desc = "providers (mare.provider): { base_url, api_key, headers, query_params, retries, stream_idle_timeout_ms, connect_timeout_ms, wire_api, login_hint, proxy, supports_web_search, web_search, web_search_config, cache_retention, supports_long_cache_retention, supports_prompt_cache_key }",
		},
		cache_retention = {
			type = "string",
			luals_type = '"none"|"short"|"long"',
			default = "short",
			desc = "prompt cache retention tier: none|short|long (default short)",
		},
		fallback_models = {
			type = "table",
			desc = "up to 3 models (provider/id or alias) tried in order when the current one is overloaded, missing or out of quota",
		},
		peer = {
			type = { "boolean", "table" },
			desc = 'peer socket + registry (SPEC §5.11): false disables; { name = "...", allow = { "prompt", "events", ... } } names the session and opens methods beyond the peer defaults; inbound messages always wait for the user',
		},
		border = {
			type = "string",
			default = "rounded",
			desc = "panel/popup borders: rounded|single|double|thick|hidden",
		},
		icons = { type = "string", desc = "icon set: nerd|unicode|ascii (default: auto-detect)" },
		ambiwidth = {
			type = "string",
			desc = "width of East Asian ambiguous characters (bullets, ✓, ⚠ …): single|double, like Vim (default single)",
		},
		spinner = {
			type = "table",
			desc = 'spinner glyphs: a list { "a", "b", … } or { frames = {…}, still = "•" } (still: the marker under reduce_motion); default braille',
		},
		markdown = {
			type = "table",
			desc = 'Markdown rendering: { glyphs = { bullet1 = "•", rule = "─", … }, code_line_numbers = false }',
		},
		images_protocol = {
			type = "string",
			desc = "terminal image protocol: kitty|iterm2|sixel|none (default: detected)",
		},
		copy = {
			type = "table",
			desc = "/copy (SPEC §6.5.2): { always_full = true } skips the code-block picker and copies the whole response",
		},
		flavor = {
			type = "string",
			default = "auto",
			desc = "theme flavor: auto (OSC 11 background query)|dark|light|installed name",
		},
		flavor_dark = {
			type = "string",
			default = "dark",
			desc = "flavor selected by auto on a dark or unknown terminal background",
		},
		flavor_light = {
			type = "string",
			default = "light",
			desc = "flavor selected by auto on a light terminal background",
		},
		logo = {
			type = { "boolean", "string" },
			desc = 'startup logo on a new session: true (pixel logo) | false | "compact" (one line)',
		},
		terminal_caps = {
			type = "table",
			desc = 'terminal capability overrides { { match = { TERM_PROGRAM = "…" }, caps = { sync = false, … } }, … }; ui/caps listeners may also adjust them',
		},
		paste_burst = {
			type = "boolean",
			desc = "treat a fast stream of keys as a paste (an Enter inside it inserts a newline); default on Windows only, where pastes aren't bracketed",
		},
		key_conflicts = {
			type = "table",
			desc = 'extra known key conflicts { { key = "ctrl+tab", terminal = "ghostty"|"any", by = "…", fix = "…" }, … } (appended to the built-in table)',
		},
		char_widths = {
			type = "table",
			desc = 'display width overrides { { from = 0x2600, to = 0x26FF, width = 2 }, { char = "⚡", width = 1 }, … }',
		},
		prompt = { type = "string", default = "❯", desc = "input prompt symbol" },
		permission = {
			type = "string",
			desc = "permission preset: read-only|auto|full-access (default: the permissions plugin's `preset`)",
		},
		update_check = {
			type = "boolean",
			default = true,
			desc = "check GitHub releases for a newer mare (at most daily, interactive sessions; nothing else is sent)",
		},
		news = {
			type = "boolean",
			default = true,
			desc = "after mare or an enabled extra is upgraded, show its NEWS.md once in the scrollback",
		},
		pkg = {
			type = "table",
			default = {
				url_format = "https://github.com/%s.git",
				allow_insecure = false,
				timeout = 120,
				concurrency = 8,
			},
			desc = 'packages (SPEC §3.3): { url_format = "https://github.com/%s.git" (short names), allow_insecure = false (http://, git://), timeout = 120 (seconds per git operation), concurrency = 8 (parallel fetches), extras_sources = { "owner/repo", … } (more extras catalogs) }',
		},
		net = {
			type = "table",
			default = {
				fake_ip = "off",
			},
			desc = 'network authorization: { fake_ip = "off"|"auto" } ("off" default; "auto" recognizes fake-IP 198.18.0.0/15 resolution shape and relaxes non-public checks for it)',
		},
		public_events = {
			type = "table",
			desc = "extra event names (or prefix*) added to the public headless/RPC event stream",
		},
		reduce_motion = {
			type = "boolean",
			default = false,
			peer = true,
			desc = "no spinner animation or other motion: static status text instead (SPEC §6.5)",
		},
		working_indicator = {
			type = { "string", "table" },
			default = "spinner",
			desc = 'the working line: a preset (spinner | codex | cc | kimi | combined | shimmer | pulse | dots) optionally followed by element overrides "combined,glyph=braille,label=accent,time=codex,tokens=on,esc=on,sep=dot"; or a table { preset = …, glyph = …, …, verbs = { thinking, responding, tool, exploring } }; everything holds still under reduce_motion',
		},
		ui = {
			type = "table",
			luals_type = "mare.UiOpts",
			default = {
				layout = {
					regions = {},
				},
			},
			desc = "UI layout configuration: { layout = { order = { ... }, regions = { ... } } }",
		},
		favorite_models = {
			type = "table",
			desc = "models (provider/id or alias) the model-cycle key steps through; without it, the recently used models",
		},
		trust_default = {
			type = "string",
			default = "ask",
			desc = "project trust for a folder with no saved decision (after --approve/--no-approve and trust/resolve plugins): ask|trust|distrust",
		},
		watchdog_ms = {
			invocation_only = true,
			invocation_note = "the watchdog starts before init.lua",
			type = "number",
			luals_type = "integer",
			default = 10000,
			desc = "per-callback limit for Lua that never yields (ms). CLI/env only: --set watchdog_ms=… or MARE_WATCHDOG_MS (the watchdog starts before init.lua, so a value written in init.lua has no effect)",
		},
		lua_memory_mb = {
			type = "number",
			luals_type = "integer",
			default = 512,
			desc = "Lua VM memory limit in MiB (0 disables the limit)",
		},
		policy_timeout_ms = {
			type = "number",
			luals_type = "integer",
			default = 30000,
			desc = "default timeout for policy/rewrite listeners without explicit timeout_ms (ms)",
		},
		shutdown_grace_ms = {
			type = "number",
			luals_type = "integer",
			default = 4000,
			desc = "grace period (ms) for cooperative tasks during host shutdown before process-tree termination",
		},
		slow_callback_ms = {
			type = "number",
			default = 2,
			desc = "Lua callback busy-time threshold in ms for slow-callback warnings and /profile callback timing aggregation",
		},
		slow_callback_record_ms = {
			type = "number",
			default = 1000,
			desc = "Lua callback busy-time threshold in ms above which individual slow callbacks are recorded in /profile",
		},
		slow_callback_table_rows = {
			type = "number",
			luals_type = "integer",
			default = 100,
			desc = "maximum number of (plugin, event) rows shown in the /profile callback timing table",
		},
	}
-- structural keys written by config functions (not user-facing options)
local STRUCT = {
	plugins = true,
	packages = true,
	tool_commands = true,
	tools_disabled = true,
	tools_enabled = true,
	tool_descriptions = true,
	prompt_sections = true,
	prompt_removed = true,
	command_aliases = true,
	model_aliases = true,
}

--- optimal string alignment distance (Levenshtein + adjacent transpositions, so `modle` → `model` is 1)
local function lev(a, b)
	if a == b then
		return 0
	end
	local la, lb = #a, #b
	if la == 0 then
		return lb
	end
	if lb == 0 then
		return la
	end
	local d = {}
	for i = 0, la do
		d[i] = { [0] = i }
	end
	for j = 0, lb do
		d[0][j] = j
	end
	for i = 1, la do
		local ca = a:byte(i)
		for j = 1, lb do
			local cb = b:byte(j)
			local v = math.min(d[i - 1][j] + 1, d[i][j - 1] + 1, d[i - 1][j - 1] + ((ca == cb) and 0 or 1))
			if i > 1 and j > 1 and ca == b:byte(j - 1) and a:byte(i - 1) == cb then
				v = math.min(v, d[i - 2][j - 2] + 1)
			end
			d[i][j] = v
		end
	end
	return d[la][lb]
end

--- closest name in `names` (a set or list) or nil
function mare._closest(name, names)
	local best, bd = nil, math.huge
	for k, v in pairs(names) do
		local cand = type(k) == "string" and k or v
		if type(cand) == "string" then
			local d = lev(name, cand)
			if d < bd or (d == bd and cand < best) then
				best, bd = cand, d
			end -- deterministic ties
		end
	end
	if best and bd <= math.max(2, #name // 3) then
		return best
	end
	return nil
end

local function where()
	return mare._where and mare._where() or nil
end

local validation_layer
-- while set, problems are collected here instead of becoming warnings (mare._validate_options)
local collecting
local function warn(msg)
	if collecting then
		table.insert(collecting, msg)
		return
	end
	local at = validation_layer or where()
	if at then
		msg = msg .. " (" .. at .. ")"
	end
	table.insert(mare._warnings, msg)
	if mare.log then
		pcall(mare.log, "warn", "config: " .. msg)
	end
end
--- a notice that never refuses a write (a deprecated option, an invocation-only one)
local function notice(msg)
	local previous = collecting
	collecting = nil
	warn(msg)
	collecting = previous
end
mare._warn = warn

local function luatype(v)
	if mare.json and mare.json.null and rawequal(v, mare.json.null) then
		return "null"
	end
	local t = type(v)
	if t == "number" then
		return "number"
	end
	return t
end

-- declared below (one validator for plugin and core options); check_option uses it
local check_entry

local UI_STACK_REGIONS = {
	live = { hideable = false, max_height = false },
	working = { hideable = true, max_height = false },
	["above-editor"] = { hideable = true, max_height = true },
	completion = { hideable = false, max_height = true, min_height = 3 },
	editor = { hideable = false, max_height = true },
	["below-editor"] = { hideable = true, max_height = true },
	status = { hideable = false, max_height = true },
}
local UI_OVERLAY_REGIONS = { ["which-key"] = true, notices = true, modal = true }
local MAX_REGION_NAME_LEN = 64

local function parse_ui_region_name(name)
	if type(name) ~= "string" then
		error(("ui.layout region name must be a string, got %s"):format(type(name)), 0)
	end
	if #name > MAX_REGION_NAME_LEN then
		error(("unknown layout region (name too long: %d bytes, max %d)"):format(#name, MAX_REGION_NAME_LEN), 0)
	end
	if UI_STACK_REGIONS[name] then
		return name
	end
	if UI_OVERLAY_REGIONS[name] then
		error(("`%s` is an overlay region and cannot be configured in ui.layout"):format(name), 0)
	end
	local near = mare._closest(name, UI_STACK_REGIONS)
	error(("unknown layout region `%s`%s"):format(name, near and (" — did you mean `" .. near .. "`?") or ""), 0)
end

local function validate_ui_config(value)
	if value == nil then
		return
	end
	if type(value) ~= "table" then
		error(("option `ui` expects a table, got %s"):format(luatype(value)), 0)
	end
	for k in pairs(value) do
		if k ~= "layout" then
			error(("unknown key `%s` in `ui`"):format(tostring(k)), 0)
		end
	end
	local layout = value.layout
	if layout == nil then
		return
	end
	if type(layout) ~= "table" then
		error(("ui.layout must be a table or nil, got %s"):format(luatype(layout)), 0)
	end
	local n = #layout
	local order
	if n > 0 then
		order = {}
		for i = 1, n do
			order[i] = layout[i]
		end
	end
	local regions
	for k, v in pairs(layout) do
		if type(k) == "number" and k >= 1 and k <= n and math.floor(k) == k then
			-- array element already collected
		elseif k == "order" then
			if order ~= nil then
				error("ui.layout cannot specify both array items and `order`", 0)
			end
			if type(v) ~= "table" then
				error(("ui.layout.order must be a list of region names, got %s"):format(luatype(v)), 0)
			end
			order = {}
			for i = 1, #v do
				order[i] = v[i]
			end
			for ok in pairs(v) do
				if type(ok) ~= "number" or ok < 1 or ok > #v or math.floor(ok) ~= ok then
					error(("unexpected key `%s` in ui.layout.order"):format(tostring(ok)), 0)
				end
			end
		elseif k == "regions" then
			if type(v) ~= "table" then
				error(("ui.layout.regions must be a table, got %s"):format(luatype(v)), 0)
			end
			regions = v
		else
			error(("unknown key `%s` in ui.layout"):format(tostring(k)), 0)
		end
	end
	if order ~= nil then
		local seen = {}
		local editor_pos, comp_pos
		for i, name in ipairs(order) do
			parse_ui_region_name(name)
			if seen[name] then
				error(("duplicate region `%s` in ui.layout"):format(name), 0)
			end
			seen[name] = true
			if name == "editor" then
				editor_pos = i
			elseif name == "completion" then
				comp_pos = i
			end
		end
		if not editor_pos then
			error("ui.layout must include `editor`", 0)
		end
		if not seen["status"] then
			error("ui.layout must include `status`", 0)
		end
		if comp_pos and math.abs(comp_pos - editor_pos) ~= 1 then
			error("`completion` must be adjacent to `editor` in ui.layout", 0)
		end
	end
	if regions ~= nil then
		for rname, rcfg in pairs(regions) do
			parse_ui_region_name(rname)
			if type(rcfg) ~= "table" then
				error(("ui.layout.regions.%s must be a table, got %s"):format(rname, luatype(rcfg)), 0)
			end
			local spec = UI_STACK_REGIONS[rname]
			for rk, rv in pairs(rcfg) do
				if rk == "hidden" then
					if type(rv) ~= "boolean" then
						error(("ui.layout.regions.%s.hidden must be a boolean"):format(rname), 0)
					end
					if rv and not spec.hideable then
						error(("region `%s` cannot be hidden"):format(rname), 0)
					end
				elseif rk == "max_height" then
					if type(rv) ~= "number" or math.floor(rv) ~= rv or rv < 0 then
						error(("ui.layout.regions.%s.max_height must be a positive integer"):format(rname), 0)
					end
					if not spec.max_height then
						error(("region `%s` does not support max_height"):format(rname), 0)
					end
					local min_h = spec.min_height or 1
					if rv < min_h then
						error(("max_height for region `%s` must be at least %d"):format(rname, min_h), 0)
					end
				else
					error(("unknown key `%s` in ui.layout.regions.%s"):format(tostring(rk), rname), 0)
				end
			end
		end
	end
end

local function check_option(name, value)
	local o = mare.options[name] or (STRUCT[name] and { type = "table" })
	if not o then
		local near = mare._closest(name, mare.options)
		warn(("unknown option `%s`%s"):format(name, near and (" — did you mean `" .. near .. "`?") or ""))
		return false
	end
	if name == "ui" then
		validate_ui_config(value)
	-- the same check as a plugin option's (SPEC 5.8.2 第 2 条): an invalid value is dropped
	elseif value ~= nil and o.type and not check_entry(nil, o, value, name) then
		return false
	end
	if o.deprecated then
		-- once per evaluation, however often it is set (the warning list is per evaluation)
		local msg = ("option `%s` is unused and will be removed"):format(name)
		local seen = false
		for _, w in ipairs(mare._warnings) do
			if w:sub(1, #msg) == msg then
				seen = true
				break
			end
		end
		if not seen then
			notice(msg)
		end
	end
	if o.invocation_only and value ~= nil and not validation_layer then
		local note = o.invocation_note and (" (" .. o.invocation_note .. ")") or ""
		notice(name .. " only takes effect via --set or MARE_" .. name:upper() .. note)
	end
	return true
end

local function record(key, layer, at)
	mare._sources[key] = { layer = layer or mare._layer, where = at }
end

-- an empty table has no leaves to record either way
local function is_list_value(t)
	return type(t) == "table" and #t > 0
end

--- record `key` and, below a table, every leaf (SPEC 5.8.2 第 4 条: sources are kept per leaf;
--- a list is one value, so one leaf)
local function record_leaves(key, value, layer, at)
	record(key, layer, at)
	if type(value) == "table" and not is_list_value(value) then
		for k, v in pairs(value) do
			if type(k) == "string" then
				record_leaves(key .. "." .. k, v, layer, at)
			end
		end
	end
end

-- Older option proxies can be retained by callers across a reload. They must not mutate the
-- committed table while the replacement is being evaluated; the config coroutine may write.
local deepcopy

local function in_config_scope()
	return mare._in_config and mare._config_coroutine == coroutine.running()
end

--- a write made at runtime (after startup installed the runtime surface, outside config
--- execution): it must validate before it commits (SPEC 5.8.2 第 6 条); a config file's write
--- (startup, /reload, a package or doctor VM) warns instead
local function runtime_write()
	return mare._layer_runtime ~= nil and not in_config_scope()
end

local function guard_option_write()
	if mare._config_stage and not (mare._in_config and mare._config_coroutine == coroutine.running()) then
		error("option update unavailable during config reload; retry afterwards", 3)
	end
end
mare._guard_option_write = guard_option_write

--- lazy.nvim opts merge: tables merge recursively, lists (and non-tables) replace
local function is_list(t)
	return type(t) == "table" and (#t > 0 or next(t) == nil)
end
local function merge(dst, src)
	for k, v in pairs(src) do
		if type(v) == "table" and not is_list(v) and type(dst[k]) == "table" and not is_list(dst[k]) then
			merge(dst[k], v)
		else
			dst[k] = v
		end
	end
end
mare._merge = merge

local check_options

--- mare.setup { model = ..., keys = {...}, theme = {...}, models = {...} }
function mare.setup(t)
	guard_option_write()
	local at = where()
	for k, v in pairs(t) do
		record_leaves(k, v, nil, at)
	end
	check_options(t)
	merge(C, t)
end

-- `plugins.preset`: a reserved field of the plugins table (SPEC §5.8.2 第 3 条), not a plugin
local PLUGIN_PRESETS = { minimal = true }
local function check_plugin_preset(v)
	if type(v) ~= "string" or not PLUGIN_PRESETS[v] then
		local names = {}
		for n in pairs(PLUGIN_PRESETS) do
			names[#names + 1] = n
		end
		table.sort(names)
		-- a configuration error (on_invalid = error): reported, then no preset applies
		warn(
			("unknown plugins.preset `%s` (presets: %s); no preset applies"):format(
				tostring(v),
				table.concat(names, ", ")
			)
		)
	end
end

-- One check for every entry point (init.lua, --set, MARE_*, runtime writes): a value against its
-- declaration `{ type, choices?, min?, max?, fields?, items?, values?, variants?, on_invalid? }`. Returns false
-- when the value as a whole is invalid (the caller drops it, so the declared default stays); an
-- object or map keeps its valid keys and drops the rest. `on_invalid = "error"` reports an error.
local function article(t)
	return (t:match("^[aeiou]") and "an " or "a ") .. t
end
local function check_object(plugin, fields, v, path, entry)
	local atomic = entry and (entry.atomic or entry.on_invalid == "error" or entry.on_invalid == "fail")
	local ok = true
	for k, x in pairs(v) do
		local sub = type(k) == "string" and fields[k] or nil
		if not sub then
			local near = type(k) == "string" and mare._closest(k, fields) or nil
			local msg = ("plugin `%s` has no option `%s.%s`%s"):format(
				plugin,
				path,
				tostring(k),
				near and (" — did you mean `" .. path .. "." .. near .. "`?") or ""
			)
			warn((atomic and "error: " or "") .. msg)
			if atomic then
				if plugin and not collecting then
					if entry.on_invalid == "fail" and not mare._config_stage then
						mare._plugin_failed[plugin] = mare._plugin_failed[plugin] or msg
					else
						mare._plugin_error[plugin] = mare._plugin_error[plugin] or msg
					end
				end
				ok = false
			else
				v[k] = nil
			end
		elseif not check_entry(plugin, sub, x, path .. "." .. k) then
			if atomic then
				ok = false
			else
				v[k] = nil
			end
		end
	end
	return ok
end
check_entry = function(plugin, entry, v, path)
	local function say(msg)
		local fail = entry.on_invalid == "fail"
		local err = entry.on_invalid == "error"
		warn(((err or fail) and "error: " or "") .. msg)
		if plugin and not collecting then
			if fail and not mare._config_stage then
				mare._plugin_failed[plugin] = mare._plugin_failed[plugin] or msg
			elseif err or (fail and mare._config_stage) then
				mare._plugin_error[plugin] = mare._plugin_error[plugin] or msg
			end
		end
		return false
	end
	-- one validator for plugin options and core options (`plugin == nil`)
	local label = plugin and ("plugin `%s` option `%s`"):format(plugin, path) or ("option `%s`"):format(path)
	local want = entry.type
	if want == "union" then
		-- `{ type = "union", variants = { entry, … } }`: the value matches one form exactly (an
		-- unknown field or a wrong leaf fails that form rather than being dropped from it)
		local reasons = {}
		for _, variant in ipairs(entry.variants or {}) do
			local previous = collecting
			collecting = {}
			check_entry(plugin, variant, type(v) == "table" and mare._deepcopy(v) or v, path)
			local problems = collecting
			collecting = previous
			if #problems == 0 then
				return true
			end
			reasons[#reasons + 1] = problems[1]
		end
		return say(("%s matches none of its forms: %s"):format(label, table.concat(reasons, "; or ")))
	end
	if type(want) == "table" then
		-- plain alternatives (`{ "string", "table" }`): the value is one of these Lua types
		local actual = luatype(v)
		for _, t in ipairs(want) do
			if t == actual or (t == "integer" and math.type(v) == "integer") then
				return true
			end
		end
		return say(("%s expects %s, got %s"):format(label, article(table.concat(want, " or ")), actual))
	end
	local actual = luatype(v)
	local expected = ({
		integer = "number",
		list = "table",
		object = "table",
		map = "table",
		union = "table",
	})[want]
	if expected == nil and want ~= "enum" then
		expected = want
	end
	if want == "enum" and (not entry.choices or #entry.choices == 0) then
		expected = "string"
	end
	if expected and actual ~= expected then
		return say(("%s expects %s, got %s"):format(label, article(want == "enum" and "string" or want), actual))
	end
	if want == "integer" and math.type(v) ~= "integer" and v ~= math.floor(v) then
		return say(("%s expects an integer, got %s"):format(label, tostring(v)))
	end
	if want == "number" or want == "integer" then
		if entry.min and v < entry.min then
			return say(("%s: %s is below the minimum %s"):format(label, tostring(v), tostring(entry.min)))
		end
		if entry.max and v > entry.max then
			return say(("%s: %s is above the maximum %s"):format(label, tostring(v), tostring(entry.max)))
		end
	end
	if entry.choices and (want == "enum" or want == "string") then
		local ok = false
		local labels = {}
		for _, c in ipairs(entry.choices) do
			ok = ok or c == v
			labels[#labels + 1] = tostring(c)
		end
		if not ok then
			return say(("%s: `%s` is not one of %s"):format(label, tostring(v), table.concat(labels, ", ")))
		end
	end
	if want == "list" then
		local count = 0
		for k in pairs(v) do
			if type(k) ~= "number" or math.type(k) ~= "integer" or k < 1 then
				return say(("%s expects a list, got non-list key `%s`"):format(label, tostring(k)))
			end
			count = count + 1
		end
		for i = 1, count do
			if v[i] == nil then
				return say(("%s expects a contiguous list"):format(label))
			end
		end
		if entry.items then
			for i = 1, count do
				if not check_entry(plugin, entry.items, v[i], ("%s[%d]"):format(path, i)) then
					return false -- a list is one value: invalid as a whole
				end
			end
		end
	elseif want == "object" and type(entry.fields) == "table" then
		return check_object(plugin, entry.fields, v, path, entry)
	elseif want == "map" and entry.values then
		for k, x in pairs(v) do
			if not check_entry(plugin, entry.values, x, path .. "." .. tostring(k)) then
				v[k] = nil
			end
		end
	end
	return true
end

-- `plugins.<name>.enabled`: the slot switch (SPEC 3.5.1), not a plugin option, for every known
-- plugin whether or not it declares a config_schema. Not a boolean: warned, and false is returned
-- so the caller drops this layer's value (an earlier layer's stays).
local function check_enabled(name, v)
	if type(v) ~= "boolean" then
		warn(("plugin `%s` option `enabled` expects a boolean, got %s"):format(name, luatype(v)))
		return false
	end
	return true
end

local deferred_plugins = {}
local plugins_declared = false
local rechecking_deferred = false

local function check_plugin(name, t)
	if name == "preset" then
		check_plugin_preset(t)
		return true
	end
	local schema = mare._plugin_schemas[name]
	if schema then
		if t ~= nil and type(t) ~= "table" then
			warn(("plugin `%s` expects a table, got %s"):format(name, luatype(t)))
			return true
		end
		for k, v in pairs(t or {}) do
			if k == "enabled" then
				if not check_enabled(name, v) then
					t[k] = nil
				end
			elseif type(k) == "string" and schema[k] then
				if not check_entry(name, schema[k], v, k) then
					t[k] = nil
				end
			else
				local near = type(k) == "string" and mare._closest(k, schema) or nil
				warn(
					("plugin `%s` has no option `%s`%s"):format(
						name,
						tostring(k),
						near and (" — did you mean `" .. near .. "`?") or ""
					)
				)
				t[k] = nil
			end
		end
		return true
	end
	if t ~= nil and type(t) ~= "table" then
		warn(("plugin `%s` expects a table, got %s"):format(name, luatype(t)))
		return false
	end
	local defaults = mare._plugin_defaults[name]
	if next(mare._plugin_defaults) ~= nil and defaults == nil then
		if
			(in_config_scope() or (validation_layer ~= nil and not plugins_declared))
			and not collecting
			and not rechecking_deferred
		then
			-- Package plugins are declared only after config files/CLI layers finish (merge_package_opts),
			-- so defer unknown names during config evaluation instead of falsely warning mid-eval.
			-- Non-config calls warn immediately.
			deferred_plugins[#deferred_plugins + 1] = {
				name = name,
				opts = type(t) == "table" and deepcopy(t) or t,
				at = validation_layer or where(),
			}
			return false
		end
		local near = mare._closest(name, mare._plugin_defaults)
		warn(("unknown plugin `%s`%s"):format(name, near and (" — did you mean `" .. near .. "`?") or ""))
		return false
	elseif defaults then
		-- a plugin that declares no options (no `config_schema`): only the slot switch
		for k, v in pairs(t or {}) do
			if k == "enabled" then
				if not check_enabled(name, v) then
					t[k] = nil
				end
			else
				warn(("plugin `%s` has no option `%s` (it declares no config_schema)"):format(name, tostring(k)))
				t[k] = nil
			end
		end
		return true
	end
	return false
end

-- Shared soft contract for file APIs, invocation layers, and runtime option writes.
check_options = function(t)
	if type(t) ~= "table" then
		return
	end
	for name, value in pairs(t) do
		-- an unknown name only warns (it may be read by code that registers it later); a known
		-- option's invalid value is taken out, so its default stays
		if not check_option(name, value) and mare.options[name] then
			t[name] = nil
		end
		if name == "plugins" and type(value) == "table" then
			for plugin, opts in pairs(value) do
				check_plugin(plugin, opts)
			end
		end
	end
end
--- The problems `t` (option → value, `plugins` included) has, without warning or writing
--- anything: what a runtime write must not commit (SPEC 5.8.2 第 6 条).
function mare._validate_options(t)
	local previous = collecting
	collecting = {}
	local ok, err = pcall(check_options, t)
	local problems = collecting
	collecting = previous
	if not ok then
		problems[#problems + 1] = tostring(err)
	end
	return problems
end

-- the sources at `key` and below it
local function clear_sources(key)
	for k in pairs(mare._sources) do
		if k == key or k:sub(1, #key + 1) == key .. "." then
			mare._sources[k] = nil
		end
	end
end

--- Re-check deferred plugin entries once package plugins have been declared in merge_package_opts.
--- Uses each entry's saved location `at` and prunes invalid keys from `plugins`.
local function check_deferred_plugins(plugins)
	plugins_declared = true
	local entries = deferred_plugins
	deferred_plugins = {}
	if #entries == 0 then
		return nil
	end
	local prev_layer = validation_layer
	local prev_recheck = rechecking_deferred
	rechecking_deferred = true
	local rebuilt = {}
	local ok, err = pcall(function()
		for _, d in ipairs(entries) do
			validation_layer = d.at
			local opts = d.opts
			if check_plugin(d.name, opts) and type(opts) == "table" then
				rebuilt[d.name] = rebuilt[d.name] or {}
				merge(rebuilt[d.name], opts)
			end
		end
	end)
	validation_layer = prev_layer
	rechecking_deferred = prev_recheck
	if not ok then
		error(err, 0)
	end
	if type(plugins) ~= "table" or next(rebuilt) == nil then
		return nil
	end
	for name, clean in pairs(rebuilt) do
		if type(plugins[name]) == "table" then
			for k in pairs(plugins[name]) do
				if clean[k] == nil then
					plugins[name][k] = nil
					clear_sources("plugins." .. name .. "." .. tostring(k))
				else
					plugins[name][k] = clean[k]
				end
			end
		end
	end
	return plugins
end

--- Check an invocation layer (command line, environment) like any other entry point and return
--- it with the invalid values of declared plugin options taken out (their defaults stay).
--- When `flush_deferred` is true, re-check deferred plugin options against newly declared package
--- plugins and return the pruned `plugins` table (or nil).
function mare._check_config(t, layer, flush_deferred)
	if flush_deferred then
		return check_deferred_plugins(t)
	end
	local previous = validation_layer
	validation_layer = layer
	local ok, err = pcall(check_options, t)
	validation_layer = previous
	if not ok then
		error(err, 0)
	end
	return t
end

-- the sources at `path` and below it
local function sources_at(path)
	local out = {}
	for sk, src in pairs(mare._sources) do
		if sk == path or sk:sub(1, #path + 1) == path .. "." then
			out[sk] = src
		end
	end
	return out
end

--- mare.config_clear(path): clear one layer's override (SPEC 5.8.2 第 4 条; `nil` cannot say
--- "clear"). In a config file: the value at `path` (any depth) and its sources go, so the default or
--- a later layer applies. At runtime: the runtime write of an option (`name` or
--- `plugins.<plugin>.<option>`) goes and the startup configuration shows through again, with its
--- source, applied and announced like a write. A path nothing set is a no-op.
function mare.config_clear(path)
	guard_option_write()
	assert(type(path) == "string" and path ~= "", "config_clear: path must be a non-empty string")
	if not runtime_write() then
		local parts = {}
		for part in path:gmatch("[^.]+") do
			parts[#parts + 1] = part
		end
		local t = C
		for i = 1, #parts - 1 do
			t = type(t) == "table" and t[parts[i]] or nil
		end
		if type(t) == "table" then
			t[parts[#parts]] = nil
		end
		clear_sources(path)
		return
	end
	if path:find("^plugins%.") then
		if not mare._config_clear_runtime(path) then
			error("config_clear at runtime takes a whole option: `name` or `plugins.<plugin>.<option>`", 2)
		end
		return
	end
	if path:find(".", 1, true) then
		error("config_clear at runtime takes a whole option: `name` or `plugins.<plugin>.<option>`", 2)
	end
	local base = mare._runtime_base and mare._runtime_base[path]
	if base == nil then
		return -- nothing was written at runtime
	end
	mare._runtime_base[path] = nil
	if base.existed then
		C[path] = mare._deepcopy(base.value)
	else
		C[path] = nil
	end
	clear_sources(path)
	for sk, src in pairs(base.sources or {}) do
		mare._sources[sk] = src
	end
	if mare._option_changed then
		mare._option_changed(path, mare.o[path])
	end
end

--- mare.plugin(name, opts): deep-merge over the plugin's default opts
function mare.plugin(name, t)
	guard_option_write()
	local at = where()
	if runtime_write() then
		-- a runtime write is one transaction (config_txn.lua): validated, committed, applied by
		-- the owner and announced, or refused with nothing changed
		return mare._config_write({ [name] = t or {} }, nil, at)
	end
	check_plugin(name, t)
	C.plugins = C.plugins or {}
	C.plugins[name] = C.plugins[name] or {}
	local own = C.plugins[name]
	merge(own, t or {})
	local schema = mare._plugin_schemas[name] or {}
	for k, v in pairs(t or {}) do
		local entry = schema[k]
		if entry and (entry.type == "union" or entry.type == "list") then
			-- a union or a list is one value: replaced, never merged into the old one
			own[k] = mare._deepcopy(v)
			clear_sources("plugins." .. name .. "." .. k)
		end
		record_leaves("plugins." .. name .. "." .. k, v, nil, at)
	end
end

deepcopy = function(v, depth)
	if type(v) ~= "table" then
		return v
	end
	depth = depth or 0
	if depth > 64 then
		return v
	end
	local out = {}
	for k, x in pairs(v) do
		out[k] = deepcopy(x, depth + 1)
	end
	return out
end
mare._deepcopy = deepcopy
local function key_get(t, path)
	for _, k in ipairs(path) do
		if type(t) ~= "table" then
			return nil
		end
		t = t[k]
	end
	return t
end
mare._key_get = key_get
local function key_set(t, path, v)
	for i = 1, #path - 1 do
		if type(t[path[i]]) ~= "table" then
			t[path[i]] = {}
		end
		t = t[path[i]]
	end
	t[path[#path]] = v
end
mare._key_set = key_set

--- mare.o.<name>: read (value, falling back to the default) / write (takes effect immediately).
--- A table option the user hasn't set reads through a proxy (defaults are never handed out, so
--- they can't be changed by accident); a dotted write (`mare.o.pkg.url_format = …`) creates the
--- user's table, records the source as `pkg.url_format` and reports the option as changed.
local option_proxy
option_proxy = function(name, path)
	local function default_at(p)
		local o = mare.options[name]
		return key_get(o and o.default, p)
	end
	local function merged()
		local base = deepcopy(default_at(path))
		local own = key_get(C[name], path)
		if type(base) ~= "table" then
			base = {}
		end
		if type(own) == "table" then
			merge(base, deepcopy(own))
		end
		return base
	end
	return setmetatable({}, {
		__index = function(_, k)
			local p = { table.unpack(path) }
			p[#p + 1] = k
			local own, d = key_get(C[name], p), default_at(p)
			if type(own) == "table" or (type(d) == "table" and own == nil) then
				-- own fields over the default's, at any depth
				return option_proxy(name, p)
			end
			if own ~= nil then
				return own
			end
			return d
		end,
		__newindex = function(_, k, v)
			guard_option_write()
			if name == "ui" then
				local cand = type(C[name]) == "table" and deepcopy(C[name]) or {}
				local p = { table.unpack(path) }
				p[#p + 1] = k
				key_set(cand, p, v)
				validate_ui_config(cand)
			end
			if type(C[name]) ~= "table" then
				C[name] = {}
			end
			local t = C[name]
			for _, seg in ipairs(path) do
				if type(t[seg]) ~= "table" then
					t[seg] = {}
				end
				t = t[seg]
			end
			t[k] = v
			local key = name
			for _, seg in ipairs(path) do
				key = key .. "." .. tostring(seg)
			end
			record(key .. "." .. tostring(k), mare._layer_runtime or nil, where())
			if mare._option_changed then
				mare._option_changed(name, C[name])
			end
		end,
		__pairs = function()
			return next, merged(), nil
		end,
		__len = function()
			return #merged()
		end,
	})
end

mare.o = setmetatable({}, {
	__index = function(_, name)
		local o, own = mare.options[name], C[name]
		if o and o.type == "table" then
			-- a table option reads own fields over the default's and takes dotted writes; with
			-- nothing to merge (no default) the user's own table is handed out as it is
			if type(o.default) == "table" and (own == nil or type(own) == "table") then
				return option_proxy(name, {})
			elseif own == nil then
				return option_proxy(name, {})
			end
		end
		if own ~= nil then
			return own
		end
		if o then
			return o.default -- may be false: never `o and o.default or nil`
		end
		return nil
	end,
	__newindex = function(_, name, value)
		guard_option_write()
		if not runtime_write() then
			local t = { [name] = value }
			check_options(t)
			if value ~= nil and t[name] == nil then
				return -- invalid: reported, the default stays
			end
		else
			-- a runtime write commits only a valid candidate; the old value stays otherwise
			local problems = mare._validate_options({ [name] = value })
			if #problems > 0 then
				error(table.concat(problems, "; "), 2)
			end
			if mare._remember_base then
				mare._remember_base(name, C[name] ~= nil, C[name], sources_at(name))
			end
		end
		C[name] = value
		record(name, mare._layer_runtime or nil, where())
		if mare._option_changed then
			mare._option_changed(name, value)
		end
	end,
})

local function on_now_owned(...)
	local off = mare._on_now(...)
	table.insert(mare._on_unsub, off)
	return off
end

--- mare.on(event, fn): subscribe from init.lua (e.g. "model/changed" for per-model options); a
--- native listener on the host's fiber once the kernel exists (CK-3), as a plugin's `ctx:on`:
--- a waterfall listener is `fn(value, ..., next)` and passes on with `next(...)`; a decision point
--- is voted on with `mare.policy.voter`, not listened to
function mare.on(event, fn)
	if type(event) ~= "string" or event == "" then
		error("mare.on: the event must be a non-empty string", 2)
	end
	if type(fn) ~= "function" then
		error("mare.on: the listener must be a function", 2)
	end
	local in_config = mare._in_config and mare._config_coroutine == coroutine.running()
	if not in_config and mare._on_now then
		return on_now_owned(event, fn)
	end
	table.insert(mare._pending_on, { event, fn })
end

mare.policy = {}
--- mare.policy.voter(point, fn, opts?): vote on a decision point (tool/before, tool/approval, …)
--- from init.lua, as a plugin's `ctx.policy:voter`; `opts` = { timeout_ms? }. The voters run in
--- their declaration order, after the host's readiness vote
function mare.policy.voter(point, fn, opts)
	-- checked here, as it is called: an error is the config evaluation's (rolled back, the old
	-- voters stay), never found only after the commit withdrew them
	-- the decision points are known to a full host only (it sets `_policy_points` before
	-- init.lua runs); a short-lived VM (mare pkg / sandbox / doctor, flag discovery) evaluates the
	-- config without them and only collects the declaration
	if type(point) ~= "string" or point == "" then
		error("mare.policy.voter: the point must be a non-empty string", 2)
	end
	local points = rawget(mare, "_policy_points")
	if points and not points[point] then
		error(("mare.policy.voter: `%s` is not a decision point"):format(point), 2)
	end
	if type(fn) ~= "function" then
		error("mare.policy.voter: the voter must be a function", 2)
	end
	if opts ~= nil and type(opts) ~= "table" then
		error("mare.policy.voter: opts must be a table", 2)
	end
	opts = opts or {}
	for key, value in pairs(opts) do
		-- no `prepend`: init.lua's voters run in their declaration order, after the host's own
		if key == "timeout_ms" then
			if type(value) ~= "number" or value < 0 or value ~= value then
				error("mare.policy.voter: opts.timeout_ms must be a non-negative number", 2)
			end
		else
			error(("mare.policy.voter: unknown option `%s`"):format(tostring(key)), 2)
		end
	end
	local in_config = mare._in_config and mare._config_coroutine == coroutine.running()
	if not in_config and mare._on_now then
		return on_now_owned(point, fn, opts)
	end
	table.insert(mare._pending_on, { point, fn, opts })
end

-- Feature-specific config functions (mare.tool.command, mare.model, …) are not defined
-- here: plugins declare them in their `config_api` field and the core installs them
-- (see install_plugin_config_api), so the kernel stays free of feature knowledge.

-- what the runtime write transaction (config_txn.lua) uses of this evaluation's config layer
mare._cfg_internal = {
	C = C,
	record_leaves = record_leaves,
	clear_sources = clear_sources,
	sources_at = sources_at,
}
