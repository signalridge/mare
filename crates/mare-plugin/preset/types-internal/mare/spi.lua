---@meta _
-- Provider plumbing (contract methods with expose = "spi"): built-in providers call these on
-- each other. Not shipped with the public type package (types/): it is not API and may change.

---@class mare.LlmSpi : mare.LlmService
local LlmSpi = {}
--- Snapshot the observable model/effort state around recoverable session-resume setters; called
--- by the session plugin after publication. Must not mutate state while taking a snapshot.
---@return table
function LlmSpi:restore_snapshot() end
--- `set_model` without the public result and with history restoration flags.
---@async
---@param ref string
---@param opts? {save?: boolean, scope?: "session"|"global", restoring?: boolean, checked?: boolean}
---@return mare.Model
function LlmSpi:select_model(ref, opts) end
--- `set_effort` with the history restoration flag `checked`.
---@param effort string
---@param opts? {save?: boolean, persistence?: "session"|"global", scope?: string, also_global?: boolean, checked?: boolean}
function LlmSpi:select_effort(effort, opts) end
