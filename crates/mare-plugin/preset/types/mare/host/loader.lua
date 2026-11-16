---@meta _
-- LuaLS definitions for the `loader` host plugin and the row primitives it is given (SPEC 3.0
-- "host plugins use only typed, documented primitives"; CK-2 interface §4, §7). These tables are
-- not globals and not modules: the boot fragment (boot.lua) passes them to the host plugin as its
-- config. Doc: docs/en/extend/host-loader.md.

--- One row of the plugin tree, built by the kernel from the merged definitions and the config
--- (crates/mare-kernel/src/plugins/rows.rs). `origin`, `path` and `overrides` are kept on the
--- entry for `dump()`; cordis.loader itself reads `id`, `name`, `config`, `disabled`.
---@class mare.host.Row
---@field id string the plugin name (rows are keyed by it)
---@field name string the plugin name, which `component(name)` resolves
---@field config? table the plugin's options from the current config
---@field disabled? true turned off: `plugins.<name>.enabled = false` or a builtins profile
---@field origin? "builtin"|"package"|"user"|"project" where the definition comes from
---@field path? string the definition's file
---@field overrides? "builtin"|"package"|"user"|"project" the origin of the same-name definition it replaced
---@field fingerprint? string what a full reload compares to tell whether the definition changed
---@field startup? "eager"|"deferred" when it starts: `deferred` rows wait for `loader:start_deferred()` (CK-2 §13)
---@field needed_by? string eager although it asked for `deferred`: this eager plugin requires a service it provides
---@field startup_forced? "required"|"package" eager although it asked for `deferred`: required or from a package

--- A definition refused by the static provide check (it declares a service another definition
--- already provides). Never a row: it is listed by `dump()` after the rows and never runs.
---@class mare.host.RefusedDefinition
---@field id string
---@field origin? "builtin"|"package"|"user"|"project"
---@field path? string
---@field refused string why, naming the definition that keeps the service and its file

--- The row primitives the boot fragment hands to the loader host plugin.
---@class mare.host.RowPrims
--- The rows for the current definitions and config, in load order; then one disabled row per
--- definition the config turned off. Computed when called.
---@field rows fun(): mare.host.Row[]
--- The definitions refused by the static provide check. Computed when called.
---@field refused fun(): mare.host.RefusedDefinition[]
--- Add one entry to the startup profile (`/profile`, `--startuptime`): the loader records
--- `plugin <name> (<origin>)` with the CPU time of each apply, as the old path does.
---@field profile_record? fun(label: string, ms: number)

--- The loader host plugin's config (`root:use(require("mare_kernel.plugins.loader"), config)`).
---@class mare.host.LoaderConfig
--- The cordis component for a plugin name (its lua/ dir registered first). The only way the tree
--- gets a component; an unknown name raises `module '<name>' not found:`, which fails that row only.
---@field component fun(name: string): table
---@field prims? mare.host.RowPrims `refused` (for `dump()`) and `profile_record` are read

--- One item of `dump()`: a row with its fiber's state, or a refused definition.
---@class mare.host.DumpItem
---@field id string
---@field origin? string
---@field path? string
---@field overrides? string
---@field disabled boolean
---@field refused? string set for a refused definition (then `disabled` is true and there is no state)
---@field startup? string `eager`, `deferred`, `eager (needed by <plugin>)` or `eager (required|package)`
---@field state? "PENDING"|"LOADING"|"ACTIVE"|"FAILED"|"DISPOSED"|"NONE"|"DEFERRED" the fiber's state; `NONE`: its component could not be imported; absent when disabled
---@field missing? string[] for a PENDING plugin: the injected services with no provider yet
---@field provides? string[] the services the fiber provides
---@field effects? integer how many effects (cleanups) the fiber holds

--- The `loader` service: a cordis-lua `Loader` (cordis.loader) that the kernel drives.
---@class mare.host.Loader
local Loader = {}

--- The whole tree follows `rows`: new rows start, removed and disabled rows are disposed (their
--- cleanups awaited), a row whose config changed updates its fiber with the new config, the other
--- fibers are left alone; a fiber that had failed before the call is updated once with its config.
--- Startup and `/reload config`.
---@param rows mare.host.Row[]
---@return table future a cordis Future: `:await()` it
function Loader:apply_rows(rows) end

--- `/reload plugin <name>`: the running plugin's definition is replaced by `component` (its fibers
--- restart on it); if the new definition fails to apply, the old one is put back and the error is
--- raised by the future.
---@param name string
---@param component table
---@return table future a cordis Future: `:await()` it
function Loader:replace(name, component) end

--- The state of every row, then the refused definitions (`mare plugins --dump`, `/plugins`).
--- Reads each fiber's `_store` for `missing`, as cordis-lua's api-core.md "Diagnostics" documents.
---@return mare.host.DumpItem[]
function Loader:dump() end

--- Start the rows held back at startup (`startup = "deferred"`). The host calls it once it is
--- ready: after the TUI's `ui/ready`, after `app/ready` in `-p`, at once under RPC/ACP. Later
--- calls do nothing.
---@return table future a cordis Future: `:await()` it
function Loader:start_deferred() end

--- Settles once `start_deferred()` has run. A lookup of a service a deferred row provides waits on
--- it instead of failing (the kernel does not wait on it when no row is deferred).
---@return table future a cordis Future: `:await()` it
function Loader:deferred() end
