---@meta _
-- GENERATED from mare-protocol event registry and built-in service contracts: do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.EventEnvelope
---@field type string
---@field session_id? string
---@field session_epoch string
---@field seq? integer
---@field turn_id? string
---@field next? fun(data?: any): any

---@class mare.OnOptions
---@field prepend? boolean
---@field global? boolean

--- Policy gate checked before admitting each agent step.
--- `agent/step-ready` (`mode = policy`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@alias mare.event.agent__step_ready table

--- Approval policy or revision changed.
--- `approval/changed` (`mode = emit`, `delivery = lossy`, `scope = session`, `ignorable = false`, `retain = true`, `on_error = continue`)
---@class mare.event.approval__changed
---@field policy any
---@field revision integer

--- Approval prompt opened or requested for an action.
--- `approval/requested` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.approval__requested
---@field approval_id string
---@field category string
---@field call_id? string|nil
---@field snapshot? any
---@field child_approval_id? integer|nil

--- Approval prompt resolved with its decision outcome.
--- `approval/resolved` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.approval__resolved
---@field approval_id string
---@field category string
---@field call_id? string|nil
---@field result {call: {id: string, name: string}, decision: "allow"|"allow_session"|"allow_amend"|"deny"|"abort"|"unavailable", source?: any, outcome?: any, child_approval_id?: integer|nil, scope?: any}

--- Automated approval reviewer outcome.
--- `approval/review-result` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.approval__review_result
---@field category string
---@field result {call: {id: string, name: string}, decision: "allow"|"allow_session"|"allow_amend"|"deny"|"abort"|"unavailable", source?: any, outcome?: any, child_approval_id?: integer|nil, scope?: any}

--- Context compaction completed (succeeded, cancelled, failed, or stalled).
--- `compact/completed` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.compact__completed
---@field cancelled? boolean|nil
---@field changed boolean
---@field compactions? integer|nil
---@field error? string|nil
---@field id? string
---@field message? string|nil
---@field offloaded_count? integer|nil
---@field pruned_count? integer|nil
---@field reason string
---@field stalled? boolean|nil
---@field status "completed"|"cancelled"|"failed"|"stalled"
---@field tokens_after number
---@field tokens_before number

--- Best-effort compaction pipeline stage diagnostic.
--- `compact/stage` (`mode = emit`, `delivery = lossy`, `scope = session`, `ignorable = true`, `retain = false`, `on_error = continue`)
---@class mare.event.compact__stage
---@field stage string
---@field phase string
---@field tokens? number|nil
---@field changed? boolean|nil
---@field tokens_before? number|nil
---@field tokens_after? number|nil
---@field reason? string|nil

--- Context compaction started.
--- `compact/started` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.compact__started
---@field id? string
---@field messages? integer
---@field reason string

--- Policy gate evaluated before editing an existing workspace file.
--- `fs/edit-intent` (`mode = policy`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@alias mare.event.fs__edit_intent table

--- Policy gate evaluated before writing a workspace file.
--- `fs/write-intent` (`mode = policy`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@alias mare.event.fs__write_intent table

--- Interactive prompt opened and waiting for a responder.
--- `interaction/requested` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.interaction__requested
---@field interaction_id string
---@field kind "select"|"input"|"confirm"|"questions"|"editor"
---@field title? string|nil
---@field session_id? string|nil

--- Interactive prompt finished with answered, cancelled, or unavailable.
--- `interaction/resolved` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.interaction__resolved
---@field interaction_id string
---@field kind "select"|"input"|"confirm"|"questions"|"editor"
---@field outcome "answered"|"cancelled"|"unavailable"
---@field title? string|nil
---@field session_id? string|nil

--- Authoritative completed item (or item_omitted when oversized).
--- `item/completed` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.item__completed
---@field turn_id? string|nil
---@field item_id string
---@field status "pending"|"running"|"completed"|"failed"|"denied"|"cancelled"|"persist_failed"
---@field item? any
---@field item_omitted? boolean|nil

--- Append-only incremental delta for an in-flight item.
--- `item/delta` (`mode = emit`, `delivery = required`, `scope = turn`, `ignorable = true`, `retain = false`, `on_error = continue`)
---@class mare.event.item__delta
---@field turn_id string
---@field item_id string
---@field kind "text"|"thinking"|"tool_arguments"|"tool_output"|"event"
---@field delta string
---@field offset integer
---@field call_id? string|nil
---@field partial? any
---@field event? any

--- Semantic item (message, tool call, custom record, or compaction) started.
--- `item/started` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.item__started
---@field turn_id? string|nil
---@field item_id string
---@field step_id? string|nil
---@field item any

--- Background job state changed.
--- `jobs/changed` (`mode = emit`, `delivery = lossy`, `scope = session`, `ignorable = false`, `retain = true`, `on_error = continue`)
---@class mare.event.jobs__changed
---@field job table<string, any>

--- Active model selection changed.
--- `model/changed` (`mode = emit`, `delivery = lossy`, `scope = session`, `ignorable = false`, `retain = true`, `on_error = continue`)
---@class mare.event.model__changed
---@field provider string
---@field id string
---@field ref string

--- Affirmative network access approval point.
--- `net/approval` (`mode = policy`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@alias mare.event.net__approval table

--- Host-level affirmative network access approval point.
--- `net/approval-host` (`mode = policy`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@alias mare.event.net__approval_host table

--- Informational or warning notice from the agent or host.
--- `notice` (`mode = emit`, `delivery = lossy`, `scope = session`, `ignorable = true`, `retain = false`, `on_error = continue`)
---@class mare.event.notice
---@field level string
---@field text string
---@field message? string|nil

--- Active permission preset or policy state changed.
--- `permission/changed` (`mode = emit`, `delivery = lossy`, `scope = session`, `ignorable = false`, `retain = true`, `on_error = continue`)
---@class mare.event.permission__changed
---@field preset? string|nil
---@field label? string|nil
---@field partial? boolean|nil

--- Secondary policy check that may tighten a tool/before verdict and joins ask reasons.
--- `permission/verdict` (`mode = policy`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@alias mare.event.permission__verdict table

--- Agent steer/follow-up queue snapshot changed.
--- `queue/changed` (`mode = emit`, `delivery = lossy`, `scope = session`, `ignorable = false`, `retain = true`, `on_error = continue`)
---@class mare.event.queue__changed
---@field items ({id?: string|nil, lane: "steer"|"follow", text?: string|nil, [string]: any})[]
---@field steer? any[]|nil
---@field follow? any[]|nil
---@field action? string|nil

--- Policy gate evaluated before dispatching an LLM provider request.
--- `request/ready` (`mode = policy`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@alias mare.event.request__ready table

--- Policy gate evaluated before forking a session.
--- `session/before-fork` (`mode = policy`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@alias mare.event.session__before_fork table

--- Policy gate evaluated before switching sessions.
--- `session/before-switch` (`mode = policy`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@alias mare.event.session__before_switch table

--- Policy gate evaluated before navigating the session tree.
--- `session/before-tree` (`mode = policy`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@alias mare.event.session__before_tree table

--- Active session created, resumed, or forked.
--- `session/changed` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = true`, `on_error = continue`)
---@class mare.event.session__changed
---@field id string
---@field path? string|nil
---@field reason string

--- Fail-closed policy gate before committing queued input.
--- `session/commit-ready` (`mode = policy`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@alias mare.event.session__commit_ready table

--- Policy gate evaluated before a session transition mutates state.
--- `session/mutation-ready` (`mode = policy`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@alias mare.event.session__mutation_ready table

--- Unified agent status changed.
--- `status/changed` (`mode = emit`, `delivery = lossy`, `scope = host`, `ignorable = false`, `retain = true`, `on_error = continue`)
---@class mare.event.status__changed
---@field state string
---@field message string
---@field session table<string, any>
---@field seq integer

--- Model step finished (completed, failed, or retrying).
--- `step/completed` (`mode = emit`, `delivery = required`, `scope = turn`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.step__completed
---@field turn_id string
---@field step_id string
---@field status "completed"|"cancelled"|"failed"
---@field stop_reason? string|nil
---@field usage? any
---@field error? string|nil
---@field kind? string|nil
---@field will_retry? boolean|nil
---@field attempt? integer|nil
---@field delay_ms? number|nil
---@field reset? boolean|nil

--- Model step started within a turn.
--- `step/started` (`mode = emit`, `delivery = required`, `scope = turn`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.step__started
---@field turn_id string
---@field step_id string
---@field turn? integer|nil
---@field model? any
---@field attempt? integer|nil

--- Subagent run completed.
--- `subagent/completed` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.subagent__completed
---@field id integer
---@field agent_id? string|nil
---@field name? string|nil
---@field label? string|nil
---@field status string
---@field run_id? string|nil
---@field seq? integer|nil
---@field parent_session_id? string|nil
---@field parent_session? string|nil
---@field parent_generation? string|nil
---@field child_session_id? string|nil
---@field text? string|nil
---@field error? string|nil
---@field usage? any

--- Subagent run started.
--- `subagent/started` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.subagent__started
---@field id integer
---@field agent_id? string|nil
---@field name? string|nil
---@field label? string|nil
---@field run_id? string|nil
---@field seq? integer|nil
---@field task? string|nil
---@field parent_session_id? string|nil
---@field parent_session? string|nil
---@field parent_generation? string|nil
---@field child_session_id? string|nil

--- Tri-state tool approval decision point.
--- `tool/approval` (`mode = policy`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@alias mare.event.tool__approval table

--- Host-level tri-state tool approval decision point.
--- `tool/approval-host` (`mode = policy`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@alias mare.event.tool__approval_host table

--- Policy gate evaluated on frozen tool call arguments before execution.
--- `tool/before` (`mode = policy`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@alias mare.event.tool__before table

--- Strict sequential rewrite chain run on tool arguments before freezing for policy.
--- `tool/rewrite` (`mode = rewrite`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@alias mare.event.tool__rewrite table

--- Agent turn completed after run-end durability confirmation.
--- `turn/completed` (`mode = emit`, `delivery = required`, `scope = turn`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.turn__completed
---@field turn_id string
---@field status "completed"|"cancelled"|"failed"
---@field termination_reason? any
---@field text? string|nil
---@field structured? any
---@field usage? table<string, any>|nil
---@field error? string|nil
---@field error_kind? string|nil
---@field not_sent? boolean|nil

--- Agent turn started.
--- `turn/started` (`mode = emit`, `delivery = required`, `scope = turn`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.turn__started
---@field turn_id string
---@field trigger string
---@field input_item_ids? string[]|nil
---@field text? string|nil
---@field source? string|nil

--- UI card emitted via ui.card (persistent cards are also written to session records).
--- `ui/card` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.ui__card
---@field id? string|nil
---@field block_id? integer|nil
---@field title string
---@field markdown string
---@field kind string
---@field persistent boolean
---@field after_entry_id? string|nil
---@field meta? any

--- Ephemeral UI print output outside the durable session log.
--- `ui/print` (`mode = emit`, `delivery = lossy`, `scope = session`, `ignorable = true`, `retain = false`, `on_error = continue`)
---@class mare.event.ui__print
---@field text string
---@field lines? string[]|nil

--- Session token usage and cost totals changed.
--- `usage/changed` (`mode = emit`, `delivery = lossy`, `scope = session`, `ignorable = false`, `retain = true`, `on_error = continue`)
---@class mare.event.usage__changed
---@field input number
---@field output number
---@field cache_read number
---@field cache_write number
---@field cache_write_1h? number|nil
---@field cost number
---@field cost_unknown? boolean|nil
---@field requests number
---@field subscription_requests number
---@field side_requests number
---@field last_context number
---@field last_cache_read number

--- Registered web search or fetch providers changed.
--- `web/providers-changed` (`mode = emit`, `delivery = lossy`, `scope = host`, `ignorable = false`, `retain = true`, `on_error = continue`)
---@class mare.event.web__providers_changed
---@field kind string

---@class mare.Ctx
local Ctx = {}
---@overload fun(self: mare.Ctx, name: "approval/changed", listener: (fun(data: mare.event.approval__changed, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "approval/requested", listener: (fun(data: mare.event.approval__requested, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "approval/resolved", listener: (fun(data: mare.event.approval__resolved, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "approval/review-result", listener: (fun(data: mare.event.approval__review_result, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "compact/completed", listener: (fun(data: mare.event.compact__completed, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "compact/stage", listener: (fun(data: mare.event.compact__stage, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "compact/started", listener: (fun(data: mare.event.compact__started, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "interaction/requested", listener: (fun(data: mare.event.interaction__requested, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "interaction/resolved", listener: (fun(data: mare.event.interaction__resolved, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "item/completed", listener: (fun(data: mare.event.item__completed, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "item/delta", listener: (fun(data: mare.event.item__delta, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "item/started", listener: (fun(data: mare.event.item__started, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "jobs/changed", listener: (fun(data: mare.event.jobs__changed, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "model/changed", listener: (fun(data: mare.event.model__changed, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "notice", listener: (fun(data: mare.event.notice, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "permission/changed", listener: (fun(data: mare.event.permission__changed, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "queue/changed", listener: (fun(data: mare.event.queue__changed, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "session/changed", listener: (fun(data: mare.event.session__changed, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "status/changed", listener: (fun(data: mare.event.status__changed, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "step/completed", listener: (fun(data: mare.event.step__completed, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "step/started", listener: (fun(data: mare.event.step__started, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "subagent/completed", listener: (fun(data: mare.event.subagent__completed, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "subagent/started", listener: (fun(data: mare.event.subagent__started, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "turn/completed", listener: (fun(data: mare.event.turn__completed, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "turn/started", listener: (fun(data: mare.event.turn__started, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "ui/card", listener: (fun(data: mare.event.ui__card, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "ui/print", listener: (fun(data: mare.event.ui__print, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "usage/changed", listener: (fun(data: mare.event.usage__changed, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "web/providers-changed", listener: (fun(data: mare.event.web__providers_changed, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@param name string
---@param listener function
---@param options? boolean|mare.OnOptions
---@return fun() dispose
function Ctx:on(name, listener, options) end
