---@meta _
---@alias mare.ApprovalPolicy "ask"|"never"|"untrusted"|{mode: "granular",categories: table<string,boolean>}
---@class mare.ApprovalResult
---@field decision "allow"|"allow_session"|"allow_amend"|"deny"|"abort"|"unavailable"
---@field reason? string
---@field source? string
---@field outcome? "timeout"|"cancelled"
---@field permissions? mare.PermissionProfile user/RPC answer subset, never a wider grant
---@field permission_constraints? mare.PermissionProfile[] intersected approval votes
---@field scope? "turn"|"session" user/RPC grant lifetime; request remains an upper bound
---@class mare.ApprovalsService
local ApprovalsService = {}
---@return mare.ApprovalPolicy
function ApprovalsService:policy() end
---@return integer
function ApprovalsService:revision() end
--- Reload-safe incarnation plus policy/reviewer revision.
---@return string
function ApprovalsService:version() end
--- Services that delegation requires even when the child changes provider configuration.
---@return string[]
function ApprovalsService:delegation_services() end
---@return boolean
function ApprovalsService:review_required() end
--- Validate the selected reviewer within the configured review timeout. Admission and review
--- share one timeout/cancellation budget when request() is used.
---@async
---@param cancel? mare.CancelToken
---@return boolean? admitted
---@return string? reason
function ApprovalsService:admit(cancel) end
--- All ancestor constraints plus this session's live policy, copied for delegation.
---@return mare.ApprovalPolicy[]
function ApprovalsService:inheritance() end
--- Persist a session override before changing the effective policy.
---@param value mare.ApprovalPolicy
---@return mare.ApprovalPolicy
function ApprovalsService:set(value) end
---@param category string
---@return mare.ApprovalResult? denial, or nil when an answerer may be consulted
function ApprovalsService:gate(category) end
--- Apply the independent gate, selected reviewer, cancellation and audit lifecycle.
---@async
---@param category string
---@param action table detached snapshot; verdict.categories are additional required categories
---@param answer async fun(): mare.ApprovalResult normal UI/RPC answerer
---@param cancel? mare.CancelToken
---@return mare.ApprovalResult
function ApprovalsService:request(category, action, answer, cancel) end
--- Register a reviewer owned by the calling ctx; automatically withdrawn on dispose.
---@param name string unique name other than reserved user
---@param review async fun(action: table,cancel: mare.CancelToken?): {decision: "allow"|"deny",reason?: string}
---@param opts? {admit?: async fun(cancel?: mare.Token): boolean,string?} admission check, included in the review timeout/cancellation budget
---@return fun() remove
function ApprovalsService:register_reviewer(name, review, opts) end
