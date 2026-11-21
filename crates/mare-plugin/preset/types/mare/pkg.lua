---@meta _
-- LuaLS definitions: the package manager (entry: types/mare.lua)

---@class mare.PkgManifest
---@field name? string
---@field description? string
---@field requires? string
---@field version? string
---@field dependencies? string[]
---@field skills? string[]
---@field extensions? string[]
---@field prompts? string[]
---@field themes? string[]
---@field category? string
---@field conflicts? string[]
---@field extras? string[]

--- Package manager for `/pkg` (SPEC §3.3); the same operations as `mare pkg …`.
---@class mare.pkg
mare.pkg = {}
---@async
---@param opts? {cancel?: mare.Token, manifest?: boolean}
---@return {name: string, display: string, url: string, dir: string, local: boolean, installed: boolean, disabled: boolean, commit?: string, locked?: string, branch?: string, dirty: boolean, problem?: string, constraint?: string, manifest?: mare.PkgManifest}[] commit: what is checked out (HEAD); locked: the lock's
function mare.pkg.status(opts) end
---@async
---@param action "sync"|"upgrade"|"restore"|"clean"|"log"|"diff"
---@param name? string only this package (log / diff need it)
---@param opts? {on_line?: fun(line: string), cancel?: mare.Token} on_line: the log as it comes; cancel stops git
---@return {ok: boolean, log: string[], error?: string, cancelled?: boolean}
function mare.pkg.run(action, name, opts) end
--- Install missing declared packages (`sync`).
---@async
---@param name? string
---@param opts? {on_line?: fun(line: string), cancel?: mare.Token}
---@return {ok: boolean, log: string[], error?: string, cancelled?: boolean}
function mare.pkg.install(name, opts) end
--- Update declared packages to their newest allowed revision (`upgrade`).
---@async
---@param name? string
---@param opts? {on_line?: fun(line: string), cancel?: mare.Token}
---@return {ok: boolean, log: string[], error?: string, cancelled?: boolean}
function mare.pkg.update(name, opts) end
--- Remove disabled or undeclared package checkouts (`clean`).
---@async
---@param name? string
---@param opts? {on_line?: fun(line: string), cancel?: mare.Token}
---@return {ok: boolean, log: string[], error?: string, cancelled?: boolean}
function mare.pkg.uninstall(name, opts) end
--- Read `mare-pkg.toml` for an installed, enabled package.
---@async
---@param name string
---@return mare.PkgManifest?
function mare.pkg.manifest(name) end
--- The extras catalog with `enabled` / `recommended` for this project (LazyVim extras).
---@async
---@return {name: string, plugin: string, source: string, category: string, description: string, required: string[], optional: string[], conflicts: string[], extras: string[], needed_by: string[], enabled: boolean, managed: boolean, recommended: boolean, recommend_lua?: string, version?: string, news?: string}[]
function mare.pkg.extras() end
--- `mare doctor` checks: git and its version, the lock, plugin names defined twice.
---@async
---@return {name: string, ok: boolean, detail: string}[]
function mare.pkg.doctor() end
--- Files whose change means "/reload to apply" (init.lua, extras.json, a trusted .mare/init.lua).
---@return string[]
function mare.pkg.watched() end
---@async
---@param name string "category.name"
---@param on boolean
---@return true|nil ok
---@return string? err a conflict with an enabled extra
function mare.pkg.set_extra(name, on) end
---@async
---@return {ok: boolean, log: string[], error?: string}
function mare.pkg.fetch_catalog() end
---@return string text mare's NEWS.md
function mare.pkg.mare_news() end
--- The installed packages' `skills/`, `extensions/`, `prompts/`, `themes/` or `types/`
--- directories (or custom paths declared in `mare-pkg.toml`, or package roots when `kind` is
--- omitted), in load order (SPEC §3.3 part two; context reads skills and prompts, theme-default
--- themes).
--- Empty under `--no-user-plugins` (`mare.no_user_plugins`): no package loads, nor its content.
---@param kind? "skills"|"extensions"|"prompts"|"themes"|"types"
---@return {name: string, dir: string}[]
function mare.pkg.dirs(kind) end
---@type string
mare.pkg.extras_repo = "signalridge/mare-plugins"
