---@meta _
-- LuaLS definitions: the session, status, context, commands, compact, usage and ui services, and the system-prompt section (split out of the former types/mare/services.lua; entry: types/mare.lua)

---@class mare.SessionService
local SessionService = {}
--- A plugin's own record ({type="custom", kind, data}); outside the message tree.
--- When `opts.sync` is true, creates the session file if needed, flushes and fsyncs before
--- returning, and refuses disabled, read-only or unstable sessions.
---@async
---@param kind string
---@param data table
---@param opts? {id?: string, persist?: boolean, sync?: boolean, session_id?: string, generation?: string}
---@return boolean|nil, string? err
function SessionService:record(kind, data, opts) end
---@param kind string
---@param opts? {current?: boolean, session_id?: string, generation?: string} Filter to events anchored on the current branch (including root events).
---@return table[]|nil, string? err
function SessionService:records(kind, opts) end
--- Commit one model step's `agent/step-state` record and its validated context disclosure
--- messages atomically (used by the agent's step participants).
---@async
---@param record {version: integer, id: string, turn_id: string, step: integer, states: table}
---@param messages mare.Message[]
---@param opts {persist: boolean, cancel: mare.Token, session_id: string, generation: string}
---@return boolean|nil, string? err
function SessionService:commit_step(record, messages, opts) end
--- Switch this session's sandbox policy: logged in the session, effective from the next call,
--- restored on resume (emits `sandbox/changed {policy}`).
---@param spec mare.SandboxSpec|nil
---@return mare.SandboxPolicy|nil
function SessionService:set_sandbox_mode(spec) end
--- Optional permissions integration: retain the configured default policy used by a new session
--- or by a resumed session with no sandbox/mode record. This does not change the current policy.
---@param spec mare.SandboxSpec|false
function SessionService:set_default_sandbox_mode(spec) end
--- `ephemeral`: `--no-session` — nothing is persisted, no resume, no crash recovery (SPEC §5.1)
--- `readonly`: a read-only view; `unstable`: its end still moved on the re-read (SPEC §3.6)
--- `planned`: where the file is or will be (fixed per session, before the first message);
--- `generation`: a new opaque value whenever a session is loaded or replaced;
--- `children_dir`: directory containing this session service's agents/ tree;
--- `resume_error`: why -c / --resume found nothing at startup (headless exits 1 on it)
--- `crashed`: the run that last wrote this resumed session never closed it cleanly (no
--- `{type="state", state="closed"}` after its last "running" marker, SPEC §3.6 part four)
---@return {id: string, generation: string, children_dir?: string, path?: string, planned?: string, name?: string, leaf?: string, count: integer, ephemeral?: boolean, readonly?: boolean, unstable?: boolean, resume_error?: string, crashed?: boolean}
function SessionService:info() end
--- Whether the session store can be used now (the commands' "session" availability): false
--- under `--no-session`, in a child agent and during a persistence fault, with the reason
--- ("without a saved session (--no-session)", "in a child agent", ...).
---@return boolean available
---@return string|nil why
function SessionService:available() end
--- A sub-session (e.g. a sub-agent conversation): `<session dir>/agents/<run_id>/<seq>-<label>.jsonl`
--- in the normal session format, locked for writing like any session. The header records
--- `parent_session`, `run_id`, `label`, `meta`; then `{type="state", state="running"}`, and
--- "closed" when the handle closes (the agents list reads running / done / crashed from them).
--- Closed when the caller is disposed. `meta` the agents list reads: `phase`, `task`, `type`.
--- Raises an error without creating a transcript under `--no-session` or in a child agent.
---@param spec {run_id: string, seq?: integer, label?: string, meta?: table}
---@return {path: string, id: string, append: fun(entry: table, opts?: {sync?: boolean}), close: fun()}
function SessionService:child(spec) end
--- Sub-session files, newest run first.
---@param run_id? string
---@return {path: string, run_id: string, name: string}[]
function SessionService:children(run_id) end
--- The shortest prefix (8+ characters) of a session id no other session in the index shares,
--- like git's short hashes: what `-r <id>` and `/resume <id>` resolve back.
---@param id string
---@return string
function SessionService:short_id(id) end
--- Open any session file — including one still being written — in the transcript view;
--- refreshed live while open.
---@param path string
---@param title? string
---@param opts? {keys?: {action: string|string[], label: string}[]} the header's own keys (`ui.transcript`)
function SessionService:open_transcript(path, title, opts) end
---@param opts? {expand?: boolean}
---@return table[]
function SessionService:entries(opts) end
---@param leaf? string
---@return table[]
function SessionService:path_to(leaf) end
--- The id of the entry the session continues from (nil before the first message).
---@return string|nil
function SessionService:leaf() end
---@async
---@param path string
function SessionService:load(path) end
function SessionService:new() end
--- Move the leaf to an entry of this session (nil: before the first message). Moves only once
--- the move is written; an unknown id is an error.
---@param id string|nil
---@return table[]|nil context, string? err
function SessionService:set_leaf(id) end
--- Written before it takes effect (kept for the first write when there's no file yet).
---@param name string
---@return boolean|nil ok, string? err
function SessionService:set_name(name) end
--- Rename the current session (or another session via `opts.session`) and return its identity/version/leaf.
---@param name string
---@param opts? {session?: string}
---@return {id?: string, generation?: string, path?: string, name?: string, leaf?: string}|nil, string? err
function SessionService:rename(name, opts) end
--- Set or clear a label on `opts.target` (default: current leaf) and return updated version/leaf metadata.
---@param label string
---@param opts? {target?: string}
---@return {id?: string, generation?: string, path?: string, leaf?: string, target?: string, label?: string}|nil, string? err
function SessionService:label(label, opts) end
--- Archive the current session (switching to a new one) or another session via `opts.session`.
---@param opts? {session?: string}
---@return {archived_id?: string, archived_path?: string, id?: string, generation?: string, path?: string, leaf?: string, partial?: boolean, failed_children?: {id?: string, path?: string, error: string}[]}|nil, string? err
function SessionService:archive(opts) end
--- Unarchive a session by id (prefix) or path.
---@param session string
---@return {id?: string, path?: string, archived: boolean, partial?: boolean, failed_children?: {id?: string, path?: string, error: string}[]}|nil, string? err
function SessionService:unarchive(session) end
--- Delete a session by id (prefix) or path (default: current session, switching to a new one first).
---@param session? string
---@return {deleted_id?: string, deleted_path?: string, id?: string, generation?: string, path?: string, leaf?: string}|nil, string? err
function SessionService:delete(session) end
--- Rewind the conversation to `before` (entry id or nil/false for start) and return updated version/leaf metadata.
---@param before string|false|nil
---@param opts? {text?: string, summarize?: boolean}
---@return {id?: string, generation?: string, path?: string, name?: string, leaf?: string}|nil, string? err, {rewound?: boolean, id?: string, generation?: string, path?: string, name?: string, leaf?: string, summarizeError?: string}? detail
function SessionService:rewind(before, opts) end
--- New session with the path before `before_id` (or the whole current path with `keep_all`),
--- with the copied entries' labels, prunes, model record and the sandbox mode. `opts.id` /
--- `opts.name`: the new session's id and name (--fork-session --session-id / --name).
---@param before_id? string
---@param keep_all? boolean
---@param opts? {id?: string, name?: string}
function SessionService:fork(before_id, keep_all, opts) end
--- Move back to `before` (an entry id; false/nil = the start), put `text` in the input unless a
--- draft is there, and with `summarize` carry a summary of what was left onto the new position
--- (/rewind "files and conversation" / "summarize from here"). Refused while a turn runs.
---@param before string|false|nil
---@param opts? {text?: string, summarize?: boolean}
---@return boolean|nil ok, string? err, {rewound?: boolean, leaf?: string, summarize_error?: string}? detail
function SessionService:rewind_conversation(before, opts) end
---@param opts? { all?: boolean, archived?: boolean, limit?: integer }
---@return table[]
function SessionService:list(opts) end

--- `status` service (built-in `status` plugin, SPEC §5.10): the unified agent state. Replaceable
--- as a whole; a replacement provides the same method.
---@class mare.StatusService
local StatusService = {}
--- The current state.
---@return mare.Status
function StatusService:get() end

---@class mare.ContextService
local ContextService = {}
---@param def mare.PromptSection
---@return fun() release idempotent: withdraws this section (also when the caller is disposed)
function ContextService:section(def) end
--- Hide the optional runtime-context sections (`runtime = true` and not `required = true`) in the
--- matching layer until the release is called or the caller is disposed; permissions and the
--- sandbox are unchanged.
---@param opts? {scope?: "global"|"user"|"agent", agent?: string}
---@return fun() release idempotent
function ContextService:suppress_runtime(opts) end
--- The prompt the live registry would build with the candidate `opts.sections` (without the
--- caller's own sections when `opts.replace`, without the runtime sections when
--- `opts.suppress_runtime`), through the `context/system` post-hook, and each section's place in
--- it. Publishes nothing; a candidate that can't be built (an unknown `{{var}}`, two complete
--- sections) raises here instead of at the next prompt.
---@param model? mare.Model
---@param agent? string
---@param opts? {sections?: mare.PromptSection[], replace?: boolean, suppress_runtime?: boolean}
---@return mare.PromptPreview
function ContextService:preview(model, agent, opts) end
--- Hide a section by name in every scope (global and agent-specific) until the caller is
--- disposed; sections registered under that name later stay hidden too.
---@param name string
function ContextService:remove(name) end
--- A `{{name}}` for interpolated sections (name: ^[a-z][a-z0-9_]*$), withdrawn when the caller is
--- disposed; registered twice is an error. Built in: model, provider, cwd, os, shell.
---@param name string
---@param fn fun(info: {agent?: string, model?: table, scope: string}): any
function ContextService:variable(name, fn) end
--- The assembled prompt (cached per model and agent); raises when it can't be built.
--- `agent` defaults to this VM's own (a sub-agent's label, nil in the main session).
---@param model? mare.Model
---@param agent? string
---@return string
function ContextService:system_prompt(model, agent) end
--- "system prompt replaced by <source> — …" while SYSTEM.md or the `system` option replaces the
--- whole default prompt (no sandbox or untrusted-content section is sent), else nil.
---@return string?
function ContextService:replaced() end
---@return {path: string, content: string}[]
function ContextService:files() end
---@return {name: string, description: string, path: string}[]
function ContextService:skills() end
--- Prompt templates (`<config dir>/prompts/*.md`, plus `.mare/prompts/*.md` in a trusted
--- project; option `prompt_dirs`), each registered as `/name` unless a command with that name
--- exists (pi prompt-templates.md).
---@return {name: string, path: string}[]
function ContextService:templates() end
--- Fill a template: `$1`…, `$@` / `$ARGUMENTS`, `${1:-default}`, `${@:-default}`, `${@:N}`,
--- `${@:N:L}`; `args` is split shell-style.
---@param body string
---@param args? string
---@return string
function ContextService:expand_template(body, args) end
function ContextService:invalidate() end

---@alias mare.CommandAvailability "always"|"idle"|"session"|"main"

---@class mare.CommandDefinition
---@field name? string populated by registration
---@field description? string
---@field run fun(args: string): any
---@field complete? fun(prefix: string): table[]
---@field local_only? boolean
---@field availability? mare.CommandAvailability|mare.CommandAvailability[]
---@field args? string
---@field auto_execute? boolean
---@field alias_of? string target command name for an alias

---@class mare.CommandsService
local CommandsService = {}
---@param name string
---@param def {description?: string, run: fun(args: string), complete?: (fun(prefix: string): table[]), local_only?: boolean, availability?: mare.CommandAvailability|mare.CommandAvailability[], args?: string, auto_execute?: boolean}
---`availability` (Codex `available_during_task`, Kimi idle-only): one condition or a list, all of which must hold (default "always"):
---"idle" refuses the command while a turn runs; "session" needs the session store (refused under `--no-session`, in a child agent
---and while session writes are failing — the built-in /resume /retry /undo /fork /clone /label /continue /tree); "main" refuses it
---in a child agent. A refused command shows a notice ("/resume isn't available without a saved session (--no-session)") and is
---dimmed in completion. Arguments arrive trimmed
---`local_only`: only from the terminal UI's own input (e.g. /lua); RPC `command.run` and peer connections refuse it
function CommandsService:register(name, def) end
---@param line string
---@return boolean local_only
function CommandsService:local_only(line) end
--- Register an alias: `/name` runs `/target`; aliases are hidden from /help listings and completion.
---@param name string
---@param target string
function CommandsService:alias(name, target) end
---@param line string "/name args"
---@return boolean handled, {ok: boolean, message?: string, result?: any}|nil result
function CommandsService:run(line) end
---@return table[]
function CommandsService:list() end
--- Current registered definition, or nil. This is the same definition identity returned
--- by list; use run for command invocation so availability and input handling apply.
---@param name string
---@return mare.CommandDefinition|nil
function CommandsService:get(name) end

--- Staged compaction (SPEC §5.5.1): stages from `stages` (default prune, offload, remote, local),
--- re-measured after each; auto runs stop once below the threshold, manual / overflow runs stop
--- after the first summary stage that succeeds; a cancel, policy refusal or persistence failure
--- stops at once. The local summary is incremental (previous summary + newer messages); a request
--- that is still too long drops the oldest tool call/result units (recorded, never the previous
--- summary). Threshold: min(0.8 × window, window − output reserve − headroom_tokens); a model whose
--- budget is ≤ 0 is a configuration error (run returns it).
---@class mare.CompactService
local CompactService = {}
---@async
---@param instructions? string extra focus for the summary
--- With `summarize_only`, summarize the given messages without changing the live context; the
--- result includes the number of oldest protocol units dropped to fit the summary budget.
---@param opts? {cancel?: any, reason?: "auto"|"overflow"|"manual", summarize_only?: boolean, messages?: table[]}
---@return boolean|string|nil result, string|{dropped: integer}|nil details, string|nil kind
function CompactService:run(instructions, opts) end
--- Add a stage or replace a built-in one (removed when the calling plugin is disposed). The order
--- comes from the `stages` option. `fn(state) -> changed, reason`; `opts.summary`: counts as a
--- summary stage (manual / overflow runs stop after it); set `state.stop = reason` to end the run.
---@param name string
---@param fn async fun(state: table): boolean, string|nil
---@param opts? {summary?: boolean}
function CompactService:register_stage(name, fn, opts) end
--- Current usage: the larger of the local estimate and the provider-reported usage while that still
--- belongs to the current context version.
---@return integer
function CompactService:measure() end
--- Optional extension. Tokens at which auto compaction triggers for `model` (default: the current model); nil when
--- `auto` is off or the model's budgets are invalid.
---@param model? mare.Model
---@return integer|nil
function CompactService:threshold(model) end
function CompactService:abort() end
--- Optional extension: whether compaction or a branch summary is still running.
---@return boolean
function CompactService:busy() end
--- Optional extension. The offload stage on its own, for a provider's `image_limit` error (SPEC §5.5.1): images older
--- than the most recent `opts.keep` (default `offload_keep_images`; 0 = every image) become
--- attachment files, persisted like the stage. Returns how many were offloaded (0 = none left).
---@param opts? {keep?: integer}
---@return integer|nil count, string|nil err
function CompactService:offload_images(opts) end

---@class mare.UsageService
local UsageService = {}

---@class mare.UiService
local UiService = {}
---@param id string
--- `render(width, max_height)`: max_height = rows the widget area may currently use.
---@param def {slot?: "above-editor"|"below-editor", order?: integer, render: fun(width: integer, max_height: integer): mare.Node}
function UiService:widget(id, def) end
---@param id string
---@param def {align?: "left"|"right", order?: integer, render: fun(width: integer): mare.Node}
function UiService:status(id, def) end
---@param id string
function UiService:invalidate(id) end
---@param key string
---@param fn fun()
---@param desc? string
function UiService:key(key, fn, desc) end
--- A named key action (`mare.keymap.action`), removed when the plugin is disposed.
---@param name string
---@param fn fun(ev: {key?: string, context?: mare.KeyContext}): boolean?
---@param opts? {desc?: string, contexts?: mare.KeyContext[]}
function UiService:action(name, fn, opts) end
--- A plugin-scoped keymap subcontext (`mare.keymap.context`), removed when the plugin is disposed.
---@param name string
---@param opts {parent: mare.KeyContext}
---@return {name: string, remove: fun(self?)}
function UiService:context(name, opts) end
--- Emit a durable, reflowable titled markdown card in the transcript.
--- When `spec.persist` is true, confirms owner-bound durable `session:record` persistence
--- (`sync = true`) before pushing UI blocks or emitting `"ui/card"`; returns `nil, err` on failure.
---@param spec {title: string, markdown: string, kind?: string, id?: string, persist?: boolean, after_entry_id?: string, meta?: table}
---@return integer|boolean|nil, string? error
function UiService:card(spec) end
--- A renderer (`mare.ui.renderer`), removed when the plugin is disposed.
---@param kind string "tool:<name>", "message:user", "message:assistant", "message:thinking"
---@param r mare.Renderer
function UiService:renderer(kind, r) end
--- Set a named style (`mare.ui.style`); the previous value returns when the plugin is disposed.
---@param name mare.StyleName
---@param spec mare.Style|string
function UiService:style(name, spec) end
---@param text string
---@param level? "info"|"success"|"warning"|"error"
function UiService:notify(text, level) end
---@async
---@param t table
---@return integer|nil index, (integer|string)|nil tab_or_error, string|nil key, string|nil filter
function UiService:select(t) end
---@async
---@param t table
---@return string|nil, string? error
function UiService:input(t) end
---@async
---@param prompt string|table
---@param default? boolean
---@param opts? table
---@return boolean|nil, string? error
function UiService:confirm(prompt, default, opts) end
---@param title string
---@param node mare.Node
function UiService:overlay(title, node) end
---@param node mare.Node
function UiService:print(node) end
---@param title string
---@param node mare.Node
---@param opts? {keys?: {action: string|string[], label: string}[]}
function UiService:transcript(title, node, opts) end
---@return string|nil
function UiService:transcript_title() end
---@param title? string
function UiService:transcript_close(title) end
---@param name string
---@param value boolean
function UiService:flag(name, value) end
---@param n integer
function UiService:set_queued(n) end
---@param mode integer
function UiService:set_queue_mode(mode) end
---@return table<string, string>
function UiService:keymap() end
---@param colors table<string, string>
function UiService:theme(colors) end
function UiService:clear() end
---@param opts? {force?: boolean}
function UiService:exit(opts) end
---@param on boolean
function UiService:exit_guard(on) end
---@param node mare.Node
---@param width? integer
---@return string
function UiService:render_text(node, width) end
---@param label string|nil
---@param detail? string
---@param opts? {background?: boolean}
function UiService:working(label, detail, opts) end
---@return integer
function UiService:width() end
---@async
---@param t {title?: string, prefill?: string, cancel?: mare.Token}
---@return string|nil, string? error
function UiService:editor(t) end
---@param text string
---@param opts? {keep_draft?: boolean, prepend?: boolean, images?: table[], image_markers?: {text:string,offset:integer}[]}
function UiService:set_editor(text, opts) end
---@param text string
function UiService:editor_hint(text) end
---@param t {prompt?: string, placeholder?: string, busy_placeholder?: string, border?: string, shell?: table|false}
function UiService:editor_config(t) end
---@async
---@param t {title?: string, questions: mare.UiQuestionItem[], cancel?: mare.Token}
---@return mare.UiQuestionsResult|nil, string? error
function UiService:questions(t) end
---@param kind string
---@param r mare.EntryRenderer|fun(entry: table, opts: {expanded: boolean}): mare.Node
---@return fun() remove
function UiService:entry_renderer(kind, r) end
---@param fn mare.MarkdownTransformer
---@param opts? {message_types?: mare.MarkdownMessageType[]}
---@return fun() remove
function UiService:markdown_transform(fn, opts) end
--- An ordered handler of `input/submit` ("submit") or `key/interrupt` ("interrupt"): run in ascending
--- `order` (ties in registration order) before ui's own routing; the first returning true handles
--- the event (§14 ordered chains). Withdrawn with the caller.
---@param kind "submit"|"interrupt"
---@param name string
---@param opts {order: number}
---@param fn fun(ev: table): boolean?
---@return fun() remove
function UiService:handler(kind, name, opts, fn) end
---@param text string
---@param context? mare.MarkdownTransformContext
---@return string
function UiService:transform_markdown(text, context) end
-- context service: the system-prompt section registry (dsh-style, SPEC §5.5). Each plugin
-- registers its own sections; they are withdrawn when it is disposed. Layers, farthest first:
-- global (plugins), user (`scope = "user"`: mare.prompt.section), agent (a sub-agent's own,
-- `scope = "agent"`; `agent = "<name>"` for one named agent). A name registered twice in one
-- layer is an error; a nearer layer shadows a farther one. Sections are sorted by (order, tag).
-- Legacy names: "preamble" is "persona", "addendum" is "persona_suffix" (same tags).
---@class mare.PromptSection
---@field name string unique per layer
---@field order? number lower first (default 500); 0–999 stable general sections, 1000–9999 plugin sections, >= 10000 runtime facts
---@field text string|fun(model: table, info: {agent?: string, model?: table, scope: string}): string|nil nil or "" skips the section
---@field tag? string the XML tag the model sees (default: name)
---@field when? fun(model: table): boolean
---@field scope? "global"|"user"|"agent" the layer (default global)
---@field agent? string only for the agent of this name (agent layer)
---@field complete? boolean this section is the whole prompt; two active complete sections fail the assembly
---@field raw? boolean don't wrap in <tag> tags
---@field interpolate? boolean default true: `{{var}}` replaced strictly (an unknown or malformed variable, or one without a value, fails the assembly: the request is "not sent"); file, user and third-party text uses false
---@field runtime? boolean a runtime-context section (cwd, environment, …): `suppress_runtime` can hide it
---@field required? boolean a runtime section `suppress_runtime` leaves in place

---@class mare.PromptPreviewSection
---@field name string
---@field tag string
---@field order number
---@field layer "global"|"user"|"agent"
---@field owner string
---@field complete boolean
---@field raw boolean
---@field runtime boolean
---@field required boolean
---@field candidate boolean one of the preview's `opts.sections`
---@field active boolean
---@field preserved boolean whether its rendered text survived the `context/system` post-hook
---@field shadowed_by? {name: string, layer: "global"|"user"|"agent", owner: string}
---@field status "active"|"shadowed"|"removed"|"suppressed"|"inactive"|"preempted_by_complete"

---@class mare.PromptPreview
---@field text string the prompt after the `context/system` post-hook (a complete section's own text)
---@field complete? string the active complete section's name
---@field runtime_suppressed boolean
---@field sections mare.PromptPreviewSection[]

--- True while a session switch is preparing or finishing, or after an indeterminate failure.
--- Agent providers must reject prompt/continue and defer notification wakes during this interval.
--- An indeterminate failure requires a new host/VM; plugin reload does not clear it.
---@return boolean
function SessionService:switching() end

--- Atomically append accepted user messages and the complete remaining identified inbox.
---@param batch {version:1,messages:table[],inbox:{steer:table[],follow:table[]}}
---@param opts? {cancel?:mare.Token,session_id?:string,generation?:string,turn_id?:string}
---@return {messages:table[],inbox:table}|nil, string? error
function SessionService:commit(batch, opts) end

--- Record a compaction entry and return the updated context.
---@param summary string
---@param first_kept_msg? mare.Message
---@param tokens_before integer
---@param details? table
---@param extra? {method?: string, range?: mare.Message[], tokens_after?: integer, preserved?: table[], remote?: table, projections?: table<mare.Message, any>, model?: mare.Model, validate?: (fun(): boolean), publish?: fun(new: mare.Message[])}
---@return mare.Message[]|nil, string? error
function SessionService:append_compaction(summary, first_kept_msg, tokens_before, details, extra) end

--- Record a message-content prune entry and return the updated context.
---@param map table<mare.Message, any>
---@param meta? {method?: string, tokens_before?: integer, tokens_after?: integer, model?: mare.Model, validate?: (fun(): boolean), publish?: fun(new: mare.Message[])}
---@return mare.Message[]|nil, string? error
function SessionService:append_prune(map, meta) end

--- Detached live snapshot of the active session for step-bounded history queries.
---@return {path: string, entries: table[], step_boundary?: integer}|nil
function SessionService:live_snapshot() end

---@class mare.OperationIdentity
---@field request_id string Stable caller identity, independent of the transport request id.
---@field kind string Host-assigned operation kind; never an authorization grant.
---@field fingerprint string Canonical input SHA256.
---@field session_id? string Expected actual session owner.
---@field generation? string Expected actual owner generation.

---@class mare.OperationReceipt: mare.OperationIdentity
---@field version 1
---@field session_id string
---@field result table Complete detached semantic result.

---@class mare.OperationClaim
---@field status "claimed"|"replayed"
---@field request_id? string
---@field session_id? string
---@field generation? string
---@field claim_id? string Lifecycle correlation only, not an authorization token.
---@field receipt? mare.OperationReceipt

--- Claim or replay one generic operation; concurrent duplicates wait on the same writer.
---@async
---@param identity mare.OperationIdentity
---@param cancel mare.Token Actual caller cancellation, not a client JSON field.
---@return mare.OperationClaim|nil, string? error
function SessionService:claim_operation(identity, cancel) end
--- Release an uncommitted claim and wake duplicates. Never changes durable state.
---@param claim mare.OperationClaim
---@param reason? string
---@return boolean released
function SessionService:release_operation(claim, reason) end
--- Optional. Bind a call to the current session: switches are refused (retry) until every
--- hold is released, so the call never acts on or reports another session.
---@return fun() release idempotent
function SessionService:hold() end

---@class mare.SessionTransitionSource
---@field session_id string
---@field generation string

---@class mare.SessionTransitionSpec
---@field mode? "new"|"workspace"
---@field data? {cwd?:string,carry?:boolean}
---@field cwd? string
---@field carry? boolean
---@field records? {kind:string,data:any,scope?:"session"|"branch"}[]
---@field messages? mare.Message[]
---@field initial? {kind:"input",content:string|table[],source?:string,input_context?:any}|{kind:"continue",opts?:table}

--- Portable clean-context ("new") or workspace transition orchestration.
--- Inside tools with `defer = true`, pass `cancel = tctx.run_cancel` (turn-scoped), NOT `tctx.cancel`
--- (which expires on tool return); omitted `cancel` during an active turn also binds to turn abort.
--- When `spec.initial` is present, its owner-bound `"pending"` record is persisted durably in the
--- target commit before emitting `session/transition-committed`, then settled (reporting prompt/continue
--- errors via `session/transition-failed` and retrying unsettled work safely on crash recovery) before
--- `session/transition-finished` is emitted.
---@param spec mare.SessionTransitionSpec
---@param opts {session_id:string,generation:string,cancel?:mare.Token,defer?:boolean}
---@return {status:"applied"|"deferred"|"queued"|"indeterminate"|"stale"|"rejected",id?:string,mode?:string,source?:mare.SessionTransitionSource,target?:mare.SessionTransitionSource,initial_status?:"settled",turn_id?:string,error?:string}
function SessionService:transition(spec, opts) end
