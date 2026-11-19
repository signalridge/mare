---@meta _
-- Package manager, upgrade news, and optional extras service (entry: types/mare.lua)

---@class mare.PkgService
local PkgService = {}
--- Show NEWS.md sections for mare / enabled extras whose version changed since last seen.
---@return string[] titles shown
function PkgService:news() end
--- Offer the optional extras, install selected packages, and return the outcome; nil when the offer
--- is not due (answered already, or an extras.json shows extras were chosen: recorded as chosen).
---@async
---@return {result: "chosen"|"skipped"|"unavailable", enabled: string[], refused: {name: string, reason: string}[], failed: string[], synced: boolean}|nil
function PkgService:choose_extras() end
