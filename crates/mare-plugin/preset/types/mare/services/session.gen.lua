---@meta _
-- GENERATED from types/mare/services/contracts/session.lua (service `session`): do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.SessionService
local M = {}

--- Append a custom plugin record outside the model message tree.
---@param kind string
---@param data? any
---@param opts? {persist?: boolean, sync?: boolean}
---@return {durable: boolean, item_id: string}
function M:add_record(kind, data, opts) end

--- Archive a saved inactive session (and its child agent sessions) by id, unique prefix, or path.
---@param session_id string
---@return table
function M:archive(session_id) end

--- Unload the active session runtime and release its lock without exiting the host.
---@param session_id string
---@return table
function M:close(session_id) end

--- Create a new idle session runtime (optionally named, in cwd, or idempotent by request_id).
---@param opts? {cwd?: string, name?: string, request_id?: string, subscribe?: boolean}
---@return mare.Session
function M:create(opts) end

--- Permanently delete a saved inactive session (and its child agent sessions) by id, unique prefix, or path.
---@param session_id string
---@return table
function M:delete(session_id) end

--- Create a new session forked from an active or saved session (optionally before an item).
---@param opts {before_item_id?: string, effort?: string, model?: string, name?: string, request_id?: string, session_id: string, subscribe?: boolean, switch?: boolean}
---@return mare.Session
function M:fork(opts) end

--- Fetch one session snapshot by id, unique prefix, or path.
---@param session_id string
---@return mare.Session
function M:get(session_id) end

--- Read one session entry by opaque item_id (inline or UTF-8 chunked) with optional neighbors.
---@param opts {after?: integer, before?: integer, item_id: string, max_bytes?: integer, offset?: integer}
---@return {chunk?: string, chunk_offset?: integer, event?: any, generation: string, neighbors: {event_id: string, seq: integer, summary: string, type: string}[], next_offset?: integer, seq: integer, session_id: string, total_bytes?: integer, truncated?: boolean}
function M:get_item(opts) end

--- Set or clear a label on a session entry (defaults to the current leaf).
---@param label string
---@param opts? {item_id?: string}
---@return {item_id: string, label?: string}
function M:label_item(label, opts) end

--- List saved sessions in the index, newest first.
---@param opts? {all?: boolean, archived?: boolean, cwd?: string, limit?: integer, loaded?: boolean, parent_session_id?: string}
---@return {data: mare.Session[]}
function M:list(opts) end

--- List journal items of the open session, optionally filtered by branch, entry types, order, or limit.
---@param opts? {branch?: "current"|"all", direction?: "asc"|"desc", limit?: integer, types?: string[]}
---@return {data: table<string, any>[], leaf_id?: string}
function M:list_items(opts) end

--- List custom plugin records of the given kind in the open session.
---@param kind string
---@param opts? {branch?: "current"|"all"}
---@return {data: any[]}
function M:list_records(kind, opts) end

--- Load an existing session by session_id, unique prefix, name, or (for primary) path.
---@param opts? {path?: string, session_id?: string, subscribe?: boolean}
---@return mare.Session
function M:load(opts) end

--- Move the active session leaf back before an item (optionally summarizing or restoring files).
---@param opts? {before_item_id?: string, restore_files?: boolean, session_id?: string, summarize?: boolean}
---@return mare.Session
function M:rewind(opts) end

--- Full-text and metadata search across persisted and live sessions in the active workspace.
---@param opts? {cursor?: string, event_filters?: {event_types?: string[], seq_from?: integer, seq_to?: integer, surfaces?: ("current"|"shadowed"|"log-only")[], time_from?: string, time_to?: string}, filters?: {archived?: boolean, availability?: ("live"|"persisted")[], created_at_from?: string, created_at_to?: string, exclude_id?: string, exclude_ids?: string[], include_root_sessions?: boolean, parent_session_ids?: string[], session_ids?: string[]}, query?: string, sort_direction?: "asc"|"desc", sort_key?: "relevance"|"created_at"|"updated_at", step_bound?: boolean, title_query?: string}
---@return {cursor?: string, generation: string, hits: {archived?: boolean, availability?: string, created_at?: integer, event_id: string, position: {seq: integer, text_offset: integer}, rank?: {document_length: integer, match_count: integer}, session_id: string, snippet: string, surface?: string, timestamp?: any, title: string, type?: string, updated_at?: integer}[], incomplete: boolean}
function M:search(opts) end

--- Search matching entries inside one session under workspace policy.
---@param opts {cursor?: string, event_filters?: {event_types?: string[], seq_from?: integer, seq_to?: integer, surfaces?: ("current"|"shadowed"|"log-only")[], time_from?: string, time_to?: string}, filters?: {archived?: boolean, availability?: ("live"|"persisted")[], created_at_from?: string, created_at_to?: string, exclude_id?: string, exclude_ids?: string[], include_root_sessions?: boolean, parent_session_ids?: string[], session_ids?: string[]}, query?: string, session_id: string, sort_direction?: "asc"|"desc", sort_key?: "relevance"|"created_at"|"updated_at", step_bound?: boolean, title_query?: string}
---@return {cursor?: string, generation: string, hits: {archived?: boolean, availability?: string, created_at?: integer, event_id: string, position: {seq: integer, text_offset: integer}, rank?: {document_length: integer, match_count: integer}, session_id: string, snippet: string, surface?: string, timestamp?: any, title: string, type?: string, updated_at?: integer}[], incomplete: boolean}
function M:search_items(opts) end

--- Create a persisted fork snapshot of an active or saved session without changing the active session target or cancelling running turns.
---@param opts {before_item_id?: string, effort?: string, initiating_call_id?: string, last_completed_turns?: integer, model?: string, name?: string, request_id?: string, session_id: string}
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

--- Trace compaction surface and replacement links for one session entry.
---@param opts? {event_id?: string, seq?: integer, session_id?: string}
---@return {availability: string, derived_event_seqs: integer[], entry_id?: string, event_id: string, incomplete: boolean, replaced_by?: integer, replaced_event_seqs: integer[], replacement_chain: integer[], role?: string, seq: integer, session_id: string, source_event_seqs: integer[], summary: string, surface: string, timestamp?: any, type: string}
function M:trace_item(opts) end

--- Restore an archived session (and its child agent sessions) by id, unique prefix, or path.
---@param session_id string
---@return table
function M:unarchive(session_id) end

--- Rename the open session (optionally guarded by expected_revision) and return its Session snapshot.
---@param name string
---@param opts? {expected_revision?: integer}
---@return mare.Session
function M:update(name, opts) end
