---@meta _
-- GENERATED from types/mare/services/contracts/ui.lua (service `ui`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.UiService
local M = {}

--- Active fenced-code presenter registrations, sorted by language.
---@return {data: {language: string, preview: boolean, requires_artifact_images: boolean, timeout_ms: integer}[], next_cursor?: string}
function M:list_markdown_presenters() end

--- Cancel outstanding presenter work for a Markdown document and fall back to source.
---@param id string
---@return table
function M:markdown_cancel(id) end

--- Render fenced blocks in a caller-scoped Markdown document asynchronously via registered presenters.
---@param id string
---@param source string
---@param opts? {base_node?: mare.Node, replay?: boolean, viewport?: {height?: integer, supports_artifact_images?: boolean, supports_images?: boolean, width?: integer}, on_update?: fun(node: mare.Node, revision: integer, snapshot: mare.MarkdownSnapshot)}
---@return mare.MarkdownSnapshot
function M:markdown_document(id, source, opts) end

--- Remove a caller-owned Markdown document and cancel its pending work.
---@param id string
---@return table
function M:markdown_forget(id) end

--- Latest rendered snapshot for a caller-owned Markdown document.
---@param id string
---@return mare.MarkdownSnapshot
function M:markdown_snapshot(id) end

--- Register a display-only custom entry renderer owned by the caller.
---@param kind string
---@param opts? {compact?: (fun(entry: table, opts?: { expanded?: boolean }): mare.Node), expanded?: (fun(entry: table, opts?: { expanded?: boolean }): mare.Node), render?: (fun(entry: table, opts?: { expanded?: boolean }): mare.Node)}
---@return fun() dispose releases this registration
function M:register_entry_renderer(kind, opts) end

--- Register a Markdown transformer for selected message surfaces, owned by the caller.
---@param opts? {message_types?: ("user"|"assistant"|"assistant-thinking"|"custom"|"summary"|"changelog")[], transform?: (fun(text: string, ctx?: mare.MarkdownTransformContext): string|{ text: string })}
---@return fun() dispose releases this registration
function M:register_markdown_transform(opts) end

--- Run registered Markdown transformers for a message surface.
---@param text string
---@param opts? {available_width?: integer, is_streaming?: boolean, message_id?: string, message_type?: "user"|"assistant"|"assistant-thinking"|"custom"|"summary"|"changelog", timestamp?: integer}
---@return {text: string}
function M:transform_markdown(text, opts) end
