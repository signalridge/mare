---@meta _
-- LuaLS definitions: init.lua configuration: setup, options, built-ins, commands, packages, tools, models (entry: types/mare.lua)

-- ---------------------------------------------------------------------------
-- configuration (init.lua; SPEC §9)
-- ---------------------------------------------------------------------------

---@class mare.SetupOpts
---@field model? string "provider/id"
---@field agents? mare.AgentLimits root-shared subagent admission limits
---@field flavor? string Theme name, or auto (default) to select flavor_dark/flavor_light by terminal background
---@field flavor_dark? string Auto dark/unknown-background theme name (default dark); unknown names use the normal dark fallback
---@field flavor_light? string Auto light-background theme name (default light)
---@field theme? table<mare.StyleName, string|mare.Style>
---@field keys? table<string, string|false> key → action shorthand
---@field models? table<string, table> per-model overrides, e.g. ["openai/gpt-6.1-terra"] = { context_window = 921000 }
---@field lua_memory_mb? integer Lua VM memory limit in MiB (default 512; 0 disables the limit)
---@field notify? "always"|"unfocused"|"never" deprecated: unused, will be removed (use plugins.notify)
---@field scroll_lines? integer deprecated: unused, will be removed
---@field editor? string external editor for Ctrl+G (default $VISUAL/$EDITOR)

---@class mare.AgentLimits
---@field max_active? integer maximum live descendant threads, including startup and shutdown (default 16; zero disables delegation)
---@field max_depth? integer maximum edges from the root (default 4; zero disables delegation)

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
--- Whether a dotted configuration path is sensitive (via `mare.config_sensitive`,
--- `mare.options[k].sensitive`, or sensitive key/segment names such as `api_key`, `headers`, `query`).
---@param path string
---@return boolean
function mare.config_is_sensitive(path) end
--- Redact sensitive values in a configuration value at `path` (shared by `/config` and RPC `options.get`).
---@param path string
---@param value any
---@param opts? {sensitive?: boolean}
---@return any redacted, boolean was_redacted
function mare.config_redact(path, value, opts) end

---@class mare.OptionInfo
---@field type string|string[]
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

--- Subscribe to a process-local channel (excludes frontend event taps).
---@param event string
---@param fn function
function mare.on_local(event, fn) end

---@class mare.prompt
mare.prompt = {}
--- Add (or replace) a system-prompt section.
---@param def mare.PromptSection
function mare.prompt.section(def) end
--- Remove a system-prompt section by name (global and agent-specific variants).
---@param name string
function mare.prompt.remove(name) end

---@class mare.command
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

---@class mare.tool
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
---@class mare.tools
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
---@field alias? string another name: `/model <alias>`; with plain `params` values it pins them
--- a provider with several routes (opencode-go): this model's route, above every other layer
---@field route? "responses"|"anthropic"|"chat"
--- Anthropic route: replay unsigned thinking within the current tool loop (overrides the route)
---@field replay_unsigned_thinking? boolean
--- this model's parameters: a definition (mare.ParamDef) adds or changes one, a plain value is
--- its default (or, with `alias`, the value the alias pins)
---@field params? table<string, mare.ParamDef|string|boolean>
--- Add a model or override fields of a built-in one.
---@param def mare.ModelDef
function mare.model(def) end

--- One option of an enum parameter.
---@class mare.ParamOption
---@field value string
---@field name? string shown name
---@field tooltip? string
---@field cost? boolean increases cost (marked in /model)
--- per route: a field table (`["a.b"] = v`, `"$value"`, `false` removes, `{at_least = n}` raises,
--- `{value = v}` writes v as it is) or `function(req, ctx)` editing req.body / req.headers
---@field wire? table<"responses"|"anthropic"|"chat"|"google"|string, table|fun(req: {body: table, headers: table}, ctx: {model: mare.Model, route: string, param: string, value: any, params: table})>

--- A model parameter (Cursor's ModelParameterDefinition shape). Without `type` it only changes a
--- parameter another layer defines.
---@class mare.ParamDef
---@field type? "enum"|"bool"
---@field name? string
---@field tooltip? string
---@field default? string|boolean
---@field options? (string|mare.ParamOption)[] ordered: cycling and clamping follow it
---@field only? string[] the options this model offers, in its order
---@field aliases? table<string, string> a value read as another (DeepSeek: xhigh = max)
---@field cycleable? boolean a key can cycle it (`commands.param_cycle_keys`; effort: Alt+, / Alt+.)
---@field statusline? boolean
---@field visible? boolean
---@field on_unsupported? "clamp"|"error"|"as_is"
--- the parameter's mapping per route, for values whose option has none (`"$value"` passes the
--- value through; a bool parameter's is keyed by true / false)
---@field wire? table<"responses"|"anthropic"|"chat"|"google"|string, table|function>

---@class mare.ParamRule
---@field match? string provider/id glob ("opencode-go/glm-*"; without "/" the model id)
---@field provider? string
---@field family? string
--- a route some plugin provides: a registered wire's `describe.route`, a provider's route, or one
--- a plugin's own rules map (a third-party wire's route included); another one never matches and
--- `/doctor` names it
---@field route? "responses"|"anthropic"|"chat"|"google"|string
---@field define? table<string, mare.ParamDef>
---@field remove? string[]|table<string, string[]> whole parameters, or options of one
---@field on_unsupported? "clamp"|"error"|"as_is" default clamp (nearest option, lower on a tie)
--- Model parameters and their wire mappings (SPEC §3.3.2 模型参数). Layers, low → high:
--- built-in < provider < model < user (init.lua; provider < route < family/glob < one model;
--- state.json's remembered values below init.lua's) < trusted project (.mare/init.lua) < agent
--- < session (/model, /effort, keys) < request. Function mappings run with the trust of
--- provider/request hooks; from project scope they can't write authorization / x-api-key.
---@param rule mare.ParamRule
function mare.params(rule) end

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

--- The currently executing config layer and its root file. An unrelated coroutine or
--- ordinary plugin/runtime call returns {layer="runtime"}, even while init.lua yields.
--- Host-owned, detached metadata; changing this table cannot change config provenance.
---@return {layer: "user"|"project"|"runtime", file?: string}
function mare.config_origin() end

---@class mare.OptionSource
---@field layer string
---@field where? string

---@class mare.OptionDescriptor
---@field effective any redacted effective value (`nil` when unset)
---@field default? any redacted default value, when registered
---@field source? mare.OptionSource
---@field description? string
---@field type? string
---@field deprecated? boolean
---@field sensitive boolean
---@field redacted boolean

--- Where each effective config value came from: `{ [key] = {layer, where?} }`.
---@return table<string, mare.OptionSource>
function mare.config_sources() end
--- Describe configuration options and dotted paths with redacted effective/default values and provenance.
---@param keys? string[]
---@param opts? {overrides?: table<string, any>}
---@return table<string, mare.OptionDescriptor>
function mare.config_describe(keys, opts) end
--- Config warnings (unknown names, wrong types) with file:line.
---@return string[]
function mare.config_warnings() end
--- Re-run init.lua and reload plugins whose options changed (`/reload config`).
---@return {changed: string[], reloaded: string[], failures: string[], warnings: string[]}
function mare.reload_config() end
--- Full reload (`/reload`): init.lua again, newly declared packages installed and their
