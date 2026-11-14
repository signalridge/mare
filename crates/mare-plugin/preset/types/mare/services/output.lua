---@meta _
---@class mare.OutputRef
---@field handle string Opaque locator. Consumers never parse it.
---@field size integer Complete persisted byte length.
---@field path? string Local interoperability hint; RPC omits host paths.
---@field backend string Backend registration used for this artifact.
---@field retrieval_hint? string Backend-authored retrieval guidance.
---@field source? mare.SpillSource Descriptive producer metadata (never access control).

--- Trusted host implementation. Methods use dot-call form, receive the producing session
--- owner and must enforce that owner on every read/remove. Registration is not remote code
--- or an authorization grant; custom backends own policy, cancellation and persistence.
---@class mare.OutputBackend: mare.LocalSpill
---@field identity string Stable opaque storage namespace, 1..128 bytes; change when remounting different storage.

---@class mare.OutputService
local Output = {}
--- Register a unique named backend; captures its methods. All LocalSpill methods and
--- dispose are required. Returns an idempotent unregister/dispose function, also bound
--- to the caller context. Unavailable backends fail explicitly; no fallback loses a locator.
---@param name string Lowercase identifier, at most 64 bytes. The default local name exists.
---@param backend mare.OutputBackend
---@return fun() unregister async when its backend disposer is async
function Output:register(name, backend) end
---@return {name: string, selected: boolean}[] Detached sorted snapshot.
function Output:list() end
---@async
---@param session_id string Producing session, not a descriptive source label.
---@param content string UTF-8 text.
---@param opts? {backend?: string, suggested_name?: string, source?: mare.SpillSource}
---@return mare.OutputRef
function Output:save(session_id, content, opts) end
---@async
---@param session_id string
---@param bytes string Opaque binary data.
---@param opts? {backend?: string, suggested_name?: string, source?: mare.SpillSource}
---@return mare.OutputRef
function Output:save_bytes(session_id, bytes, opts) end
---@async
---@param session_id string
---@param handle string
---@param opts? {offset?: integer, limit?: integer, cursor?: integer, backend?: string} backend only selects recovery for legacy unwrapped native handles
---@return {content: string, more: boolean, next_byte: integer}
function Output:read(session_id, handle, opts) end
---@async
---@param session_id string
---@param handle string
---@param opts? {cursor?: integer, limit?: integer, backend?: string} backend only selects recovery for legacy unwrapped native handles
---@return {bytes: string, more: boolean, next_byte: integer, size: integer}
function Output:read_bytes(session_id, handle, opts) end
---@async
---@param session_id string
---@param handle string
---@param opts? {backend?: string} Legacy unwrapped native handles only; wrapped locators keep their backend.
function Output:remove(session_id, handle, opts) end
