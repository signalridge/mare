---@meta _
-- GENERATED from types/mare/services/contracts/locale.lua (service `locale`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.LocaleService
local M = {}

--- Add a language owned by the caller; `code` is a tag such as "ko" and its texts come from `mare.i18n.register`. `label` is the language's own name. `fallback` is an installed language, asked for the texts this one lacks. A code already installed, a fallback that is not installed and a fallback cycle fail without changing anything. A `locale` option waiting for this language takes effect at once.
---@param opts {code: string, fallback: string, label: string}
---@return fun() dispose releases this registration
function M:add_language(opts) end

--- The active language `locale`, the `locale` option as `preference`, and where the language comes from: the option, the system's locale variables, or neither ("default", English).
---@return {locale: string, preference: string, source: "option"|"system"|"default"}
function M:get() end

--- Installed languages: English, then in the order they were added. `label` is the language's own name, `fallback` the language that fills its missing translations.
---@return {data: {code: string, fallback?: string, label: string, origin: string}[]}
function M:list() end

--- Switch to an installed language, or to "auto" for the system language. save defaults to false (process only); a saved choice is used on the next start unless init.lua sets `locale`.
---@param locale string
---@param opts? {save?: boolean}
---@return {locale: string, preference: string, source: "option"|"system"|"default"}
function M:select(locale, opts) end
