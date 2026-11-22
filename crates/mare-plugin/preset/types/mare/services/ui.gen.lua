---@meta _
-- GENERATED from types/mare/services/contracts/ui.lua (service `ui`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.UiService
local M = {}

--- Dispatch a key sequence or named keymap action in the session runtime.
---@param context? string
---@param key? string
---@param action? string
---@return {action?: string, context?: string, declined: boolean, handled: boolean, masked: boolean, reason?: string}
function M:call_keymap(context, key, action) end

--- Cancel outstanding presenter work for a Markdown document and fall back to source.
---@param document_id string
---@return table
function M:cancel_markdown(document_id) end

--- Delete the topmost runtime keymap binding of a key sequence in a context.
---@param context string
---@param key string
---@return {context: string, key: string}
function M:delete_keymap(context, key) end

--- Remove a caller-owned Markdown document and cancel its pending work.
---@param document_id string
---@return table
function M:delete_markdown(document_id) end

--- Return the runtime keymap snapshot (contexts, actions, bindings, and essential conflicts).
---@param context? string
---@return {actions: {contexts?: string[], core?: boolean, desc?: string, essential?: boolean, keys?: string[], name: string}[], bindings: ({action: string|boolean, active: boolean, context: string, declines: boolean, desc?: string, key: string, key_label: string, rank: string, unbound: boolean, when: string[]})[], conflicts: {missing_essential: {action: string, context: string}[], unbound_essential: {action: string, context: string}[]}, contexts: {bindable: boolean, chain: string[], core: boolean, name: string, parents: string[]}[]}
function M:get_keymap(context) end

--- Latest rendered snapshot for a caller-owned Markdown document.
---@param document_id string
---@return mare.MarkdownSnapshot
function M:get_markdown(document_id) end

--- Evaluate the active `ui.select` preview callback for the highlighted item and tab.
---@param select_id string
---@param index integer
---@param tab? integer
---@return {preview?: string|mare.Node}
function M:get_select_preview(select_id, index, tab) end

--- Invalidate a rendered widget or status segment, or update viewport dimensions and trigger resize.
---@param component? string
---@param opts? {viewport?: {height?: integer, supports_artifact_images?: boolean, supports_images?: boolean, width?: integer}}
---@return table
function M:invalidate(component, opts) end

--- Active fenced-code presenter registrations, sorted by language.
---@return {data: {language: string, preview: boolean, requires_artifact_images: boolean, timeout_ms: integer}[]}
function M:list_markdown_presenters() end

--- Register a display-only custom entry renderer owned by the caller.
---@param kind string
---@param opts? {compact?: (fun(entry: table, opts?: { expanded?: boolean }): mare.Node), expanded?: (fun(entry: table, opts?: { expanded?: boolean }): mare.Node), render?: (fun(entry: table, opts?: { expanded?: boolean }): mare.Node)}
---@return fun() dispose releases this registration
function M:register_entry_renderer(kind, opts) end

--- Register a Markdown transformer for selected message surfaces, owned by the caller.
---@param opts? {message_types?: ("user"|"assistant"|"assistant-thinking"|"custom"|"summary"|"changelog")[], transform?: (fun(text: string, ctx?: mare.MarkdownTransformContext): string|{ text: string })}
---@return fun() dispose releases this registration
function M:register_markdown_transform(opts) end

--- Render fenced blocks in a caller-scoped Markdown document asynchronously via registered presenters.
---@param document_id string
---@param source string
---@param opts? {base_node?: mare.Node, replay?: boolean, viewport?: {height?: integer, supports_artifact_images?: boolean, supports_images?: boolean, width?: integer}, on_update?: fun(node: mare.Node, revision: integer, snapshot: mare.MarkdownSnapshot)}
---@return mare.MarkdownSnapshot
function M:render_markdown(document_id, source, opts) end

--- Submit the current editor buffer (or override text) to the session's agent lane.
---@param text? string
---@param opts? {attachments?: table<string, any>[], mode?: "prompt"|"steer"|"follow_up"}
---@return {handled: boolean, result?: table<string, any>, revision: integer}
function M:send_editor(text, opts) end

--- Acquire, commit, or cancel the per-session external editor lock.
---@param action "start"|"commit"|"cancel"
---@param text? string
---@return {program?: string, revision: integer, running: boolean, text: string}
function M:set_external_editor(action, text) end

--- Bind or mask a key sequence in a context for the caller's lifetime.
---@param context string
---@param key string
---@param action string|boolean
---@param opts? {desc?: string, unique?: boolean, when?: string[]}
---@return fun() dispose releases this registration
function M:set_keymap(context, key, action, opts) end

--- Run registered Markdown transformers for a message surface.
---@param text string
---@param opts? {available_width?: integer, is_streaming?: boolean, message_id?: string, message_type?: "user"|"assistant"|"assistant-thinking"|"custom"|"summary"|"changelog", timestamp?: integer}
---@return {text: string}
function M:transform_markdown(text, opts) end

--- Synchronize the external editor draft state and broadcast updated state to attached frontends.
---@param text string
---@param opts? {attachments?: {attachment_id: string, height?: integer, label?: string, mime_type?: string, width?: integer}[], image_markers?: string[], offset?: integer, shell_mode?: boolean}
---@return {attachments?: {attachment_id: string, height?: integer, label?: string, mime_type?: string, width?: integer}[], external_editor_running: boolean, image_markers?: string[], offset: integer, revision: integer, shell_mode: boolean, text: string}
function M:update_editor(text, opts) end
