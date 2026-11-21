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

local closest, validate_working

local WORKING_PRESETS = {
	spinner = true,
	codex = true,
	cc = true,
	kimi = true,
	combined = true,
	shimmer = true,
	pulse = true,
	dots = true,
	wave = true,
	foam = true,
	sail = true,
	sea = true,
}
local WORKING_GLYPHS = {
	braille = true,
	ember = true,
	moon = true,
	phase = true,
	wave = true,
	swell = true,
	sail = true,
	bullet = true,
	pulse = true,
	none = true,
}
local WORKING_KEYS = {
	preset = true,
	glyph = true,
	label = true,
	time = true,
	elapsed = true,
	tokens = true,
	esc = true,
	sep = true,
	tail = true,
	tools = true,
	interval_ms = true,
	frames = true,
	verbs = true,
}

validate_working = function(v, path, say)
	local ok = true
	local function check_preset(p)
		if type(p) ~= "string" then
			return
		end
		if not WORKING_PRESETS[p] then
			local near = closest and closest(p, WORKING_PRESETS) or nil
			say(
				("option `%s.preset`: unknown preset `%s`%s"):format(
					path,
					p,
					near and (" — did you mean `" .. near .. "`?") or ""
				)
			)
			ok = false
		end
	end
	local function check_glyph(g)
		if type(g) ~= "string" then
			return
		end
		if not WORKING_GLYPHS[g] then
			local near = closest and closest(g, WORKING_GLYPHS) or nil
			say(
				("option `%s.glyph`: unknown glyph `%s`%s"):format(
					path,
					g,
					near and (" — did you mean `" .. near .. "`?") or ""
				)
			)
			ok = false
		end
	end
	if type(v) == "string" then
		local first = true
		for raw in string.gmatch(v, "[^,]+") do
			local part = string.match(raw, "^%s*(.-)%s*$")
			if first then
				first = false
				if part ~= "" then
					check_preset(part)
				end
			else
				local k, val = string.match(part, "^(%w+)=(.+)$")
				if not k then
					say(("option `%s`: invalid working fragment `%s`"):format(path, part))
					ok = false
				elseif k == "glyph" then
					check_glyph(val)
				elseif not WORKING_KEYS[k] or k == "preset" then
					local near = closest and closest(k, WORKING_KEYS) or nil
					say(
						("unknown option `%s.%s`%s"):format(
							path,
							k,
							near and (" — did you mean `" .. path .. "." .. near .. "`?") or ""
						)
					)
					ok = false
				end
			end
		end
	elseif type(v) == "table" then
		for k in pairs(v) do
			if type(k) ~= "string" or not WORKING_KEYS[k] then
				local near = (type(k) == "string" and closest) and closest(k, WORKING_KEYS) or nil
				say(
					("unknown option `%s.%s`%s"):format(
						path,
						tostring(k),
						near and (" — did you mean `" .. path .. "." .. near .. "`?") or ""
					)
				)
				ok = false
			end
		end
		check_preset(v.preset)
		check_glyph(v.glyph)
	end
	return ok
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
		webserver = {
			type = "table",
			luals_type = "mare.WebserverOpts",
			default = {
				enabled = false,
				host = "127.0.0.1",
				port = 0,
				trusted_hosts = {},
				allowed_origins = {},
				remote_admin = false,
				plain_http = false,
				max_connections = 256,
				header_read_timeout_ms = 30000,
				ws_max_message_bytes = 64 * 1024 * 1024,
				ws_max_frame_bytes = 16 * 1024 * 1024,
				ws_ping_interval_ms = 15000,
				ws_pong_timeout_ms = 10000,
				accept_partial = {},
			},
			desc = "Host HTTP/WebSocket RPC listener (SPEC §5.13): { enabled, host, port, token?, trusted_hosts, allowed_origins, remote_admin, tls_cert?, tls_key?, plain_http?, max_connections, header_read_timeout_ms, ws_max_message_bytes, ws_max_frame_bytes, ws_ping_interval_ms, ws_pong_timeout_ms, accept_partial }",
		},
		border = {
			type = "string",
			default = "rounded",
			desc = "panel/popup borders: rounded|single|double|thick|hidden",
		},
		icons = { type = "string", desc = "icon set: nerd|unicode|ascii (default: auto-detect)" },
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
		reduce_motion = {
			type = "boolean",
			default = false,
			peer = true,
			desc = "no spinner animation or other motion: static status text instead (SPEC §6.5)",
		},
		working_indicator = {
			type = { "string", "table" },
			desc = "alias for `ui.working`: a preset (spinner | codex | cc | kimi | combined | shimmer | pulse | dots | wave | foam | sail | sea) or override table",
		},
		terminal = {
			type = "table",
			luals_type = "mare.TerminalOpts",
			default = {
				ambiwidth = "single",
				color = "auto",
				probe = {
					enabled = true,
					background = true,
				},
			},
			fields = {
				ambiwidth = {
					type = "enum",
					choices = { "single", "double" },
					default = "single",
					apply = "live",
					desc = "width of East Asian ambiguous characters (bullets, ✓, ⚠ …): single|double, like Vim (default single)",
				},
				color = {
					type = "string",
					choices = { "auto", "truecolor", "256", "16", "none" },
					default = "auto",
					desc = 'terminal color depth: "auto" | "truecolor" | "256" | "16" | "none"',
				},
				probe = {
					type = "table",
					default = { enabled = true, background = true },
					fields = {
						enabled = {
							type = "boolean",
							default = true,
							desc = "enable post-first-frame terminal capability probe",
						},
						background = {
							type = "boolean",
							default = true,
							desc = "include OSC 11 background query in the terminal probe",
						},
					},
					desc = "startup terminal probe controls",
				},
			},
			desc = "terminal capability, probing, and ambiwidth configuration (`terminal.{ambiwidth,color,probe.{enabled,background}}`)",
		},
		ui = {
			type = "table",
			luals_type = "mare.UiOpts",
			default = {
				layout = {
					regions = {},
				},
				working = {
					preset = "combined",
					glyph = "swell",
				},
			},
			fields = {
				layout = {
					type = "table",
					desc = "stacked region layout configuration: { order = { ... }, regions = { ... } }",
				},
				working = {
					type = { "string", "table" },
					default = { preset = "combined", glyph = "swell" },
					desc = 'working indicator look: preset name or table { preset = "combined", glyph = "swell", label, elapsed, time, tokens, esc, sep, tail, tools, interval_ms, frames, verbs }',
				},
			},
			desc = "UI configuration: { layout = { ... }, working = ... }",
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
closest = function(name, names)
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
mare._closest = closest

local function where()
	return mare.caller_site and mare.caller_site() or nil
end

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

local function deepcopy(v, depth)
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

-- Older option proxies can be retained by callers across a reload. They must not mutate the
-- committed table while the replacement is being evaluated; the config coroutine may write.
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

-- the sources at `key` and below it
local function clear_sources(key)
	for k in pairs(mare._sources) do
		if k == key or k:sub(1, #key + 1) == key .. "." then
			mare._sources[k] = nil
		end
	end
end

-- Tracks per-evaluation whether an invalid `plugins.preset` invalidated prior preset layers,
-- clearing `C.plugins.preset` (the candidate table, never live `mare.config`) without leaving
-- stale state when a higher layer sets a valid preset.
local function set_preset_state(active)
	if type(package) == "table" and type(package.loaded) == "table" then
		package.loaded["mare.preset_cleared"] = not active
	end
	if not active then
		if type(C.plugins) == "table" then
			C.plugins.preset = nil
		end
		clear_sources("plugins.preset")
	end
end

local validate_ui_config = require("config_api_ui_layout")(mare, luatype)
local validators = require("config_api_validate")(mare, {
	STRUCT = STRUCT,
	luatype = luatype,
	where = where,
	in_config_scope = in_config_scope,
	merge = merge,
	deepcopy = deepcopy,
	validate_ui_config = validate_ui_config,
	validate_working = validate_working,
	clear_sources = clear_sources,
	closest = closest,
	set_preset_state = set_preset_state,
})
local check_options = validators.check_options
local check_plugin = validators.check_plugin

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
		if name == "preset" then
			error("`plugins.preset` cannot be modified at runtime", 0)
		end
		-- a runtime write is one transaction (config_txn.lua): validated, committed, applied by
		-- the owner and announced, or refused with nothing changed
		return mare._config_write({ [name] = t or {} }, nil, at)
	end
	if name == "preset" then
		if check_plugin(name, t) then
			set_preset_state(true)
			C.plugins = C.plugins or {}
			C.plugins.preset = t
			record_leaves("plugins.preset", t, nil, at)
		else
			set_preset_state(false)
		end
		return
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
local function validate_runtime_table(tbl)
	local problems = mare._validate_options(tbl)
	if #problems > 0 then
		error(table.concat(problems, "; "), 3)
	end
end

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
			elseif mare.options[name] and mare.options[name].type == "object" and runtime_write() then
				local cand = type(C[name]) == "table" and deepcopy(C[name]) or {}
				local p = { table.unpack(path) }
				p[#p + 1] = k
				key_set(cand, p, v)
				validate_runtime_table({ [name] = cand })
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
		if o and (o.type == "table" or o.type == "object") then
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
			validate_runtime_table({ [name] = value })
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
