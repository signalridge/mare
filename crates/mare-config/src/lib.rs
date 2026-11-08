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
      t[parts[i]] = t[parts[i]] or {}
      t = t[parts[i]]
    end
    last = parts[#parts]
    t[last] = function(...) return fn(C, ...) end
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

--- Core options: name -> { type, default, desc }. Plugins' options live in their `config` (opts).
mare.options = mare.options or {
  model = { type = "string", desc = "model as provider/id" },
  effort = { type = "string", default = "medium", desc = "reasoning effort: off|minimal|low|medium|high|xhigh" },
  theme = { type = "table", desc = "named style overrides { MareX = spec }" },
  notify = { type = "string", default = "unfocused", desc = "terminal notifications: always|unfocused|never" },
  scroll_lines = { type = "number", default = 3, desc = "lines per scroll step in the transcript" },
  editor = { type = "string", desc = "editor for Ctrl+G (default $VISUAL / $EDITOR)" },
  keys = { type = "table", desc = "key -> action shorthand" },
  perf = { type = "table", desc = "cache sizes { highlight_cache }" },
  models = { type = "table", desc = "per-model overrides" },
  providers = { type = "table", desc = "provider overrides { base_url, api_key }" },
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
  resize_replay = { type = "string", desc = "after a width change: \"visible\" (default: clear only the screen and replay the recent part; earlier history keeps its old wrapping) | \"full\" (CSI 3J: clear the terminal's whole scrollback, including other programs', and replay up to the per-terminal row cap)" },
  char_widths = { type = "table", desc = "display width overrides { { from = 0x2600, to = 0x26FF, width = 2 }, { char = \"⚡\", width = 1 }, … }" },
  prompt = { type = "string", default = "❯", desc = "input prompt symbol" },
  permission = { type = "string", desc = "permission preset: read-only|auto|full-access (default: the permissions plugin's `preset`)" },
  update_check = { type = "boolean", default = true, desc = "check GitHub releases for a newer mare (at most daily, interactive sessions; nothing else is sent)" },
  news = { type = "boolean", default = true, desc = "after mare or an enabled extra is upgraded, show its NEWS.md once in the scrollback" },
  public_events = { type = "table", desc = "extra event names (or prefix*) added to the public headless/RPC event stream" },
}
-- structural keys written by config functions (not user-facing options)
local STRUCT = {
  plugins = true, packages = true, tool_commands = true, tools_disabled = true, tools_enabled = true,
  builtins = true, tool_descriptions = true, prompt_sections = true, prompt_removed = true,
  command_aliases = true,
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
  local at = where()
  for k, v in pairs(t) do
    check_option(k, v)
    record(k, nil, at)
  end
  merge(C, t)
end

--- mare.plugin(name, opts): deep-merge over the plugin's default opts
function mare.plugin(name, t)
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

--- mare.packages { "owner/repo", { "owner/repo", only, version|tag|branch|commit, opts, config,
---   enabled, dependencies }, "owner/repo:subdir", { dir = "~/code/x" }, { import = "packages" } }
--- (SPEC §3.3, lazy.nvim spec): normalized here; versions, installing and the lock are Rust's.
--- A package declared twice is merged (lazy.nvim): `opts` deep-merge, other fields: last wins.
--- `opts = { <plugin> = {...} }` are defaults under that plugin's options (mare.plugin wins).
local function merge_under(dst, src)
  for k, v in pairs(src) do
    if dst[k] == nil then
      dst[k] = v
    elseif type(v) == "table" and not is_list(v) and type(dst[k]) == "table" and not is_list(dst[k]) then
      merge_under(dst[k], v)
    end
  end
end
local function find_pkg(name)
  for _, e in ipairs(C.packages or {}) do
    if e.name == name then return e end
  end
end
function mare.packages(list)
  C.packages = C.packages or {}
  for _, p in ipairs(list) do
    if type(p) == "string" then p = { p } end
    if type(p) ~= "table" then
      warn("mare.packages: each entry is a \"owner/repo\" string or a table")
    elseif p.import then
      -- lazy.nvim `import`: every lua/<import>/*.lua returns a list of declarations
      local dir = mare.paths.config .. "/lua/" .. tostring(p.import):gsub("%.", "/")
      local files = {}
      for _, f in ipairs(mare.fs.list(dir) or {}) do
        local n = type(f) == "table" and f.name or f
        if type(n) == "string" and n:match("%.lua$") then files[#files + 1] = n end
      end
      table.sort(files)
      for _, n in ipairs(files) do
        local chunk, err = loadfile(dir .. "/" .. n)
        local ok, decl = false, err
        if chunk then ok, decl = pcall(chunk) end
        if ok and type(decl) == "table" then
          mare.packages(decl)
        else
          warn(("mare.packages import %s/%s: %s"):format(p.import, n, tostring(decl)))
        end
      end
    else
      local e = {}
      for k, v in pairs(p) do
        if type(k) == "string" then e[k] = v end
      end
      local name = p[1] or p.name
      if not name and p.dir then name = tostring(p.dir):match("([^/]+)/*$") end
      -- "owner/repo:subdir" (Yazi); URLs and git@host:… keep their colons
      if type(name) == "string" and not e.subdir and not name:find("://") and not name:find("^git@") then
        local repo, sub = name:match("^([^:]+):(.+)$")
        if repo then name, e.subdir = repo, sub end
      end
      e.name = name
      -- enabled may be a function (per machine / environment), decided now
      if type(e.enabled) == "function" then
        local ok, v = pcall(e.enabled, e)
        e.enabled = ok and v ~= false and v ~= nil
      end
      -- dependencies: names (declared too when they aren't), loaded first
      local deps = {}
      for _, d in ipairs(e.dependencies or {}) do
        local dn = type(d) == "string" and d or (type(d) == "table" and (d[1] or d.name)) or nil
        if dn then
          deps[#deps + 1] = (dn:match("^([^:]+):") and not dn:find("://")) and dn:match("^([^:]+)") or dn
          if not find_pkg(deps[#deps]) then mare.packages({ d }) end
        end
      end
      e.dependencies = #deps > 0 and deps or nil
      if type(e.opts) == "table" then
        C.plugins = C.plugins or {}
        for plugin, o in pairs(e.opts) do
          if type(o) == "table" then
            C.plugins[plugin] = C.plugins[plugin] or {}
            merge_under(C.plugins[plugin], o)
          end
        end
      end
      local prev = name and find_pkg(name)
      if prev then
        if type(prev.opts) == "table" and type(e.opts) == "table" then merge(prev.opts, e.opts); e.opts = nil end
        for k, v in pairs(e) do prev[k] = v end
      elseif name then
        table.insert(C.packages, e)
      else
        warn("mare.packages: an entry without a name or dir")
      end
    end
  end
end

--- mare.o.<name>: read (value, falling back to the default) / write (takes effect immediately)
mare.o = setmetatable({}, {
  __index = function(_, name)
    if C[name] ~= nil then return C[name] end
    local o = mare.options[name]
    return o and o.default or nil
  end,
  __newindex = function(_, name, value)
    check_option(name, value)
    C[name] = value
    record(name, mare._layer_runtime or nil, where())
    if mare._option_changed then mare._option_changed(name, value) end
  end,
})

--- mare.builtins.disable { ... } / enable { ... } / mare.builtins.profile = "minimal"
local builtins_api = {
  disable = function(names)
    C.builtins = C.builtins or {}
    C.builtins.disabled = C.builtins.disabled or {}
    for _, n in ipairs(names) do table.insert(C.builtins.disabled, n) end
  end,
  enable = function(names)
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
  if mare._on_now then return mare._on_now(event, fn) end
  table.insert(mare._pending_on, { event, fn })
end

-- Feature-specific config functions (mare.tool.command, mare.model, …) are not defined
-- here: plugins declare them in their `config_api` field and the core installs them
-- (see install_plugin_config_api), so the kernel stays free of feature knowledge.
"#;

/// Core option names (keep in sync with the registry in `CONFIG_API`), used for the
/// `MARE_<NAME>` environment layer.
pub const CORE_OPTIONS: &[&str] = &["model", "effort", "notify", "scroll_lines", "editor"];

/// Environment layer: `MARE_<OPTION>` for core options (value parsed as JSON, else string).
pub fn env_overrides() -> Vec<(String, Value)> {
    CORE_OPTIONS
        .iter()
        .filter_map(|name| {
            let v = std::env::var(format!("MARE_{}", name.to_uppercase())).ok()?;
            let value = serde_json::from_str(&v).unwrap_or(Value::String(v));
            Some((name.to_string(), value))
        })
        .collect()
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

pub fn read_state() -> Option<Value> {
    std::fs::read_to_string(state_file()).ok().and_then(|s| serde_json::from_str(&s).ok())
}

/// Parse `key=value` CLI overrides; value is parsed as JSON when possible, else a string.
pub fn parse_override(s: &str) -> Option<(String, Value)> {
    let (k, v) = s.split_once('=')?;
    let value = serde_json::from_str(v).unwrap_or_else(|_| Value::String(v.to_string()));
    Some((k.trim().to_string(), value))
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
