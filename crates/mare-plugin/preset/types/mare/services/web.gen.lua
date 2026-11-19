---@meta _
-- GENERATED from types/mare/services/contracts/web.lua (service `web`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.WebService
local M = {}

--- Fetch a URL using the currently selected fetch backend under active sandbox limits.
---@param url string
---@param opts? {timeout_ms?: integer, cancel?: (fun(): mare.Token|nil)}
---@return {content: string, content_type?: string, requested_url: string, status?: integer, truncated?: boolean, url?: string}
function M:fetch(url, opts) end

--- Registered web backends of `kind` sorted by id, each marked `selected` when active.
---@param kind "search"|"fetch"
---@return {data: {available: boolean, id: string, selected: boolean, unconfined: boolean}[], next_cursor?: string, reason?: string}
function M:list_providers(kind) end

--- Register a fetch backend owned by the caller; removed automatically on disposal.
---@param backend mare.WebFetchBackend
---@return fun() dispose releases this registration
function M:register_fetch(backend) end

--- Register a search backend owned by the caller; removed automatically on disposal.
---@param backend mare.WebSearchBackend
---@return fun() dispose releases this registration
function M:register_search(backend) end

--- Search the web using the currently selected search backend under active sandbox limits.
---@param queries string[]
---@param opts? {timeout_ms?: integer, cancel?: (fun(): mare.Token|nil)}
---@return {content?: string, sources: {published_at?: string, snippet?: string, summary?: string, title?: string, url: string}[], truncated?: boolean}
function M:search(queries, opts) end
