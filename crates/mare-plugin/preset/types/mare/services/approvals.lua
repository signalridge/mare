---@meta _
---@alias mare.ApprovalPolicy "ask"|"never"|"untrusted"|{mode: "granular",categories: table<string,boolean>}
---@class mare.ApprovalBinding
---@field owner string service incarnation
---@field turn string current agent turn or manual invocation
---@field request string unique approval request nonce
---@field snapshot string exact proposed action
---@class mare.HumanApprovalReceipt
---@field token string native-issued, single use evidence; never place in events or persistence
---@field binding mare.ApprovalBinding
---@field decision string native signed affirmative decision
---@class mare.approvals
mare.approvals = {}
--- Check native human evidence without consuming it. Lua cannot issue evidence.
---@param token? string
---@param binding mare.ApprovalBinding
---@return boolean
---@param arguments? table exact projected tool arguments; nil for a non-tool request
---@param decision string exact requested approval decision
function mare.approvals.check_human(token, binding, arguments, decision) end
--- Consume native evidence once, after matching all owner/turn/request/snapshot fields.
---@param token? string
---@param binding mare.ApprovalBinding
---@return boolean
---@param arguments table exact projected arguments
---@param revision? integer request native restoration authority for these exact hidden inputs
---@return userdata? projection_authorization opaque, one-shot; keep private to the execution context
---@param decision string actual native affirmative decision
function mare.approvals.consume_human(token, binding, arguments, revision, decision) end
---@class mare.ApprovalSnapshotLease
local ApprovalSnapshotLease = {}
function ApprovalSnapshotLease:release() end
---@param binding mare.ApprovalBinding
---@param action table
---@return mare.ApprovalSnapshotLease lease opaque native lease; call :release() or bind <close>
function mare.approvals.register_snapshot(binding, action) end
---@class mare.ApprovalAuditCall
---@field id string
---@field name string
---@class mare.ApprovalAudit
---@field call mare.ApprovalAuditCall identity only, never execution arguments or schema
---@field decision string
---@field source string fixed audit provenance
---@field outcome? "timeout"|"cancelled"
---@field scope? "turn"|"session"
---@field child_approval_id? integer
--- Project a full local result into the closed public audit DTO. No free-form reason,
--- arguments, schema, permissions, amendment, snapshot, or receipt is exposed.
---@param result table
---@return mare.ApprovalAudit
function mare.approvals.public_result(result) end
---@class mare.ApprovalResult
---@field decision "allow"|"allow_session"|"allow_amend"|"deny"|"abort"|"unavailable"
---@field reason? string
---@field source? string display provenance; never an authorization credential
---@field human_approval? string transient native UI/RPC answer evidence; consumed at the final execution boundary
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
---@param cancel? mare.Token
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
---@return mare.ApprovalResult? denial # nil when an answerer may be consulted
function ApprovalsService:gate(category) end
--- Apply the independent gate, selected reviewer, cancellation and audit lifecycle.
---@async
---@param category string
---@param action table detached snapshot; verdict.categories are additional required categories
---@param policy async fun(binding: mare.ApprovalBinding): table mandatory policy vote; deny is final and constraints intersect every answer. Use {decision="ask"} to abstain when no extra policy applies.
---@param answer async fun(binding: mare.ApprovalBinding): mare.ApprovalResult normal UI/RPC answerer
---@param cancel? mare.Token
---@param opts? {approval_id?: string, child_approval_id?: integer, emit_resolved?: boolean, snapshot?: any}
---@return mare.ApprovalResult result audit-safe; transient evidence removed
---@return mare.HumanApprovalReceipt? receipt must be consumed by the owning execution boundary
---@return string approval_id
function ApprovalsService:request(category, action, policy, answer, cancel, opts) end
--- Register a reviewer owned by the calling ctx; automatically withdrawn on dispose.
---@param name string unique name other than reserved user
---@param review async fun(action: table, cancel?: mare.Token): {decision: "allow"|"deny", reason?: string}
---@param opts? {admit?: async fun(cancel?: mare.Token): boolean,string?} admission check, included in the review timeout/cancellation budget
---@return fun() remove
function ApprovalsService:register_reviewer(name, review, opts) end
