---@meta _
--- Translations of the interface text. The English source text is the key: a text without a
--- translation shows as written. Never translate text that also reaches the model.
---@class mare.i18n
mare.i18n = {}

---@alias mare.i18n.Vars table<string, string|number|boolean>
--- English source text -> translation. A translation keeps `{placeholders}`, `/commands`, key hints
--- and option names as they are.
---@alias mare.i18n.Dict table<string, string>

---@class (exact) mare.i18n.Handle
---@field remove fun(self: mare.i18n.Handle) remove the dictionary; the ones it covered show again

--- Add translations for the namespace `ns` (a plugin uses its own name; the text drawn by the core
--- is `core`) in the locale `code`, a tag such as "zh-CN". "en" is refused: English is the source
--- text. `dict` may be a function returning the table: it runs now when `code` is active, otherwise
--- when `code` first becomes active. The dictionary belongs to the calling plugin and goes away with
--- it; `handle:remove()` removes it earlier. Several dictionaries of one namespace and locale
--- stack, and the newest wins key by key.
---@param ns string
---@param code string
---@param dict mare.i18n.Dict|fun(): mare.i18n.Dict
---@return mare.i18n.Handle
function mare.i18n.register(ns, code, dict) end

--- `text` (the English source) in the active locale, else in its fallbacks, else as written; then
--- each `{name}` in `vars` is filled in and other braces stay as they are.
---@param ns string
---@param text string
---@param vars? mare.i18n.Vars
---@return string
function mare.i18n.t(ns, text, vars) end

--- `mare.i18n.t` with the namespace fixed: `local T = mare.i18n.bind("hello")`, then `T"done"` or
--- `T("Greeted {name}", { name = who })`.
---@param ns string
---@return fun(text: string, vars?: mare.i18n.Vars): string
function mare.i18n.bind(ns) end

--- The active locale; "en" when no other is.
---@return string
function mare.i18n.locale() end

--- Make a locale active: `chain` is its code, then its fallbacks (English comes last by itself; an
--- empty list is English). Loads the dictionaries waiting for those codes. The plugin that picks the
--- language calls this (built in: `locale-default`, from the `locale` option).
---@param chain string[]
function mare.i18n.use(chain) end
