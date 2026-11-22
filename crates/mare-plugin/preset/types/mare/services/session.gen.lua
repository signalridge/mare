---@meta _
-- GENERATED from types/mare/services/contracts/session.lua (service `session`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.SessionService
local M = {}

--- Append a custom plugin record outside the model message tree.
---@param kind string
---@param data? any
---@param opts? {persist?: boolean, sync?: boolean}
---@return {durable: boolean, record_id: string}
function M:add_record(kind, data, opts) end

--- Archive a saved inactive session (and its child agent sessions) by id, unique prefix, or path.
---@param session_id string
---@return table
function M:archive(session_id) end

--- Unload the active session runtime and release its lock without exiting the host.
---@param session_id string
---@param opts? {expected_epoch?: string}
---@return table
function M:close(session_id, opts) end

--- Create a new idle session runtime (optionally named, in cwd, or idempotent by request_id).
---@param opts? {cwd?: string, name?: string, request_id?: string, subscribe?: boolean}
---@return mare.LiveSession
function M:create(opts) end

--- Permanently delete a saved inactive session (and its child agent sessions) by id, unique prefix, or path.
---@param session_id string
---@return table
function M:delete(session_id) end

--- Create a new session forked from an active or saved session (optionally before an item).
---@param opts {before_item_id?: string, expected_epoch?: string, name?: string, request_id?: string, session_id: string, subscribe?: boolean}
---@return mare.LiveSession
function M:fork(opts) end

--- Fetch one session snapshot by id, unique prefix, or path.
---@param session_id string
---@return mare.Session
function M:get(session_id) end

--- Read one semantic item by session_id and item_id, inline or UTF-8 chunked, with optional neighbors.
---@param opts {after?: integer, before?: integer, item_id: string, max_bytes?: integer, offset?: integer, session_id: string}
---@return {chunk?: string, chunk_offset?: integer, generation: string, item?: {archived?: boolean, availability?: string, call?: table<string, any>, call_id?: string, created_at?: integer, entry_id: string, item_id: string, message?: table<string, any>, parent_entry_id?: string, position?: {seq: integer, text_offset: integer}, rank?: {document_length: integer, match_count: integer}, result_entry_id?: string, session_id?: string, snippet?: string, surface?: string, timestamp?: any, title?: string, type: "user_message"|"assistant_message"|"tool_call"|"custom", updated_at?: integer}, item_id: string, neighbors: {item_id: string, type: string}[], next_offset?: integer, seq: integer, session_id: string, total_bytes?: integer}
function M:get_item(opts) end

--- Set or clear a label on a session entry (defaults to the current leaf).
---@param label string
---@param opts? {item_id?: string}
---@return {item_id: string, label?: string}
function M:label_item(label, opts) end

--- List saved sessions in the index, newest first.
---@param opts? {all?: boolean, archived?: boolean, cursor?: string, cwd?: string, limit?: integer, loaded?: boolean, parent_session_id?: string}
---@return {data: mare.Session[], next_cursor?: string}
function M:list(opts) end

--- List semantic items of the open session, optionally filtered by branch, item type, or order.
---@param opts? {branch?: "current"|"all", cursor?: string, direction?: "asc"|"desc", limit?: integer, types?: string[]}
---@return {data: ({archived?: boolean, availability?: string, call?: table<string, any>, call_id?: string, created_at?: integer, entry_id: string, item_id: string, message?: table<string, any>, parent_entry_id?: string, position?: {seq: integer, text_offset: integer}, rank?: {document_length: integer, match_count: integer}, result_entry_id?: string, session_id?: string, snippet?: string, surface?: string, timestamp?: any, title?: string, type: "user_message"|"assistant_message"|"tool_call"|"custom", updated_at?: integer})[], leaf_id?: string, next_cursor?: string}
function M:list_items(opts) end

--- List custom plugin records of the given kind in the open session.
---@param kind string
---@param opts? {branch?: "current"|"all", cursor?: string, limit?: integer}
---@return {data: any[], next_cursor?: string}
function M:list_records(kind, opts) end

--- Load an existing session by session_id, unique prefix, name, or (for primary) path.
---@param opts? {path?: string, session_id?: string, subscribe?: boolean}
---@return mare.LiveSession
function M:load(opts) end

--- Move the active session leaf back before an item (optionally summarizing or restoring files).
---@param opts? {before_item_id?: string, expected_epoch?: string, restore_files?: boolean, session_id?: string, summarize?: boolean}
---@return mare.LiveSession
function M:rewind(opts) end

--- Full-text and metadata search across persisted and live sessions in the active workspace.
---@param opts? {cursor?: string, event_filters?: {event_types?: string[], seq_from?: integer, seq_to?: integer, surfaces?: ("current"|"shadowed"|"log-only")[], time_from?: string, time_to?: string}, filters?: {archived?: boolean, availability?: ("live"|"persisted")[], created_at_from?: string, created_at_to?: string, exclude_id?: string, exclude_ids?: string[], include_root_sessions?: boolean, parent_session_ids?: string[], session_ids?: string[]}, limit?: integer, query?: string, sort_direction?: "asc"|"desc", sort_key?: "relevance"|"created_at"|"updated_at", step_bound?: boolean, title_query?: string}
---@return {data: {archived?: boolean, availability?: string, created_at?: integer, event_id: string, position: {seq: integer, text_offset: integer}, rank?: {document_length: integer, match_count: integer}, session_id: string, snippet: string, surface?: string, timestamp?: any, title: string, type?: string, updated_at?: integer}[], generation: string, incomplete: boolean, next_cursor?: string}
function M:search(opts) end

--- Search matching semantic items inside one session under workspace policy.
---@param opts {cursor?: string, event_filters?: {event_types?: string[], seq_from?: integer, seq_to?: integer, surfaces?: ("current"|"shadowed"|"log-only")[], time_from?: string, time_to?: string}, filters?: {archived?: boolean, availability?: ("live"|"persisted")[], created_at_from?: string, created_at_to?: string, exclude_id?: string, exclude_ids?: string[], include_root_sessions?: boolean, parent_session_ids?: string[], session_ids?: string[]}, limit?: integer, query?: string, session_id: string, sort_direction?: "asc"|"desc", sort_key?: "relevance"|"created_at"|"updated_at", step_bound?: boolean, title_query?: string}
---@return {data: ({archived?: boolean, availability?: string, call?: table<string, any>, call_id?: string, created_at?: integer, entry_id: string, item_id: string, message?: table<string, any>, parent_entry_id?: string, position?: {seq: integer, text_offset: integer}, rank?: {document_length: integer, match_count: integer}, result_entry_id?: string, session_id?: string, snippet?: string, surface?: string, timestamp?: any, title?: string, type: "user_message"|"assistant_message"|"tool_call"|"custom", updated_at?: integer})[], generation: string, incomplete: boolean, next_cursor?: string}
function M:search_items(opts) end

--- Create a persisted fork snapshot of an active or saved session without changing the active session target or cancelling running turns.
---@param opts {before_item_id?: string, effort?: string, expected_epoch?: string, initiating_call_id?: string, last_completed_turns?: integer, model?: string, name?: string, request_id?: string, session_id: string}
---@return mare.Session
function M:snapshot(opts) end

--- Build a normalized SES-FORK context snapshot without switching or modifying the source session.
---@param opts? {allow_memory?: boolean, before_item_id?: string, effort?: string, model?: string, session_id?: string}
---@return {completed_turn_indices?: integer[], cwd?: string, effort?: string, leaf_id?: string, messages: table[], model?: string, name?: string, path?: string, persisted: boolean, session_id: string, source_count: integer}
function M:snapshot_context(opts) end

--- Trace ancestor and descendant session lineage under workspace policy.
---@param session_id string
---@return {ancestors: {created?: any, session_id: string, title_available: boolean}[], complete: boolean, descendants: table<string, any>[], incomplete: boolean, metadata_only: boolean, parent_boundary: boolean, root?: {created?: any, session_id: string, title_available: boolean}, scope: string, target: {created?: any, session_id: string, title_available: boolean}}
function M:trace(session_id) end

--- Trace the containing entry and compaction surface for one semantic item.
---@param opts {item_id: string, session_id: string}
---@return {availability: string, derived_event_seqs: integer[], entry_id?: string, incomplete: boolean, item_id: string, replaced_by?: integer, replaced_event_seqs: integer[], replacement_chain: integer[], result_entry_id?: string, role?: string, seq: integer, session_id: string, source_event_seqs: integer[], summary: string, surface: string, timestamp?: any, type: string}
function M:trace_item(opts) end

--- Restore an archived session (and its child agent sessions) by id, unique prefix, or path.
---@param session_id string
---@return table
function M:unarchive(session_id) end

--- Rename the open session (optionally guarded by expected_revision) and return its Session snapshot.
---@param name string
---@param opts? {expected_revision?: integer}
---@return mare.LiveSession
function M:update(name, opts) end
