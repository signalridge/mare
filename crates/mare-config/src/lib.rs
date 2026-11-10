//! Configuration is Lua (SPEC §9): `~/.config/mare/init.lua`, then a trusted project's
//! `.mare/init.lua`. Both run in a short-lived VM with the full `mare` API; the config calls
//! (`mare.setup`, `mare.plugin`, `mare.packages`, plus whatever plugins declare in `config_api`,
//! record plain data, which becomes the JSON config handed to the host and `mare pkg`.
//!
//! Runtime choices (`/model`, `/effort`, …) are persisted to `~/.local/state/mare/state.json`
//! and used as defaults on the next start; values set explicitly in init.lua win.

pub mod trust;

use std::path::PathBuf;

use serde_json::{Map, Value};

#[derive(Clone, Debug)]
pub struct Config {
    pub value: Value,
    /// config warnings (unknown options, wrong types) with did-you-mean hints
    pub warnings: Vec<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self { value: Value::Object(Map::new()), warnings: vec![] }
    }
}

/// Install the `config_api` functions declared by plugin definitions:
/// `config_api = { ["tool.command"] = function(C, def) ... end }` becomes `mare.tool.command(def)`,
/// writing into the config table `C`. Later definitions win on name clashes.
pub const PLUGIN_CONFIG_API: &str = r#"
local mare, C, apis = ...
for _, api in ipairs(apis) do
  for path, fn in pairs(api) do
    local t, last = mare, nil
    local parts = {}
    for seg in string.gmatch(path, "[^%.]+") do parts[#parts + 1] = seg end
    for i = 1, #parts - 1 do
      if not t[parts[i]] then
        if mare._config_api_undo then
          mare._config_api_undo[#mare._config_api_undo + 1] = { target = t, key = parts[i] }
        end
        t[parts[i]] = {}
      end
      t = t[parts[i]]
    end
    last = parts[#parts]
    if mare._config_api_undo then
      mare._config_api_undo[#mare._config_api_undo + 1] = { target = t, key = last, old = t[last] }
    end
    t[last] = function(...)
      if mare._config_stage and not (mare._in_config and mare._config_coroutine == coroutine.running()) then
        error('config update unavailable during config reload; retry afterwards', 2)
      end
      return fn(C, ...)
    end
  end
end
"#;

/// Config API installed into every VM (config VM and host VM). `C` is the table that collects
/// settings (in the host VM it is the live `mare.config`). SPEC §9.1: option registry (`mare.o`,
/// Neovim `vim.o` style) with sources (`/config`, Neovim `:verbose set`), did-you-mean warnings,
/// lazy.nvim-style deep merge for plugin opts, `mare.builtins` (§3.5.1) and `mare.on`.
pub const CONFIG_API: &str = r#"
local mare, C = ...
mare._sources = mare._sources or {}
mare._warnings = mare._warnings or {}
mare._layer = mare._layer or "user"
mare._plugin_defaults = mare._plugin_defaults or {}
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
  for path in pairs(mare._sensitive_config) do out[path] = true end
  return out
end

--- Core options: name -> { type, default, desc }. Plugins' options live in their `config` (opts).
mare.options = mare.options or {
  model = { type = "string", desc = "model as provider/id" },
  effort = { type = "string", default = "medium", desc = "reasoning effort: off|minimal|low|medium|high|xhigh|max" },
  theme = { type = "table", desc = "named style overrides { MareX = spec }" },
  notify = { type = "string", default = "unfocused", desc = "terminal notifications: always|unfocused|never" },
  scroll_lines = { type = "number", default = 3, desc = "lines per scroll step in the transcript" },
  editor = { type = "string", desc = "editor for Ctrl+G (default $VISUAL / $EDITOR)" },
  keys = { type = "table", desc = "key -> action shorthand" },
  perf = { type = "table", desc = "cache sizes (entries, SPEC §6.7) { highlight_cache = 256, markdown_cache = 128, wrap_cache = 1024, preview_cache = 256 }" },
  models = { type = "table", desc = "per-model overrides" },
  providers = { type = "table", desc = "providers (mare.provider): { base_url, api_key, headers, query_params, retries, stream_idle_timeout_ms, connect_timeout_ms, wire_api, login_hint, proxy }" },
  fallback_models = { type = "table", desc = "up to 3 models (provider/id or alias) tried in order when the current one is overloaded, missing or out of quota" },
  peer = { desc = "peer socket + registry (SPEC §5.11): false disables; { name = \"...\", allow = { \"prompt\", \"events\", ... } } names the session and opens methods beyond the peer defaults; inbound messages always wait for the user" },
  border = { type = "string", default = "rounded", desc = "panel/popup borders: rounded|single|double|thick|hidden" },
  icons = { type = "string", desc = "icon set: nerd|unicode|ascii (default: auto-detect)" },
  ambiwidth = { type = "string", desc = "width of East Asian ambiguous characters (bullets, ✓, ⚠ …): single|double, like Vim (default single)" },
  markdown = { type = "table", desc = "Markdown rendering: { glyphs = { bullet1 = \"•\", rule = \"─\", … }, code_line_numbers = false }" },
  images_protocol = { type = "string", desc = "terminal image protocol: kitty|iterm2|sixel|none (default: detected)" },
  copy = { type = "table", desc = "/copy (SPEC §6.5.2): { always_full = true } skips the code-block picker and copies the whole response" },
  flavor = { type = "string", default = "auto", desc = "theme flavor: auto (OSC 11 background query)|dark|light" },
  logo = { desc = "startup logo on a new session: true (pixel logo) | false | \"compact\" (one line)" },
  terminal_caps = { type = "table", desc = "terminal capability overrides { { match = { TERM_PROGRAM = \"…\" }, caps = { sync = false, … } }, … }; ui/caps listeners may also adjust them" },
  paste_burst = { type = "boolean", desc = "treat a fast stream of keys as a paste (an Enter inside it inserts a newline); default on Windows only, where pastes aren't bracketed" },
  key_conflicts = { type = "table", desc = "extra known key conflicts { { key = \"ctrl+tab\", terminal = \"ghostty\"|\"any\", by = \"…\", fix = \"…\" }, … } (appended to the built-in table)" },
  char_widths = { type = "table", desc = "display width overrides { { from = 0x2600, to = 0x26FF, width = 2 }, { char = \"⚡\", width = 1 }, … }" },
  prompt = { type = "string", default = "❯", desc = "input prompt symbol" },
  permission = { type = "string", desc = "permission preset: read-only|auto|full-access (default: the permissions plugin's `preset`)" },
  update_check = { type = "boolean", default = true, desc = "check GitHub releases for a newer mare (at most daily, interactive sessions; nothing else is sent)" },
  news = { type = "boolean", default = true, desc = "after mare or an enabled extra is upgraded, show its NEWS.md once in the scrollback" },
  pkg = { type = "table", default = { url_format = "https://github.com/%s.git", allow_insecure = false, timeout = 120, concurrency = 8 },
    desc = "packages (SPEC §3.3): { url_format = \"https://github.com/%s.git\" (short names), allow_insecure = false (http://, git://), timeout = 120 (seconds per git operation), concurrency = 8 (parallel fetches), extras_sources = { \"owner/repo\", … } (more extras catalogs) }" },
  public_events = { type = "table", desc = "extra event names (or prefix*) added to the public headless/RPC event stream" },
  reduce_motion = { type = "boolean", default = false, desc = "no spinner animation or other motion: static status text instead (SPEC §6.5)" },
  favorite_models = { type = "table", desc = "models (provider/id or alias) the model-cycle key steps through; without it, the recently used models" },
  trust_default = { type = "string", default = "ask", desc = "project trust for a folder with no saved decision (after --approve/--no-approve and trust/resolve plugins): ask|trust|distrust" },
}
-- structural keys written by config functions (not user-facing options)
local STRUCT = {
  plugins = true, packages = true, tool_commands = true, tools_disabled = true, tools_enabled = true,
  builtins = true, tool_descriptions = true, prompt_sections = true, prompt_removed = true,
  command_aliases = true, model_aliases = true,
}

--- optimal string alignment distance (Levenshtein + adjacent transpositions, so `modle` → `model` is 1)
local function lev(a, b)
  if a == b then return 0 end
  local la, lb = #a, #b
  if la == 0 then return lb end
  if lb == 0 then return la end
  local d = {}
  for i = 0, la do d[i] = { [0] = i } end
  for j = 0, lb do d[0][j] = j end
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
      if d < bd or (d == bd and cand < best) then best, bd = cand, d end -- deterministic ties
    end
  end
  if best and bd <= math.max(2, #name // 3) then return best end
  return nil
end

local function where()
  return mare._where and mare._where() or nil
end

local function warn(msg)
  local at = where()
  if at then msg = msg .. " (" .. at .. ")" end
  table.insert(mare._warnings, msg)
  if mare.log then pcall(mare.log, "warn", "config: " .. msg) end
end
mare._warn = warn

local function luatype(v)
  local t = type(v)
  if t == "number" then return "number" end
  return t
end

local function check_option(name, value)
  local o = mare.options[name]
  if not o then
    if STRUCT[name] then return true end
    local near = mare._closest(name, mare.options)
    warn(("unknown option `%s`%s"):format(name, near and (" — did you mean `" .. near .. "`?") or ""))
    return false
  end
  if value ~= nil and o.type and luatype(value) ~= o.type then
    warn(("option `%s` expects a %s, got %s"):format(name, o.type, luatype(value)))
  end
  return true
end

local function record(key, layer, at)
  mare._sources[key] = { layer = layer or mare._layer, where = at }
end

-- Older option proxies can be retained by callers across a reload. They must not mutate the
-- committed table while the replacement is being evaluated; the config coroutine may write.
local function guard_option_write()
  if mare._config_stage and not (mare._in_config and mare._config_coroutine == coroutine.running()) then
    error('option update unavailable during config reload; retry afterwards', 3)
  end
end

--- lazy.nvim opts merge: tables merge recursively, lists (and non-tables) replace
local function is_list(t) return type(t) == "table" and (#t > 0 or next(t) == nil) end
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

--- mare.setup { model = ..., effort = ..., keys = {...}, theme = {...}, models = {...} }
function mare.setup(t)
  guard_option_write()
  local at = where()
  for k, v in pairs(t) do
    check_option(k, v)
    record(k, nil, at)
  end
  merge(C, t)
end

--- mare.plugin(name, opts): deep-merge over the plugin's default opts
function mare.plugin(name, t)
  guard_option_write()
  local at = where()
  local defaults = mare._plugin_defaults[name]
  if next(mare._plugin_defaults) ~= nil and defaults == nil then
    local near = mare._closest(name, mare._plugin_defaults)
    warn(("unknown plugin `%s`%s"):format(name, near and (" — did you mean `" .. near .. "`?") or ""))
  elseif defaults then
    for k, v in pairs(t or {}) do
      if k ~= "enabled" and defaults[k] == nil and next(defaults) ~= nil then
        local near = mare._closest(k, defaults)
        warn(("plugin `%s` has no option `%s`%s"):format(name, k, near and (" — did you mean `" .. near .. "`?") or ""))
      elseif defaults[k] ~= nil and v ~= nil and luatype(defaults[k]) ~= luatype(v) then
        warn(("plugin `%s` option `%s` expects a %s, got %s"):format(name, k, luatype(defaults[k]), luatype(v)))
      end
    end
  end
  C.plugins = C.plugins or {}
  C.plugins[name] = C.plugins[name] or {}
  merge(C.plugins[name], t or {})
  for k in pairs(t or {}) do
    record("plugins." .. name .. "." .. k, nil, at)
  end
end

--- mare.packages { "owner/repo", { "owner/repo", only, version|tag|branch|commit, opts, opts_extend,
---   config, init, enabled, optional, dependencies, submodules, name }, "owner/repo:subdir",
---   { dir = "~/code/x" }, { import = "packages" } }
--- (SPEC §3.3, lazy.nvim spec): normalized here; versions, installing and the lock are Rust's.
--- Every declaration is kept as a fragment; `mare._finalize_packages()` (after the config files
--- ran) merges the fragments of each package (lazy.nvim `core/plugin.lua` / `meta.lua`):
--- scalars: the last declaration wins; `dependencies` and `only` are merged; `opts` deep-merge
--- with the last write winning (lazy `Util.merge`), `opts(pkg, opts)` functions transform the
--- result, `opts_extend` paths append lists instead of replacing them; any `enabled = false`
--- disables the package (it keeps its lock entry), and so are the dependencies only it needs;
--- a package declared only with `optional = true` is dropped. Package opts are
--- `{ <plugin> = {...} }` defaults under that plugin's options (mare.plugin wins).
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
local function key_get(t, path)
	for _, k in ipairs(path) do
		if type(t) ~= "table" then
			return nil
		end
		t = t[k]
	end
	return t
end
local function key_set(t, path, v)
	for i = 1, #path - 1 do
		if type(t[path[i]]) ~= "table" then
			t[path[i]] = {}
		end
		t = t[path[i]]
	end
	t[path[#path]] = v
end
local function split_dots(s)
	local out = {}
	for seg in string.gmatch(s, "[^%.]+") do
		out[#out + 1] = seg
	end
	return out
end
--- a full git address by git's rules (mare-pkg `source::classify`): `<helper>::`, `scheme://`,
--- an absolute or drive path, or scp `[user@]host:path` (a colon before the first `/`, not a
--- drive letter); anything else is a short name, where `owner/repo:subdir` is Yazi's subdir
local function is_address(s)
	if s:find("^%a[%w+.-]*::") or s:find("^%a[%w+.-]*://") then
		return true
	end
	if s:find("^[/\\]") or s:find("^%a:[/\\]") or s:find("^%a:$") then
		return true
	end
	local colon, slash = s:find(":", 1, true), s:find("/", 1, true)
	return colon ~= nil and colon > 1 and (slash == nil or colon < slash)
end
local function split_subdir(name)
	if is_address(name) then
		return name
	end
	local repo, sub = name:match("^([^:]+):(.+)$")
	if repo then
		return repo, sub
	end
	return name
end

-- per evaluation (this chunk runs again for every evaluation of the config)
local P = {
	order = {}, -- package ids in first-declaration order
	frags = {}, -- id -> { {fields, deps}, ... }
	explicit = {}, -- id -> declared directly (not only as somebody's dependency)
	needed = {}, -- id -> { [needer id] = true }
	imported = {}, -- import module -> true (lazy.nvim `self.modules`: each imported once)
	stack = {}, -- imports being evaluated (cycle detection)
}
local MAX_IMPORT_DEPTH = 16
local MAX_DECL_DEPTH = 32

local function find_pkg(name)
	for _, e in ipairs(C.packages or {}) do
		if e.name == name then
			return e
		end
	end
end

local add_decl

--- lazy.nvim `Util.lsmod`: `lua/<mod>.lua`, `lua/<mod>/init.lua`, `lua/<mod>/*.lua` and
--- `lua/<mod>/<dir>/init.lua`, sorted
local function module_files(mod)
	local base = mare.paths.config .. "/lua/" .. mod:gsub("%.", "/")
	local out = {}
	if mare.fs.exists(base .. ".lua") then
		out[#out + 1] = { mod, base .. ".lua" }
	end
	local entries = {}
	for _, f in ipairs(mare.fs.list(base) or {}) do
		local n = type(f) == "table" and f.name or f
		if type(n) == "string" then
			entries[#entries + 1] = n
		end
	end
	table.sort(entries)
	for _, n in ipairs(entries) do
		if n == "init.lua" then
			table.insert(out, 1, { mod, base .. "/init.lua" })
		elseif n:match("%.lua$") then
			out[#out + 1] = { mod .. "." .. n:sub(1, -5), base .. "/" .. n }
		elseif mare.fs.exists(base .. "/" .. n .. "/init.lua") then
			out[#out + 1] = { mod .. "." .. n, base .. "/" .. n .. "/init.lua" }
		end
	end
	return out
end

local function import(p)
	local mod = p.import
	if type(mod) ~= "string" or mod == "" then
		warn('mare.packages: `import` is a module name under ~/.config/mare/lua ("packages")')
		return
	end
	local en = p.enabled
	if type(en) == "function" then
		local ok, v = pcall(en, p)
		en = ok and v ~= false and v ~= nil
	end
	if en == false then
		return
	end
	for _, m in ipairs(P.stack) do
		if m == mod then
			local chain = table.concat(P.stack, " → ") .. " → " .. mod
			warn(("mare.packages: import cycle %s (skipped)"):format(chain))
			return
		end
	end
	if P.imported[mod] then
		return
	end
	if #P.stack >= MAX_IMPORT_DEPTH then
		warn(("mare.packages: imports nested more than %d deep at %s (skipped)"):format(MAX_IMPORT_DEPTH, mod))
		return
	end
	P.imported[mod] = true
	P.stack[#P.stack + 1] = mod
	local count = 0
	for _, f in ipairs(module_files(mod)) do
		local chunk, err = loadfile(f[2])
		local ok, decl = false, err
		if chunk then
			ok, decl = pcall(chunk)
		end
		if ok and type(decl) == "table" then
			for _, d in ipairs(decl) do
				count = count + 1
				add_decl(d, nil, #P.stack)
			end
		elseif ok and decl == nil then
		-- a file that only calls mare.packages itself
		else
			warn(("mare.packages import %s (%s): %s"):format(mod, f[2], tostring(decl)))
		end
	end
	P.stack[#P.stack] = nil
	if count == 0 then
		warn(
			("mare.packages: import %s found no package declarations (lua/%s.lua or lua/%s/*.lua)"):format(
				mod,
				mod:gsub("%.", "/"),
				mod:gsub("%.", "/")
			)
		)
	end
end

add_decl = function(p, needer, depth)
	depth = depth or 0
	if depth > MAX_DECL_DEPTH then
		warn("mare.packages: declarations nested too deeply (a dependency that contains itself?)")
		return
	end
	if type(p) == "string" then
		p = { p }
	end
	if type(p) ~= "table" then
		warn('mare.packages: each entry is a "owner/repo" string or a table')
		return
	end
	if p.import then
		return import(p)
	end
	local e = {}
	for k, v in pairs(p) do
		if type(k) == "string" then
			e[k] = v
		end
	end
	-- the source is `[1]`; `name` is only the shown name (lazy.nvim) — or the id when there's no [1]
	local name = p[1] or p.name
	if p[1] and p.name and p.name ~= p[1] then
		e.display = p.name
	end
	if not name and p.dir then
		name = tostring(p.dir):match("([^/\\]+)[/\\]*$")
	end
	if type(name) ~= "string" then
		warn("mare.packages: an entry without a name or dir")
		return
	end
	-- "owner/repo:subdir" (Yazi); full addresses (scp `user@host:path` too) keep their colons
	if not e.subdir then
		local repo, sub = split_subdir(name)
		if sub then
			name, e.subdir = repo, sub
		end
	end
	e.name = name
	-- enabled may be a function (per machine / environment), decided now
	if type(e.enabled) == "function" then
		local ok, v = pcall(e.enabled, e)
		e.enabled = ok and v ~= false and v ~= nil
	end
	if type(e.only) == "string" then
		e.only = { e.only }
	end
	if type(e.opts_extend) == "string" then
		e.opts_extend = { e.opts_extend }
	end
	local fresh = P.frags[name] == nil
	if fresh then
		P.frags[name] = {}
		P.order[#P.order + 1] = name
	end
	if needer then
		P.needed[name] = P.needed[name] or {}
		P.needed[name][needer] = true
	else
		P.explicit[name] = true
	end
	-- dependencies: names (declared too when they aren't; a table spec is a declaration)
	local deps = {}
	for _, d in ipairs(e.dependencies or {}) do
		local dn = type(d) == "string" and d or (type(d) == "table" and (d[1] or d.name)) or nil
		if type(dn) == "string" then
			dn = (split_subdir(dn))
			deps[#deps + 1] = dn
			if type(d) == "table" then
				add_decl(d, name, depth + 1)
			elseif P.frags[dn] == nil then
				add_decl({ d }, name, depth + 1)
			else
				P.needed[dn] = P.needed[dn] or {}
				P.needed[dn][name] = true
			end
		end
	end
	e.dependencies = nil
	table.insert(P.frags[name], { fields = e, deps = deps })
	-- a live (pre-finalize) view: one entry per package in C.packages
	C.packages = C.packages or {}
	local prev = find_pkg(name)
	if prev then
		for k, v in pairs(e) do
			if k ~= "opts" then
				prev[k] = v
			end
		end
	else
		local live = {}
		for k, v in pairs(e) do
			live[k] = v
		end
		table.insert(C.packages, live)
	end
end

function mare.packages(list)
	guard_option_write()
	C.packages = C.packages or {}
	if type(list) ~= "table" then
		warn("mare.packages takes a list of declarations")
		return
	end
	for _, p in ipairs(list) do
		add_decl(p, nil, #P.stack)
	end
end

--- lazy.nvim `core/plugin.lua` `_values`: a function transforms the opts so far
--- (`opts(pkg, opts)`, returning nil keeps the table it got), a table deep-merges over them
--- (last write wins) except the `opts_extend` paths, whose lists are concatenated.
local function pkg_values(ret, values, extend, info)
	if values == nil then
		return ret
	end
	if type(values) == "function" then
		local ok, r = pcall(values, info, ret)
		if not ok then
			warn(("package %s: opts function failed: %s"):format(info.name, tostring(r)))
			return ret
		end
		if r == nil then
			return ret
		end
		return type(r) == "table" and r or ret
	end
	if type(values) ~= "table" then
		return ret
	end
	local lists = {}
	for _, key in ipairs(extend) do
		local path = split_dots(key)
		local r, v = key_get(ret, path), key_get(values, path)
		if type(r) == "table" and type(v) == "table" then
			local l = {}
			for _, x in ipairs(r) do
				l[#l + 1] = x
			end
			for _, x in ipairs(v) do
				l[#l + 1] = x
			end
			lists[#lists + 1] = { path = path, list = l }
		end
	end
	merge(ret, deepcopy(values))
	for _, l in ipairs(lists) do
		key_set(ret, l.path, l.list)
	end
	return ret
end

--- Merge the fragments into C.packages and put enabled packages' opts under C.plugins. Called
--- once per evaluation, after the config files ran.
function mare._finalize_packages()
	if #P.order == 0 then
		return
	end
	local out, by, dead, off = {}, {}, {}, {}
	for _, id in ipairs(P.order) do
		local m, deps, only, extend, enabled, optional_all = {}, {}, nil, {}, true, true
		local seen_dep, seen_only, seen_ext = {}, {}, {}
		for _, f in ipairs(P.frags[id]) do
			local x = f.fields
			for k, v in pairs(x) do
				if k ~= "opts" and k ~= "opts_extend" and k ~= "only" and k ~= "enabled" and k ~= "optional" then
					m[k] = v
				end
			end
			if x.enabled == false then
				enabled = false
			end
			if x.optional ~= true then
				optional_all = false
			end
			for _, d in ipairs(f.deps) do
				if not seen_dep[d] then
					seen_dep[d] = true
					deps[#deps + 1] = d
				end
			end
			if type(x.only) == "table" then
				only = only or {}
				for _, o in ipairs(x.only) do
					if not seen_only[o] then
						seen_only[o] = true
						only[#only + 1] = o
					end
				end
			end
			for _, k in ipairs(type(x.opts_extend) == "table" and x.opts_extend or {}) do
				if not seen_ext[k] then
					seen_ext[k] = true
					extend[#extend + 1] = k
				end
			end
		end
		m.name = id
		m.dependencies = #deps > 0 and deps or nil
		m.only = only
		m._extend = extend
		if optional_all then
			dead[id] = true
		end
		if not enabled then
			off[id] = true
		end
		by[id] = m
	end
	-- what only dropped or disabled packages need is dropped / disabled with them
	local changed = true
	while changed do
		changed = false
		for _, id in ipairs(P.order) do
			if not P.explicit[id] and P.needed[id] and not dead[id] and not off[id] then
				local live, any_off = false, false
				for parent in pairs(P.needed[id]) do
					if not dead[parent] and not off[parent] then
						live = true
					end
					if off[parent] then
						any_off = true
					end
				end
				if not live then
					if any_off then
						off[id] = true
					else
						dead[id] = true
					end
					changed = true
				end
			end
		end
	end
	local layer = {}
	for _, id in ipairs(P.order) do
		local m = by[id]
		if not dead[id] then
			if off[id] then
				m.enabled = false
				m.opts = nil
			else
				m.enabled = nil
				local info = { name = id, display = m.display, dir = m.dir, subdir = m.subdir }
				local acc = {}
				for _, f in ipairs(P.frags[id]) do
					acc = pkg_values(acc, f.fields.opts, m._extend, info)
				end
				m.opts = next(acc) ~= nil and acc or nil
				for plugin, o in pairs(acc) do
					if type(plugin) == "string" and type(o) == "table" then
						layer[plugin] = layer[plugin] or {}
						merge(layer[plugin], deepcopy(o))
					end
				end
			end
			m._extend = nil
			out[#out + 1] = m
		end
	end
	C.packages = out
	if next(layer) ~= nil then
		C.plugins = C.plugins or {}
		for plugin, o in pairs(layer) do
			local base = o
			if type(C.plugins[plugin]) == "table" then
				merge(base, C.plugins[plugin])
			end
			C.plugins[plugin] = base
		end
	end
end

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
			if type(d) == "table" and (own == nil or type(own) == "table") then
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
		return o and o.default or nil
	end,
	__newindex = function(_, name, value)
		guard_option_write()
		check_option(name, value)
		C[name] = value
		record(name, mare._layer_runtime or nil, where())
		if mare._option_changed then
			mare._option_changed(name, value)
		end
	end,
})

--- mare.builtins.disable { ... } / enable { ... } / mare.builtins.profile = "minimal"
local builtins_api = {
  disable = function(names)
    guard_option_write()
    C.builtins = C.builtins or {}
    C.builtins.disabled = C.builtins.disabled or {}
    for _, n in ipairs(names) do table.insert(C.builtins.disabled, n) end
  end,
  enable = function(names)
    guard_option_write()
    C.builtins = C.builtins or {}
    C.builtins.enabled = C.builtins.enabled or {}
    for _, n in ipairs(names) do table.insert(C.builtins.enabled, n) end
  end,
}
mare.builtins = setmetatable({}, {
  __index = function(_, k)
    if builtins_api[k] then return builtins_api[k] end
    return C.builtins and C.builtins[k] or nil
  end,
  __newindex = function(_, k, v)
    guard_option_write()
    if k ~= "profile" then
      warn(("mare.builtins has no field `%s` (did you mean `profile`?)"):format(k))
    end
    C.builtins = C.builtins or {}
    C.builtins[k] = v
    record("builtins." .. k, nil, where())
  end,
})

--- mare.on(event, fn): subscribe from init.lua (e.g. "model/changed" for per-model options);
--- registered on the host once the kernel exists
function mare.on(event, fn)
  local in_config = mare._in_config and mare._config_coroutine == coroutine.running()
  if not in_config and mare._on_now then return mare._on_now(event, fn) end
  table.insert(mare._pending_on, { event, fn })
end

-- Feature-specific config functions (mare.tool.command, mare.model, …) are not defined
-- here: plugins declare them in their `config_api` field and the core installs them
-- (see install_plugin_config_api), so the kernel stays free of feature knowledge.
"#;

/// Every registered core option (the `mare.options` registry in [`CONFIG_API`]; a test keeps the
/// two in sync), for the `MARE_<NAME>` environment layer (SPEC §9.1 layer 5).
pub const CORE_OPTIONS: &[&str] = &[
    "model",
    "effort",
    "theme",
    "notify",
    "scroll_lines",
    "editor",
    "keys",
    "perf",
    "models",
    "providers",
    "fallback_models",
    "peer",
    "border",
    "icons",
    "ambiwidth",
    "markdown",
    "images_protocol",
    "copy",
    "flavor",
    "logo",
    "terminal_caps",
    "paste_burst",
    "key_conflicts",
    "char_widths",
    "prompt",
    "permission",
    "update_check",
    "news",
    "pkg",
    "public_events",
    "reduce_motion",
    "favorite_models",
    "trust_default",
];

/// Environment layer: `MARE_<OPTION>` for every core option (value parsed as JSON, else string:
/// `MARE_REDUCE_MOTION=true`, `MARE_PERF='{"highlight_cache":64}'`, `MARE_BORDER=single`). A
/// value that looks like JSON but doesn't parse is skipped (see [`env_warnings`]).
pub fn env_overrides() -> Vec<(String, Value)> {
    CORE_OPTIONS
        .iter()
        .filter_map(|name| {
            let v = std::env::var(format!("MARE_{}", name.to_uppercase())).ok()?;
            Some((name.to_string(), parse_value(&v).ok()?))
        })
        .collect()
}

/// Problems in the `MARE_<OPTION>` layer (values that look like JSON but don't parse), for the
/// warnings headless runs print and `--strict-config` refuses.
pub fn env_warnings() -> Vec<String> {
    CORE_OPTIONS
        .iter()
        .filter_map(|name| {
            let var = format!("MARE_{}", name.to_uppercase());
            let v = std::env::var(&var).ok()?;
            parse_value(&v).err().map(|e| format!("{var}: {e} (ignored)"))
        })
        .collect()
}

/// An override value: JSON when it parses, else the plain string. Something that is clearly
/// meant as JSON (starts with `{`, `[` or `"`) but doesn't parse is an error, not a string.
pub fn parse_value(v: &str) -> Result<Value, String> {
    match serde_json::from_str(v) {
        Ok(j) => Ok(j),
        Err(e) if v.trim_start().starts_with(['{', '[', '"']) => Err(format!("invalid JSON value {v:?}: {e}")),
        Err(_) => Ok(Value::String(v.to_string())),
    }
}

pub fn user_init() -> PathBuf {
    mare_shared::paths::config_dir().join("init.lua")
}

pub fn state_file() -> PathBuf {
    mare_shared::paths::state_dir().join("state.json")
}

impl Config {
    /// Fill unset keys from state.json (runtime choices persisted by plugins, e.g. `/model`).
    /// Generic: whatever top-level keys plugins stored there; explicit init.lua values win.
    /// Returns the keys taken from state.json (for `/config` sources).
    pub fn apply_state_defaults(&mut self) -> Vec<String> {
        let Some(serde_json::Value::Object(state)) = read_state() else { return vec![] };
        let obj = self.value.as_object_mut().unwrap();
        let mut taken = vec![];
        for (key, v) in state {
            if !obj.contains_key(&key) {
                taken.push(key.clone());
                obj.insert(key, v);
            }
        }
        taken
    }

    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.value.get(key).and_then(|v| v.as_str())
    }

    /// Set a dotted key like `plugins.tools.edit_mode`.
    pub fn set_dotted(&mut self, key: &str, value: Value) {
        let parts: Vec<&str> = key.split('.').collect();
        let mut cur = &mut self.value;
        for p in &parts[..parts.len() - 1] {
            if !cur.get(*p).is_some_and(|v| v.is_object()) {
                cur[*p] = Value::Object(Map::new());
            }
            cur = cur.get_mut(*p).unwrap();
        }
        cur[parts[parts.len() - 1]] = value;
    }
}

/// state.json's contents; a file that can't be parsed is reported (log) and ignored, never
/// treated as an empty state that a later write would replace (writers refuse it: `mare.state`).
pub fn read_state() -> Option<Value> {
    let s = std::fs::read_to_string(state_file()).ok()?;
    if s.trim().is_empty() {
        return None;
    }
    match serde_json::from_str(&s) {
        Ok(v) => Some(v),
        Err(e) => {
            tracing::warn!(
                "{} is corrupt (not valid JSON: {e}); saved runtime choices are ignored",
                state_file().display()
            );
            None
        }
    }
}

/// Parse a `KEY=VALUE` CLI override (`--set`); the value is JSON when it parses, else a string
/// ([`parse_value`]). A missing `=`, an empty key or broken JSON is an error.
pub fn parse_override(s: &str) -> Result<(String, Value), String> {
    let (k, v) = s.split_once('=').ok_or_else(|| format!("expected KEY=VALUE, got {s:?}"))?;
    let k = k.trim();
    if k.is_empty() || k.split('.').any(str::is_empty) {
        return Err(format!("invalid key {k:?} in {s:?}"));
    }
    Ok((k.to_string(), parse_value(v)?))
}

pub fn merge_json(base: &mut Value, other: Value) {
    match (base, other) {
        (Value::Object(b), Value::Object(o)) => {
            for (k, v) in o {
                match b.get_mut(&k) {
                    Some(bv) if bv.is_object() && v.is_object() => merge_json(bv, v),
                    _ => {
                        b.insert(k, v);
                    }
                }
            }
        }
        (b, o) => *b = o,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `MARE_<OPTION>` layer covers every option in the `mare.options` registry (SPEC §9.1).
    #[test]
    fn env_layer_covers_every_registered_option() {
        let start = CONFIG_API.find("mare.options = mare.options or {").expect("registry");
        let body = &CONFIG_API[start..];
        let body = &body[..body.find("\n}\n").expect("registry end")];
        let mut registered: Vec<&str> = body
            .lines()
            .skip(1)
            .filter_map(|l| l.strip_prefix("  ")?.split_once(" = {").map(|(k, _)| k))
            .filter(|k| !k.starts_with(' ') && k.chars().all(|c| c.is_ascii_lowercase() || c == '_'))
            .collect();
        registered.sort_unstable();
        let mut listed = CORE_OPTIONS.to_vec();
        listed.sort_unstable();
        assert_eq!(listed, registered);
    }

    #[test]
    fn env_values_parse_as_json_or_string() {
        assert_eq!(parse_value("true"), Ok(Value::Bool(true)));
        assert_eq!(parse_value("single"), Ok(Value::String("single".into())));
        assert_eq!(parse_value(r#"{"highlight_cache":64}"#).unwrap()["highlight_cache"], 64);
        assert!(parse_value("{broken").is_err());
    }
}
