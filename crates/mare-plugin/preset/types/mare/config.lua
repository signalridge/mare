---@meta _
-- LuaLS definitions: init.lua configuration: setup, options, built-ins, commands, packages, tools, models (entry: types/mare.lua)

-- ---------------------------------------------------------------------------
-- configuration (init.lua; SPEC §9)
-- ---------------------------------------------------------------------------

---@class mare.SetupOpts
---@field model? string "provider/id"
---@field effort? "off"|"minimal"|"low"|"medium"|"high"|"xhigh"|"max"
---@field theme? table<mare.StyleName, string|mare.Style>
---@field keys? table<string, string|false> key → action shorthand
---@field models? table<string, table> per-model overrides, e.g. ["openai/gpt-6.1-terra"] = { context_window = 921000 }
---@field notify? "always"|"unfocused"|"never"
---@field scroll_lines? integer
---@field editor? string external editor for Ctrl+G (default $VISUAL/$EDITOR)

--- Layers, lowest first: defaults < state.json < user init.lua < project .mare/init.lua
--- < env `MARE_<NAME>` < CLI `--set name=value`. Unknown names / wrong types only warn
--- (did-you-mean), they never fail; `/config` shows each value with its source and file:line.
---@param opts mare.SetupOpts
function mare.setup(opts) end
--- Override a plugin's default config (lazy.nvim merge: tables merge recursively, lists replace).
---@param name string
---@param overrides table
function mare.plugin(name, overrides) end
--- Hide a configuration path and all its descendants in `/config` diagnostics (for example,
--- `plugins.myplugin.private_value`). This does not encrypt the configuration or redact arbitrary
--- plugin output. Marks are retained during config reloads.
---@param path string
function mare.config_sensitive(path) end
---@return table<string, boolean>
function mare.config_sensitive_paths() end

---@class mare.OptionInfo
---@field type string
---@field default any
---@field desc string
---@field sensitive? boolean hide this entire option in configuration diagnostics
--- Registry of core options (name → type/default/description).
---@type table<string, mare.OptionInfo>
mare.options = {}
--- Core options, Neovim `vim.o` style: reads fall back to the default; writes are checked
--- and take effect immediately (an `option/changed` event is emitted).
---@type mare.SetupOpts
mare.o = {}

---@class mare.builtins
---@field profile? "minimal" only agent, llm, the current provider, tools, session, context, ui, statusline, commands, theme-default
mare.builtins = {}
--- Don't load these built-in plugins (a user plugin of the same name may replace them).
---@param names string[]
function mare.builtins.disable(names) end
---@param names string[]
function mare.builtins.enable(names) end

--- Subscribe to a kernel event from init.lua, e.g. `mare.on("model/changed", function(e) ... end)`.
--- Handlers are dropped and re-registered on `/reload config`.
---@param event string
---@param fn fun(payload: any): any
function mare.on(event, fn) end

mare.prompt = {}
--- Add (or replace) a system-prompt section.
---@param def mare.PromptSection
function mare.prompt.section(def) end
--- Remove a system-prompt section by name (global and agent-specific variants).
---@param name string
function mare.prompt.remove(name) end

mare.command = {}
--- `/short` runs `/target ...`.
---@param short string
---@param target string
function mare.command.alias(short, target) end
--- A package declaration (SPEC §3.3, lazy.nvim spec). `"owner/repo"`, `"owner/repo:subdir"` or a
--- table; with no version field the newest semver tag is used, else the default branch.
--- A package declared more than once is merged: the last write wins for single values and
--- `opts` (deep merge); `dependencies` and `only` are merged; any `enabled = false` disables it
--- (and the dependencies only it needs); a package only declared `optional = true` is dropped.
---@class mare.PackageSpec
---@field [1]? string "owner/repo", "owner/repo:subdir" or a git URL
---@field name? string the shown name next to [1] (lazy.nvim); the source itself when there is no [1]
---@field url? string clone URL (default https://github.com/<owner/repo>.git)
---@field only? string[] plugins of a monorepo to load
---@field subdir? string
---@field version? string semver range over the tags ("^1.2")
---@field tag? string
---@field branch? string
---@field commit? string an exact commit (upgrade leaves it)
---@field rev? string any revision; "=<commit>" is an exact pin
---@field pin? boolean upgrade leaves it alone
---@field opts? table<string, table>|fun(pkg: {name: string}, opts: table): table? per plugin: defaults under that plugin's options (deep-merged, the last declaration wins; mare.plugin wins over all); a function gets the opts so far and returns new ones (or changes them in place)
---@field opts_extend? string[] dotted paths in opts ("todo.sources") whose lists are appended across declarations instead of replaced
---@field config? true|fun(pkg: {name: string, dir: string, subdir?: string}, opts: table) runs after the package's plugins load (again after /reload); true = the default (opts already reach the plugins). Not run for a package that isn't installed or can't load
---@field init? fun(pkg: {name: string, dir: string, subdir?: string}) runs before the package's plugins load
---@field optional? boolean only counts when the package is declared elsewhere too
---@field submodules? boolean false: don't fetch git submodules
---@field enabled? boolean|fun(spec: mare.PackageSpec): boolean false: neither installed nor loaded (its lock entry stays)
---@field dependencies? (string|mare.PackageSpec)[] loaded first (declared too)
---@field dir? string a local directory (lazy.nvim `dir`): loaded from there, never installed
---@field import? string modules under the config dir's `lua/`: `lua/<import>.lua`, `lua/<import>/init.lua`, `lua/<import>/*.lua`, `lua/<import>/<dir>/init.lua`, each returning declarations; imported once, cycles and nesting deeper than 16 are refused; may carry `enabled`
---@param list (mare.PackageSpec|string)[]
function mare.packages(list) end

mare.tool = {}
---@class mare.CommandToolParam
---@field type? "string"|"integer"|"number"|"boolean"
---@field required? boolean
---@field default? any
---@field description? string
---@class mare.CommandTool
---@field name string
---@field description string
---@field command string[] argv template; "{param}" placeholders are filled from arguments
---@field params? table<string, mare.CommandToolParam>
---@field timeout_ms? number
--- Register a tool that runs a command template (SPEC §5.6).
---@param def mare.CommandTool
function mare.tool.command(def) end
--- Override the model-facing description of a tool.
---@param name string
---@param text string
function mare.tool.describe(name, text) end
mare.tools = {}
---@param names string[]
function mare.tools.disable(names) end

---@class mare.ModelDef
---@field provider string
---@field id string
---@field name? string
---@field context_window? integer measured input limit
---@field max_output? integer
---@field reasoning? boolean
---@field efforts? string[]
---@field cost? {input?: number, output?: number, cache_read?: number, cache_write?: number} USD per 1M tokens
---@field edit_tool? "apply_patch"|"replace"
--- Add a model or override fields of a built-in one.
---@param def mare.ModelDef
function mare.model(def) end

---@class mare.ProviderOpts
---@field base_url? string e.g. a proxy
--- "ENV_NAME", a literal key, or a key helper: a command whose stdout is the key (or JSON
--- {key|token, expires_at}); run one at a time, cached until `refresh_interval_ms` / `expires_at`,
--- and run again after a 401
---@field api_key? string|{cmd: string[], refresh_interval_ms?: integer}
--- Configure a provider (endpoint / credentials).
---@param name string
---@param opts mare.ProviderOpts
function mare.provider(name, opts) end

--- Where each effective config value came from: `{ [key] = {layer, file?, line?} }`.
---@return table<string, {layer: string, file?: string, line?: integer}>
function mare.config_sources() end
--- Config warnings (unknown names, wrong types) with file:line.
---@return string[]
function mare.config_warnings() end
--- Re-run init.lua and reload plugins whose options changed (`/reload config`).
---@return {changed: string[], reloaded: string[], warnings: string[]}
function mare.reload_config() end
--- Full reload (`/reload`): init.lua again, newly declared packages installed and their
