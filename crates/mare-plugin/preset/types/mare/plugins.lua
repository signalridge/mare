---@meta _
-- mare.plugins: what any plugin can ask about the plugins (SPEC §3.5.1). The host keeps these
-- facts (failures, the blocking rule, explicit disables); the built-ins use this API like any
-- other plugin. Computed when called, so it always matches the running plugins; only failures()
-- answers from a snapshot while a full /reload runs.

--- One plugin's state.
---@class mare.PluginStatus
---@field name string
---@field defined boolean a definition with this name is registered (false: unknown, turned off, or its file could not be read)
---@field active boolean it is running (applied)
---@field disabled boolean turned off by the current config explicitly (`enabled = false`) and not running; one left out by `plugins.preset` is `defined = false`
---@field origin? "builtin"|"package"|"user"|"project" where the registered definition comes from
---@field overrides? "builtin"|"package"|"user"|"project" the origin of the same-name definition it replaced (`override = true`)
---@field provide string[] the services its definition declares
---@field tags string[] its definition's `tags` (also for a definition turned off by the config)
---@field wires string[] its definition's `wires` (also for a definition turned off by the config)
---@field providers string[] its definition's `providers` (also for a definition turned off by the config)
---@field sources mare.PluginSource[] every definition read under this name, lowest source first (SPEC §3.5.1 name slots): the replaced, the refused and the turned-off ones included
---@field problems mare.PluginProblem[] active declaration warnings attached to this plugin
---@field failure? mare.PluginFailure its latest startup or reload failure, until a full /reload succeeds

--- A non-fatal declaration warning attached to a plugin, keyed by `(plugin, reporter, key)`.
---@class mare.PluginProblem
---@field plugin string the target plugin name
---@field reporter string the plugin (or `"host"`) that reported the problem
---@field key string stable per-problem key under that reporter
---@field kind "declaration"
---@field message string

--- One definition read under a plugin name.
---@class mare.PluginSource
---@field origin "builtin"|"package"|"user"|"project"
---@field path? string its file or directory (none for a built-in compiled into mare)
---@field tags string[]
---@field wires string[]
---@field providers string[]
---@field provide string[]
---@field override boolean it declares `override = true`

--- A plugin or config file that failed at startup or in the latest full /reload (kept until a
--- full /reload succeeds).
---@class mare.PluginFailure
---@field plugin string the plugin's name, or the config file (`init.lua`, `.mare/init.lua`)
---@field kind "plugin"|"config"
---@field phase "definition"|"setup"|"start"|"override"|"config" `start`: a dependency is missing; `override`: refused for colliding without `override = true`
---@field summary string one line: what failed, where, and the error without its traceback
---@field error string the whole error, traceback included
---@field blocks boolean every request is refused until it is fixed (SPEC §3.3): the plugin is responsible for an essential service (agent, llm, tools, permissions, session), declares `required = true`, or belongs to an enabled package; a config file always blocks

---@class mare.plugins
mare.plugins = {}

--- The state of plugin `name`; an unknown name gives `defined = false`.
---@param name string
---@return mare.PluginStatus
function mare.plugins.status(name) end

--- Every defined plugin, in definition order.
---@return mare.PluginStatus[]
function mare.plugins.list() end

--- What failed at startup or in the latest full /reload: plugins (also those whose definition
--- could not be read) and config files. During a full /reload, returns the failures as they were
--- when the reload started (a half-reloaded tree has no meaningful answer); live again when it
--- ends, before `reload/done`.
---@return mare.PluginFailure[]
function mare.plugins.failures() end

--- The plugins whose definition declares `value` in `field` ("tags", "wires", or "providers"):
--- the defined ones in definition order, then the ones turned off by the config (`enabled = false`,
--- `plugins.preset`). Read from the definitions, so a plugin that is off or failed still counts.
---@param field "tags"|"wires"|"providers"
---@param value string
---@return string[]
function mare.plugins.declaring(field, value) end

--- Record or replace a non-fatal declaration problem on `plugin` under `(plugin, reporter, key)`.
--- Automatically cleared when either the target plugin or the reporter reloads or unloads.
---@param plugin string
---@param key string
---@param message string
function mare.plugins.report_problem(plugin, key, message) end

--- Clear the declaration problem on `plugin` reported by the caller under `key`.
---@param plugin string
---@param key string
function mare.plugins.clear_problem(plugin, key) end
