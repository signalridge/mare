---@meta _
-- GENERATED from mare-protocol event registry and built-in service contracts: do not edit.
-- Regenerate: UPDATE_GENERATED=1 cargo test -p mare-cli generated_luals_are_current

---@class mare.EventEnvelope
---@field type string
---@field session_id? string
---@field session_epoch integer
---@field seq integer
---@field turn_id? string

---@class mare.OnOptions
---@field prepend? boolean
---@field global? boolean

--- Subagent run completed.
--- `agent/child-end` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.agent__child_end
---@field id integer
---@field agent_id? string|nil
---@field name? string|nil
---@field label? string|nil
---@field ok boolean
---@field status? string|nil
---@field run_id? string|nil
---@field seq? integer|nil
---@field parent_session? string|nil
---@field parent_generation? string|nil
---@field child_session_id? string|nil
---@field text? string|nil
---@field error? string|nil
---@field usage? any

--- Subagent run started.
--- `agent/child-start` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.agent__child_start
---@field id integer
---@field agent_id? string|nil
---@field name? string|nil
---@field label? string|nil
---@field run_id? string|nil
---@field seq? integer|nil
---@field task? string|nil
---@field parent_session? string|nil
---@field parent_generation? string|nil
---@field child_session_id? string|nil

--- Agent turn completed with final text, messages, usage, and termination reason.
--- `agent/end` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.agent__end
---@field text string
---@field messages any[]
---@field usage table<string, any>
---@field error? string|nil
---@field error_kind? string|nil
---@field termination_reason "completed"|"usage_limit"|"interrupted"|"turn_limit"|"error"
---@field not_sent? boolean|nil
---@field turn_id? string|nil

--- Fatal agent loop error.
--- `agent/error` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.agent__error
---@field error string

--- Complete message emitted to the conversation.
--- `agent/message` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.agent__message
---@field message table<string, any>

--- Assistant or tool message completed.
--- `agent/message-end` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.agent__message_end
---@field message table<string, any>

--- Assistant or tool message started.
--- `agent/message-start` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.agent__message_start
---@field message table<string, any>

--- Incremental update to an in-flight message.
--- `agent/message-update` (`mode = emit`, `delivery = lossy`, `scope = session`, `ignorable = true`, `retain = false`, `on_error = continue`)
---@class mare.event.agent__message_update
---@field message? table<string, any>|nil
---@field event any

--- Informational or warning notice from the agent.
--- `agent/notice` (`mode = emit`, `delivery = lossy`, `scope = session`, `ignorable = true`, `retain = false`, `on_error = continue`)
---@class mare.event.agent__notice
---@field level string
---@field text string

--- Model request error emitted before retry or failure.
--- `agent/request-error` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.agent__request_error
---@field error? string|nil
---@field kind? string|nil

--- Agent turn started.
--- `agent/start` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.agent__start
---@field turn_id string
---@field text? string|nil
---@field source? string|nil
---@field continue? boolean|nil
---@field notification? boolean|nil

--- Steering message injected into the running turn.
--- `agent/steer` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.agent__steer
---@field text string

--- Raw provider stream delta.
--- `agent/stream` (`mode = emit`, `delivery = lossy`, `scope = session`, `ignorable = true`, `retain = false`, `on_error = continue`)
---@alias mare.event.agent__stream any

--- Tool invocation finished executing.
--- `agent/tool-end` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.agent__tool_end
---@field call table<string, any>
---@field result table<string, any>

--- Final persisted tool result with outcome and status.
--- `agent/tool-result` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.agent__tool_result
---@field call {id: string, name: string, [string]: any}
---@field message {role: "tool_result", tool_call_id: string, content: any[], [string]: any}
---@field result_status "success"|"error"|"denied"|"cancelled"|"persist-failed"
---@field execution_status "unknown"

--- Tool invocation started.
--- `agent/tool-start` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.agent__tool_start
---@field call table<string, any>
---@field info table<string, any>

--- Incremental tool execution output.
--- `agent/tool-update` (`mode = emit`, `delivery = lossy`, `scope = session`, `ignorable = true`, `retain = false`, `on_error = continue`)
---@class mare.event.agent__tool_update
---@field call table<string, any>
---@field partial? any

--- Model turn step completed with assistant message, tool results, and usage.
--- `agent/turn-end` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.agent__turn_end
---@field message table<string, any>
---@field results any[]
---@field usage? any

--- Model turn step started within a run.
--- `agent/turn-start` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.agent__turn_start
---@field turn integer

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

--- Post-compaction summary and accounting.
--- `compact/after` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.compact__after
---@field reason string
---@field ok boolean
---@field tokens_before number
---@field tokens_after number
---@field error? string|nil
---@field cancelled? boolean|nil

--- Context compaction finished.
--- `compact/end` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.compact__end
---@field tokens_before number
---@field tokens_after number
---@field changed boolean
---@field summary? any
---@field split? any
---@field mid_turn? boolean|nil
---@field error? string|nil
---@field cancelled? boolean|nil

--- Large payloads offloaded to artifacts during compaction.
--- `compact/offloaded` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.compact__offloaded
---@field count integer
---@field tokens_before number
---@field tokens_after number
---@field reason? string|nil

--- Messages pruned during compaction.
--- `compact/pruned` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.compact__pruned
---@field count integer
---@field tokens_before number
---@field tokens_after number

--- Compaction pipeline stage transition.
--- `compact/stage` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.compact__stage
---@field stage string
---@field phase string
---@field tokens? number|nil
---@field changed? boolean|nil
---@field tokens_before? number|nil
---@field tokens_after? number|nil
---@field reason? string|nil

--- Compaction failed to reduce context below threshold.
--- `compact/stalled` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.compact__stalled
---@field tokens number
---@field threshold number
---@field window number
---@field compactions integer
---@field overhead number
---@field summary number
---@field kept number
---@field message string

--- Context compaction started.
--- `compact/start` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.compact__start
---@field messages integer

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

--- Background job state changed.
--- `jobs/changed` (`mode = emit`, `delivery = lossy`, `scope = session`, `ignorable = false`, `retain = true`, `on_error = continue`)
---@class mare.event.jobs__changed
---@field job table<string, any>

--- Model request retry scheduled after a transient failure.
--- `llm/retry` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.llm__retry
---@field attempt integer
---@field delay_ms number
---@field error string
---@field kind? string|nil
---@field reset boolean

--- Active model selection changed.
--- `model/changed` (`mode = emit`, `delivery = lossy`, `scope = session`, `ignorable = false`, `retain = true`, `on_error = continue`)
---@class mare.event.model__changed
---@field provider string
---@field id string
---@field ref string

--- Active permission preset or policy state changed.
--- `permission/changed` (`mode = emit`, `delivery = lossy`, `scope = session`, `ignorable = false`, `retain = true`, `on_error = continue`)
---@class mare.event.permission__changed
---@field preset? string|nil
---@field label? string|nil
---@field partial? boolean|nil

--- Active session created, resumed, or forked.
--- `session/changed` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = true`, `on_error = continue`)
---@class mare.event.session__changed
---@field id string
---@field path? string|nil
---@field reason string

--- Session journal entry appended.
--- `session/entry` (`mode = emit`, `delivery = required`, `scope = session`, `ignorable = false`, `retain = false`, `on_error = continue`)
---@class mare.event.session__entry
---@field entry table<string, any>

--- Unified agent status changed.
--- `status/changed` (`mode = emit`, `delivery = lossy`, `scope = session`, `ignorable = false`, `retain = true`, `on_error = continue`)
---@class mare.event.status__changed
---@field state string
---@field message string
---@field session table<string, any>
---@field seq integer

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
--- `web/providers-changed` (`mode = emit`, `delivery = lossy`, `scope = session`, `ignorable = false`, `retain = true`, `on_error = continue`)
---@class mare.event.web__providers_changed
---@field kind string

---@class mare.Ctx
local Ctx = {}
---@overload fun(self: mare.Ctx, name: "agent/child-end", listener: (fun(data: mare.event.agent__child_end, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "agent/child-start", listener: (fun(data: mare.event.agent__child_start, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "agent/end", listener: (fun(data: mare.event.agent__end, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "agent/error", listener: (fun(data: mare.event.agent__error, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "agent/message", listener: (fun(data: mare.event.agent__message, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "agent/message-end", listener: (fun(data: mare.event.agent__message_end, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "agent/message-start", listener: (fun(data: mare.event.agent__message_start, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "agent/message-update", listener: (fun(data: mare.event.agent__message_update, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "agent/notice", listener: (fun(data: mare.event.agent__notice, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "agent/request-error", listener: (fun(data: mare.event.agent__request_error, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "agent/start", listener: (fun(data: mare.event.agent__start, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "agent/steer", listener: (fun(data: mare.event.agent__steer, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "agent/stream", listener: (fun(data: mare.event.agent__stream, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "agent/tool-end", listener: (fun(data: mare.event.agent__tool_end, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "agent/tool-result", listener: (fun(data: mare.event.agent__tool_result, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "agent/tool-start", listener: (fun(data: mare.event.agent__tool_start, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "agent/tool-update", listener: (fun(data: mare.event.agent__tool_update, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "agent/turn-end", listener: (fun(data: mare.event.agent__turn_end, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "agent/turn-start", listener: (fun(data: mare.event.agent__turn_start, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "approval/changed", listener: (fun(data: mare.event.approval__changed, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "approval/requested", listener: (fun(data: mare.event.approval__requested, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "approval/resolved", listener: (fun(data: mare.event.approval__resolved, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "approval/review-result", listener: (fun(data: mare.event.approval__review_result, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "compact/after", listener: (fun(data: mare.event.compact__after, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "compact/end", listener: (fun(data: mare.event.compact__end, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "compact/offloaded", listener: (fun(data: mare.event.compact__offloaded, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "compact/pruned", listener: (fun(data: mare.event.compact__pruned, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "compact/stage", listener: (fun(data: mare.event.compact__stage, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "compact/stalled", listener: (fun(data: mare.event.compact__stalled, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "compact/start", listener: (fun(data: mare.event.compact__start, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "interaction/requested", listener: (fun(data: mare.event.interaction__requested, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "interaction/resolved", listener: (fun(data: mare.event.interaction__resolved, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "jobs/changed", listener: (fun(data: mare.event.jobs__changed, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "llm/retry", listener: (fun(data: mare.event.llm__retry, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "model/changed", listener: (fun(data: mare.event.model__changed, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "permission/changed", listener: (fun(data: mare.event.permission__changed, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "session/changed", listener: (fun(data: mare.event.session__changed, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "session/entry", listener: (fun(data: mare.event.session__entry, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "status/changed", listener: (fun(data: mare.event.status__changed, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "ui/card", listener: (fun(data: mare.event.ui__card, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "ui/print", listener: (fun(data: mare.event.ui__print, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "usage/changed", listener: (fun(data: mare.event.usage__changed, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@overload fun(self: mare.Ctx, name: "web/providers-changed", listener: (fun(data: mare.event.web__providers_changed, ev: mare.EventEnvelope): any), options?: boolean|mare.OnOptions): fun()
---@param name string
---@param listener function
---@param options? boolean|mare.OnOptions
---@return fun() dispose
function Ctx:on(name, listener, options) end
