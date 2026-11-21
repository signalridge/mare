---@meta _
-- GENERATED from types/mare/services/contracts/compact.lua (service `compact`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.CompactService
local M = {}

--- Measure a prepared request and compact its uniquely mapped session history when needed. The budget uses the protocol-independent request and the output cap from its resolved parameter mappings; later `provider/request` changes to the output cap are not included.
---@param request mare.LlmRequest
---@param history table<string, any>[]
---@return {compacted: boolean, messages: table<string, any>[]}
function M:prepare_request(request, history) end

--- Compact the session's context now (`reason`: manual by default); `instructions` adds a focus to the summary. Returns `{status, tokens_before, tokens_after}` (or `{status = "summarized", tokens_before = 0, tokens_after = 0, summary, dropped}` with `summarize_only`). A failure raises `compact.not_compacted`.
---@param instructions? string
---@param opts? {messages?: table<string, any>[], reason?: "manual", summarize_only?: boolean, cancel?: (fun(): mare.Token|nil)}
---@return {dropped?: integer, status: "compacted"|"nothing_to_compact"|"unchanged"|"summarized", summary?: string, tokens_after: integer, tokens_before: integer}
function M:run(instructions, opts) end
