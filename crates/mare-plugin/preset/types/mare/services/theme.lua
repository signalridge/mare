---@meta _
-- Replaceable theme service. All returned data is copied and JSON-safe.
---@class mare.ThemeVariant
---@field syntax? string Valid tmTheme XML document, loaded with mare.fs.read if file-backed
---@field base? "dark"|"light"
---@field palette? table<string,string> #rrggbb values, known semantic palette keys only
---@field styles? table<string,mare.Style> Named styles; fg/bg must be #rrggbb
---@class mare.ThemeDefinition : mare.ThemeVariant
---@field name string Nonempty printable text, max 128 bytes; auto/dark/light are reserved
---@field icons? table<string,string> Printable glyph replacements, restored on theme changes
---@field label? string
---@field variants? {dark: mare.ThemeVariant, light: mare.ThemeVariant} Paired theme; both required
---@class mare.ThemeSnapshot
---@field preference string Confirmed flavor (auto or registered name); preview never changes it
---@field active string Resolved theme name
---@field appearance "dark"|"light"
---@field dark string auto mode's dark choice
---@field light string auto mode's light choice
---@field preview? string Temporary choice
---@field revision integer Monotonic within this provider lifecycle
---@field icons table<string,string> Active glyph replacements
---@field styles table<string,mare.Style> Effective named styles
---@field syntax? string Effective tmTheme XML for RPC/headless frontends
---@field component mare.Node JSON-safe sample component, usable by Lua and RPC frontends
---@class mare.ThemeService
local Theme = {}
---@return {name:string,label:string,variants:string[],origin:string}[] Sorted installed and registered themes
function Theme:list() end
---@return mare.ThemeSnapshot
function Theme:get() end
--- Builtin, dynamic, inactive and override-only tokens.
---@return {name:string,style:mare.Style}[]
function Theme:inspect() end
--- Caller-owned registration. Duplicate/invalid definitions throw without changing state.
--- Disposer removes only this registration; disposing the selected theme restores auto.
---@param definition mare.ThemeDefinition
---@return fun() dispose
function Theme:register(definition) end
---@param name string Must be owned by caller
---@return boolean
function Theme:unregister(name) end
--- Validate first, save atomically before publishing when requested; save errors preserve selection.
---@param name string
---@param opts? {save?:boolean} Default false: process-only. init.lua still wins on next startup.
---@return mare.ThemeSnapshot
function Theme:select(name, opts) end
--- Preview affects rendering only, never option provenance or durable preference.
---@param name string
---@return mare.ThemeSnapshot
function Theme:preview(name) end
---@return mare.ThemeSnapshot
function Theme:cancel_preview() end
--- Owned override layer; later layers win, config.theme and explicit ui.style win over layers.
---@param id string
---@param styles table<string,mare.Style>
---@return fun() dispose Old disposer cannot remove a replacement layer
function Theme:override(id, styles) end
---@param id string Owned layer
---@return boolean
function Theme:reset(id) end
