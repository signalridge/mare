---@meta _
--- Web backend functions are ordinary functions, not methods. They run in the invoking
--- tool's network context. Never detach requests to bypass that context. `cancel` is a
--- child of the supplied token; unregister cancels it and aborts the callback scope.
---@class mare.WebCallContext
---@field cancel mare.Token
---@field cwd? string
---@field call_id? string
---@field model? table
---@class mare.WebSearchResult
---@field sources {url:string,title?:string,summary?:string,snippet?:string,published_at?:string}[]
---@field content? string
---@field truncated? boolean
---@class mare.WebFetchResult
---@field requested_url string
---@field url? string actual final URL, never guess from requested_url
---@field status? integer
---@field content_type? string
---@field content string
---@field truncated? boolean
---@class mare.WebSearchBackend
---@field id string unique per kind; duplicate registrations fail
---@field unconfined? boolean callback runs outside the local process sandbox
---@field available? fun(model?:table):boolean metadata-only inspection; network and host mutation are refused in guarded inspection; failures mean unavailable
---@field search async fun(request:{queries:string[],mode:"cached"|"indexed"|"live",options?:table},ctx:mare.WebCallContext):mare.WebSearchResult
---@class mare.WebFetchBackend
---@field id string
---@field unconfined? boolean
---@field available? fun(model?:table):boolean
---@field fetch async fun(request:{url:string},ctx:mare.WebCallContext):mare.WebFetchResult
---@class mare.WebService
local Web = {}
--- Returns idempotent disposer; also revoked with the registering plugin. Emits
--- web/providers-changed {kind,id,action="added"|"removed"}. Inflight calls retain their
--- selected backend snapshot; removal fails with WEB_PROVIDER_REMOVED, never fallback.
---@param backend mare.WebSearchBackend
---@return fun()
function Web:register_search(backend) end
---@param backend mare.WebFetchBackend
---@return fun()
function Web:register_fetch(backend) end
---@param kind "search"|"fetch"
---@param model? table
---@return {id:string,available:boolean,unconfined:boolean}[] sorted by id, no mutable backend objects
function Web:providers(kind, model) end
--- Selection happens again at execution: configured_missing/configured_unavailable,
--- ambiguous, unavailable, disabled; never a registration-order preference.
---@param kind "search"|"fetch"
---@param model? table
---@return {id?:string,reason?:string}
function Web:selection(kind, model) end
---@async
---@param request {queries:string[]}
---@param ctx mare.WebCallContext
---@return mare.WebSearchResult
function Web:search(request, ctx) end
---@async
---@param request {url:string}
---@param ctx mare.WebCallContext
---@return mare.WebFetchResult
function Web:fetch(request, ctx) end
