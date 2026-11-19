---@meta _
-- GENERATED from types/mare/services/contracts/pkg.lua (service `pkg`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.PkgService
local M = {}

--- Install missing declared git packages (`sync`); raises `pkg.failed` on error.
---@param name? string
---@param opts? {reload?: boolean}
---@return {log: string[], reload?: {added: string[], notices: string[], reloaded: string[], removed: string[], replaced: string[]}}
function M:install(name, opts) end

--- Declared/installed packages, parsed `mare-pkg.toml` manifests, and resource directories.
---@param kind? "skills"|"extensions"|"prompts"|"themes"|"types"
---@return {dirs: {dir: string, name: string}[], packages: {branch?: string, commit?: string, constraint?: string, dir: string, dirty: boolean, disabled: boolean, display: string, installed: boolean, local: boolean, locked?: string, manifest?: {category?: string, conflicts: string[], dependencies: string[], description?: string, extensions: string[], extras: string[], name?: string, prompts: string[], requires?: string, skills: string[], themes: string[], version?: string}, name: string, problem?: string, url: string}[]}
function M:list(kind) end

--- Remove disabled or undeclared package checkouts (`clean`); raises `pkg.failed` on error.
---@param name? string
---@param opts? {reload?: boolean}
---@return {log: string[], reload?: {added: string[], notices: string[], reloaded: string[], removed: string[], replaced: string[]}}
function M:remove(name, opts) end

--- Update declared git packages to their newest allowed revision (`upgrade`); raises `pkg.failed` on error.
---@param name? string
---@param opts? {reload?: boolean}
---@return {log: string[], reload?: {added: string[], notices: string[], reloaded: string[], removed: string[], replaced: string[]}}
function M:update(name, opts) end
