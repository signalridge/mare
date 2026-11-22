# Lua API

The public `mare.*` functions, taken from the LuaLS definitions that ship with mare. Run `mare init` to get completion and inline documentation for all of them in your editor.

> This page is generated from the code by `scripts/gen_docs.py`. Do not edit it by hand.

## ctx

Defined in `types/mare/events.gen.lua`, `types/mare/services/ctx.lua`.

| | |
|---|---|
| `ctx:on(name, listener, options)` |  |
| `ctx:after(ms, fn)` | Run `fn` once after `ms`; cancelled when the plugin is disposed. Errors are shown in the UI. |
| `ctx:every(ms, fn)` | Run `fn` every `ms` until it returns false or the plugin is disposed. Errors are shown in the UI (the timer keeps going). |
| `ctx:spawn(fn, ...)` | Run `fn(...)` as a task of this plugin, cancelled when the plugin is disposed. |
| `ctx:get(name)` | The service `name` as this context reads it, or nil when it is not up (Cordis `get`: for a service the definition does not inject, an optional one, §14). |

## ctx.agent

Defined in `types/mare/services/agent.gen.lua`, `types/mare/services/agent.lua`.

| | |
|---|---|
| `ctx.agent:cancel(opts)` | Cancel or halt the active turn (optionally checking `turn_id` and/or clearing queued inputs) and return any removed queued items. |
| `ctx.agent:continue(opts)` | Resume an interrupted turn or run queued inputs (`steer` and `follow_up`). |
| `ctx.agent:delete_queued(input_id)` | Remove one queued input item by `input_id`. |
| `ctx.agent:get()` | Snapshot of current agent activity (`busy`, `turn_id`, `queued` count, `model`, `effort`, `activity`). |
| `ctx.agent:list_messages(opts)` | Current conversation messages visible to the model (optionally paginated by cursor and limit). |
| `ctx.agent:list_queue()` | Queued inputs in delivery order (steer items first, then follow-ups; image metadata only). |
| `ctx.agent:prompt(input, opts)` | Submit user input to the agent (queued inputs enter follow_up by default, or steer via `agent.steer`); starts a turn when idle, or handles busy state via `when_busy` (`queue` default, or `reject`). |
| `ctx.agent:steer(input, opts)` | Inject steering input into the currently running turn. |
| `ctx.agent:update_queued(input_id, opts)` | Update the content and/or lane of one queued input item. |
| `ctx.agent:wait(turn_id, opts)` | Block until the specified (or active) turn settles and return its `Turn` snapshot. |
| `ctx.agent:prepare_commit(inbox, messages, turn_id)` | Prepare one atomic session-owned inbox/message publication; external readers use list_queue(). |
| `ctx.agent:set_messages(msgs, opts)` |  |
| `ctx.agent:session_revision()` | Return an opaque provider-owned token for the current session state, synchronously and without mutation. The token must detect provider replacement and mutations of exposed nested state. |
| `ctx.agent:check_session_revision(revision)` | Return false for a stale or foreign token, synchronously and without mutation or events. |
| `ctx.agent:adopt_session(snapshot)` | Atomically install the prepared session state. Must not yield or emit events; validate all inputs and the revision token before mutating state; reject stale or foreign tokens and never leave partial changes if reporting an error. |
| `ctx.agent:set_tool_states(states)` | Restore recorded tool call states on resume: `{ [call_id] = {state, side_effect, idempotent} }`. |
| `ctx.agent:set_session_id(id)` | Bind the active session id for durable queue persistence. |
| `ctx.agent:set_queued(q)` | Restore queued inputs on session resume so they run as follow-ups. |
| `ctx.agent:interrupted()` | True when the context ends mid-turn and the loop can resume via continue(). |
| `ctx.agent:set_pending_request(rec, opts)` | Resume found a request marker without a reply (SPEC §3.6 part four): records `aborted`, counts the attempt (persisted first) and retries with the same request id — TUI automatically after a backoff, other frontends on `continue`; past `request_retries` it stays interrupted. `opts.clean`: the session was closed cleanly after the marker (no crash) — the attempt isn't counted. |
| `ctx.agent:pending_request()` | The interrupted request a resume will retry, if any. |
| `ctx.agent:append(msg, opts)` |  |
| `ctx.agent:queue_custom(msg, mode, opts)` |  |
| `ctx.agent:persist_error()` | The persistence fault (SPEC §3.6 part four): the failed session write's error, nil once the missing records were written again. |
| `ctx.agent:notify(text, opts)` | notify(text, {wake}): a notification for the model (e.g. a finished background job). While busy it joins the next step; when idle and wake = true it starts a new turn. |
| `ctx.agent:activity()` | Synchronously capture detached state without yielding, queueing or persisting partials. request retains the most recent prepared system/model/params/tools until history is replaced. source_message_count locates subsequent committed messages beyond its projected prefix. Structured messages keep tool arguments/results and visible reasoning. Streaming includes only visible text/thinking and partial tool arguments. No hidden reasoning or signatures. running_tools output_tail is capped at 200 lines / 16 KiB. extra contains plugin-owned registered snapshots; callbacks are synchronous JSON-only, detached, and may return nil. |
| `ctx.agent:step_participant(name, prepare, opts)` | Register a namespaced model-step participant. Before each model request, `prepare` stages JSON data only; one cancel-aware journal record commits all participants of the step. With `output = "transaction"`, `prepare` returns `{state, disclosures}`: 1..16 `{source, text}` or `{source, content}` (text blocks) items committed with the state as model-visible notification messages carrying `context_disclosure = {namespace, source, metadata?, state, step_id}`. `failure_policy` "required" (default) fails the step on an error; "defer" logs and continues. Removed with the returned function or when the caller is disposed. |
| `ctx.agent:step_state(name)` | A detached JSON snapshot of the last committed participant state, restored per session. |
| `ctx.agent:step_preview(name, step_id)` | The frozen candidate of the active step (`step_id` from agent/turn-start), or the committed state when `step_id` is absent; an unknown or inactive step_id returns nil, error. |
| `ctx.agent:register_activity(namespace, snapshot_fn)` | Register a namespaced synchronous JSON snapshot provider, owned by the caller ctx. Duplicate names fail. Returning nil omits that provider. Unload automatically unregisters. Providers must not yield; failures (including cycles/non-JSON data) go to extra_errors. |

## ctx.approvals

Defined in `types/mare/services/approvals.lua`.

| | |
|---|---|
| `ctx.approvals:policy()` |  |
| `ctx.approvals:revision()` |  |
| `ctx.approvals:version()` | Reload-safe incarnation plus policy/reviewer revision. |
| `ctx.approvals:delegation_services()` | Services that delegation requires even when the child changes provider configuration. |
| `ctx.approvals:review_required()` |  |
| `ctx.approvals:admit(cancel)` | Validate the selected reviewer within the configured review timeout. Admission and review share one timeout/cancellation budget when request() is used. |
| `ctx.approvals:inheritance()` | All ancestor constraints plus this session's live policy, copied for delegation. |
| `ctx.approvals:set(value)` | Persist a session override before changing the effective policy. |
| `ctx.approvals:gate(category)` |  |
| `ctx.approvals:request(category, action, policy, answer, cancel, opts)` | Apply the independent gate, selected reviewer, cancellation and audit lifecycle. |
| `ctx.approvals:register_reviewer(name, review, opts)` | Register a reviewer owned by the calling ctx; automatically withdrawn on dispose. |

## ctx.cells

Defined in `types/mare/services/cells.gen.lua`.

| | |
|---|---|
| `ctx.cells:cancel(cell_id)` | Cancel an active cell owned by this caller. |
| `ctx.cells:catalog(opts)` | Discover tools currently callable from code cells, including the MCP codemode tier. |
| `ctx.cells:list(opts)` | List cells owned by this caller. |
| `ctx.cells:reset()` | Cancel active cells owned by this caller and release caller-owned retained VM state. |
| `ctx.cells:start(code, opts)` | Start an asynchronous script cell in this caller's scope and wait up to yield_time_ms for initial output or completion. Lua callers may pass `cancel` / `wait_cancel` returning their cancel token. |
| `ctx.cells:status()` | Status of the caller's cell environment. |
| `ctx.cells:wait(cell_id, opts)` | Wait for an active or completed cell owned by this caller, consuming newly emitted output. terminate cancels the cell and waits up to 5 s. Lua callers may pass `cancel` returning their cancel token. |

## ctx.changes

Defined in `types/mare/services/extras.lua`.

| | |
|---|---|
| `ctx.changes:turns()` |  |
| `ctx.changes:diffs()` | Each turn's own before/after content, oldest first. Missing backups omit content and counts. The final change for a file uses its current on-disk content. |
| `ctx.changes:rewind(turn, opts)` |  |

## ctx.commands

Defined in `types/mare/services/commands.gen.lua`.

| | |
|---|---|
| `ctx.commands:get(name)` | Current definition data of command `name` (or alias), or nil if absent. |
| `ctx.commands:list()` | Registered non-alias slash commands, sorted by name (data only, no callbacks). |
| `ctx.commands:register(name, opts)` | Register a slash command or alias (`alias_of`) owned by the caller; remote callers must pass `replace = true` to overwrite an existing name, and releasing a registration restores any previous definition. |
| `ctx.commands:run(line, input)` | Run a slash command line; returns {result?} on success and throws a coded error on failure. |

## ctx.compact

Defined in `types/mare/services/compact.gen.lua`, `types/mare/services/session.lua`.

| | |
|---|---|
| `ctx.compact:prepare_request(request, history)` | Measure a prepared request and compact its uniquely mapped session history when needed. The budget uses the protocol-independent request and the output cap from its resolved parameter mappings; later `provider/request` changes to the output cap are not included. |
| `ctx.compact:run(instructions, opts)` | Compact the session's context now (`reason`: manual by default); `instructions` adds a focus to the summary. Returns `{status, tokens_before, tokens_after}` (or `{status = "summarized", tokens_before = 0, tokens_after = 0, summary, dropped}` with `summarize_only`). A failure raises `compact.not_compacted`. |
| `ctx.compact:register_stage(name, fn, opts)` | Add a stage or replace a built-in one (removed when the calling plugin is disposed). The order comes from the `stages` option. `fn(state) -> changed, reason`; `opts.summary`: counts as a summary stage (manual / overflow runs stop after it); set `state.stop = reason` to end the run. |
| `ctx.compact:measure()` | Current usage: the larger of the local estimate and the provider-reported usage while that still belongs to the current context version. |
| `ctx.compact:threshold(model)` | Optional extension. Tokens at which auto compaction triggers for `model` (default: the current model); nil when `auto` is off or the model's budgets are invalid. |
| `ctx.compact:cancel()` |  |
| `ctx.compact:busy()` | Optional extension: whether compaction or a branch summary is still running. |
| `ctx.compact:offload_images(opts)` | Optional extension. The offload stage on its own, for a provider's `image_limit` error (SPEC §5.5.1): images older than the most recent `opts.keep` (default `offload_keep_images`; 0 = every image) become attachment files, persisted like the stage. Returns how many were offloaded (0 = none left). |

## ctx.context

Defined in `types/mare/services/context.gen.lua`, `types/mare/services/session.lua`.

| | |
|---|---|
| `ctx.context:section(def)` | Register a prompt section (`name`, `order`, `text`, `when`, `scope`, ...); released with the caller or returned disposer. |
| `ctx.context:suppress(name)` | Hide a section by name in every scope until released; sections registered under that name later stay hidden too. |
| `ctx.context:suppress_runtime(opts)` | Hide non-required runtime sections (`runtime = true`, not `required = true`) in the matching layer until released. |
| `ctx.context:variable(name, fn)` | Register a `{{name}}` for interpolated sections (name: ^[a-z][a-z0-9_]*$) until released. |
| `ctx.context:preview(model, agent, opts)` | The prompt the live registry would build with the candidate `opts.sections` (without the caller's own sections when `opts.replace`, without the runtime sections when `opts.suppress_runtime`), through the `context/system` post-hook, and each section's place in it. Publishes nothing; a candidate that can't be built (an unknown `{{var}}`, two complete sections) raises here instead of at the next prompt. |
| `ctx.context:system_prompt(model, agent)` | The assembled prompt (cached per model and agent); raises when it can't be built. `agent` defaults to this VM's own (a sub-agent's label, nil in the main session). |
| `ctx.context:replaced()` | "system prompt replaced by &lt;source&gt; — …" while SYSTEM.md or the `system` option replaces the whole default prompt (no sandbox or untrusted-content section is sent), else nil. |
| `ctx.context:files()` |  |
| `ctx.context:skills()` |  |
| `ctx.context:skill_problems()` |  |
| `ctx.context:report()` |  |
| `ctx.context:templates()` | Prompt templates (`<config dir>/prompts/*.md`, plus `.mare/prompts/*.md` in a trusted project; option `prompt_dirs`), each registered as `/name` unless a command with that name exists (pi prompt-templates.md). |
| `ctx.context:expand_template(body, args)` | Fill a template: `$1`…, `$@` / `$ARGUMENTS`, `${1:-default}`, `${@:-default}`, `${@:N}`, `${@:N:L}`; `args` is split shell-style. |
| `ctx.context:invalidate()` |  |

## ctx.conversations

Defined in `types/mare/services/conversations.lua`.

| | |
|---|---|
| `ctx.conversations:start(opts)` |  |
| `ctx.conversations:info()` |  |
| `ctx.conversations:close()` |  |
| `ctx.conversations:cancel()` |  |
| `ctx.conversations:toggle()` |  |

## ctx.copy

Defined in `types/mare/services/extras.lua`.

| | |
|---|---|
| `ctx.copy:last(n)` | Copy the Nth-last response (default 1): a code-block picker when it has code blocks. |
| `ctx.copy:text(text, target)` | Copy text, reporting the clipboard path used; emits `copy/done`. |
| `ctx.copy:write(text, lang)` | Write text to mare-copy-&lt;time&gt;.&lt;ext&gt; in the working directory; returns the path. |
| `ctx.copy:response(n)` | Markdown source of the Nth-last response (1 = last), or nil. |
| `ctx.copy:blocks(md)` | Fenced code blocks of a Markdown text, in order. |
| `ctx.copy:align_tables(md)` | Re-pad every GFM table so its columns line up (keeps alignment markers). |

## ctx.fs

Defined in `types/mare/services/fs.gen.lua`.

| | |
|---|---|
| `ctx.fs:list(path)` | List directory entries filtered by the active sandbox read policy. |
| `ctx.fs:read(path, opts)` | Read a file as base64, bounded by active sandbox policy and optional max_bytes. |
| `ctx.fs:stat(path)` | Inspect file metadata within the active sandbox read policy. |
| `ctx.fs:watch(path)` | Watch a workspace path for policy-filtered filesystem changes (emits `fs/changed`; release via `registrations.release`). |
| `ctx.fs:write(path, data_base64, opts)` | Write base64 bytes to a file within writable sandbox roots and protected-path exclusions. |

## ctx.hooks

Defined in `types/mare/services/hooks.gen.lua`.

| | |
|---|---|
| `ctx.hooks:subscribe(event, opts)` | Subscribe `handle(event, mode, args)` to a bus event or policy decision point. Returns a registration removed on release or client disconnect. `prepend = true` inserts before earlier listeners (`prepend = false` keeps append order); `timeout_ms` requires `>= 1` and is clamped to the host policy timeout ceiling for remote callers. |

## ctx.images

Defined in `types/mare/services/extras.lua`.

| | |
|---|---|
| `ctx.images:show(content)` |  |

## ctx.jobs

Defined in `types/mare/services/agent.lua`, `types/mare/services/jobs.gen.lua`.

| | |
|---|---|
| `ctx.jobs:start(spec)` |  |
| `ctx.jobs:track(spec)` | Track anything with the mare.Job interface (sub-agents, terminals) as a job. |
| `ctx.jobs:get(id, owner)` |  |
| `ctx.jobs:write(id, data, opts)` |  |
| `ctx.jobs:background(job_id)` | Mark a job as backgrounded so completion emits a notification. |
| `ctx.jobs:cancel(job_id, reason, opts)` | Request a running job to stop (SIGTERM, then SIGKILL after kill_grace_ms). |
| `ctx.jobs:list(opts)` | Background jobs in start order, optionally filtered by owner (with optional cursor pagination). |
| `ctx.jobs:read(job_id, opts)` | Non-consumingly read job output starting at byte `offset`, with a trailing [status: ...] line. |

## ctx.kernel

Defined in `types/mare/host/kernel.lua`.

| | |
|---|---|
| `ctx.kernel:plugins()` | The plugin rows in definition order. |
| `ctx.kernel:problems()` | The current problem lines. |
| `ctx.kernel:is_builtin(name)` |  |
| `ctx.kernel:plugin_row(name)` | Plugin `name`'s row (its position in `plugins()`), 0 if it has none. Allowed while working for a peer (the position only, not the rows' origin / active / overrides). |
| `ctx.kernel:provides(name)` | Whether the caller's fiber provides `name`. |
| `ctx.kernel:reload(name)` | Reload plugin `name`, or every plugin (definitions prepared in Rust, then the tree switches). |
| `ctx.kernel:reload_barrier()` | Wait until no reload is running. |
| `ctx.kernel:reload_generation()` | The running (or latest) reload's generation: one more per plugin reload (`/reload`, `/reload <name>`) and per config row update (`/reload config`). Read inside a reload, it names that reload until its `kernel/reloaded`. |
| `ctx.kernel:session_epoch()` | The current event stream session epoch (rotates on session create/resume/fork/switch). |

## ctx.llm

Defined in `types/mare/services/llm.gen.lua`, `types/mare/services/llm.lua`.

| | |
|---|---|
| `ctx.llm:get_model(ref)` | The session's current model, or with ref any model the providers resolve (hidden ones and ids a provider serves without listing them included); never changes the selection. |
| `ctx.llm:list_models()` | Every visible model with its abilities, sorted by ref. |
| `ctx.llm:list_providers()` | Providers and their masked login state; never a secret value. |
| `ctx.llm:login(provider, opts)` | Run a provider's login. Without key the flow is interactive and needs a connected UI; Lua callers may pass their own say/ask/choose functions. |
| `ctx.llm:logout(provider)` | Remove every stored credential of a provider (revoked first where possible); kept lists the environment and config sources that cannot be removed here. |
| `ctx.llm:register_provider(opts)` | Register an LLM provider (`provider`, `default_model?`, `models?`, `replace?`) and optional remote `stream` callback; released on disposer/release or disconnect. |
| `ctx.llm:set_effort(effort, opts)` | Set the reasoning effort of the current model. target session\|global (default global) decides whether it is remembered; scope_name names an override scope; also_global updates the unscoped value as well. |
| `ctx.llm:set_model(ref, opts)` | Select a model after admitting its context budget; target session keeps the default, global (the default) also saves it. A compaction error keeps the old selection. |
| `ctx.llm:reset_session_model()` | Required lifecycle fallback for a session model that cannot be restored. |
| `ctx.llm:reset_session_effort()` | Required lifecycle fallback for a session effort that cannot be restored. |
| `ctx.llm:cancel_side_requests(session_id)` | Optional lifecycle extension: cancel auxiliary requests belonging to a session. |
| `ctx.llm:side_requests_pending(session_id)` | Optional lifecycle extension: whether auxiliary requests still belong to a session. |
| `ctx.llm:register_provider(p)` |  |
| `ctx.llm:provider_from_config(id, cfg, opts)` | Convert a user `providers.<id>` config table into a validated `mare.Provider` declaration. |
| `ctx.llm:providers()` | What each registered provider is, as data (never its functions). |
| `ctx.llm:provider_config(name)` | A provider's merged config (`mare.config.providers[name]`); may carry secrets. |
| `ctx.llm:login_io(lio)` | The login io for an interactive login: `lio` completed with the connected UI's say/ask/choose. |
| `ctx.llm:no_browser()` | Whether this frontend cannot open a browser (headless, SSH): logins pick a device flow. |
| `ctx.llm:efforts()` | The built-in effort levels, lowest first ("off" … "max"). |
| `ctx.llm:api_key_source(name, envs)` | Where a provider's API key would come from ("init.lua command", "env NAME", "auth.json", …), or nil; never the secret, never runs a command. |
| `ctx.llm:refresh_models(name, opts)` | Fetch a provider's model catalogue now (also done in the background when it is stale). |
| `ctx.llm:provider(name)` |  |
| `ctx.llm:models()` |  |
| `ctx.llm:recent()` | Recently chosen model refs, most recent first. |
| `ctx.llm:resolve(ref)` |  |
| `ctx.llm:current()` |  |
| `ctx.llm:capabilities(ref)` | Detached JSON-safe capability descriptor for `ref` (default: current model). |
| `ctx.llm:ready(model)` | Synchronous readiness of this model (default current): provider availability, route and credentials, and any refusal from request/prepare. Does not send a request or refresh auth. |
| `ctx.llm:prepare(model, opts)` | Prepare this exact model/provider through the same credential refresh and retry owner used by request/prepare, then check readiness. Never switches the selected model or uses fallback. Retryable refresh failures retain the existing bounded-backoff/cached-token behavior. Cancellation/deadline closes the provider callback scope, including an uncooperative callback. RPC prompt admission uses this same service contract; no transport-specific auth path exists. |
| `ctx.llm:effort()` |  |
| `ctx.llm:global_effort(model)` |  |
| `ctx.llm:raw_effort()` |  |
| `ctx.llm:scoped_effort(scope, model)` |  |
| `ctx.llm:clear_scope(scope, model, opts)` | Clears a scoped effort (`save ~= false` removes persisted state.json entry too; `save = false` hides it for this session only). |
| `ctx.llm:set_active_scope(scope, opts)` |  |
| `ctx.llm:active_scope()` |  |
| `ctx.llm:clamp_effort(model, effort)` |  |
| `ctx.llm:effort_options(model)` | Every effort value defined for the model (built-in levels plus options rules add). |
| `ctx.llm:define_params(rule, layer)` | Model parameters (SPEC §3.3.2 模型参数; engine in plugins/lua/llm/params.lua). A plugin's parameters and wire mappings (provider layer, or "user" for its own config); dropped when the plugin is disposed. |
| `ctx.llm:param_list(model)` | The model's parameter definitions in order ({id, name, type, list = offered values, options, default, cycleable, statusline, visible, tooltip}). |
| `ctx.llm:resolve_params(model, opts)` | Every parameter's value by layer and the unsupported-option policy. |
| `ctx.llm:apply_params(req, wire, opts)` | Writes the request's parameters into wire.body / wire.headers (providers, while building a request). |
| `ctx.llm:set_param(name, value, opts)` | Sets a parameter of the current model for this session (remembered in state.json `model_params` unless opts.save == false); an option it doesn't offer becomes the nearest. |
| `ctx.llm:cycle_param(name, dir)` | The next offered option of a `cycleable` parameter (dir +1 / -1, wrapping). |
| `ctx.llm:explain_params(ref)` | The effective parameters of a model: value, source layer, the exact wire fields, options. |
| `ctx.llm:explain_lines(ref)` |  |
| `ctx.llm:route_of(model)` | The route a model's requests take and the layer that chose it ("mare.model", `model_routes "<glob>"`, "built-in catalogue", "models.dev (&lt;protocol&gt;)", "provider default", or "provider" for a provider with one route). |
| `ctx.llm:login_api_key(name, title, lio)` |  |
| `ctx.llm:register_wire(spec)` | Registers a spec-based wire (`register_wire(spec)` or `register_wire(name, spec)`) another provider can route models over; dropped when the plugin is disposed. `spec` provides `{name?, route?, path?, auth?, config?, encode, finalize?, decoder, error?, retry?}` (`encode` and `decoder` required). `route` makes that params route known (init.lua `mare.params` rules may map it), `path` is appended to a gateway route's address, `auth` lists the key styles it sends (the default first). Declare the name in the plugin's definition too (`wires = { name }`). |
| `ctx.llm:wire(name)` | The registered wire `name` and the plugin that registered it, or nil. |
| `ctx.llm:describe_wire(name)` | The registered wire's `describe` (a copy), or nil when no plugin registers it now. |
| `ctx.llm:wire_owner(name)` | The plugin of wire `name`: the one that registered it, else the first whose definition declares it (`wires = { name }`, also while that plugin is off or failed), or nil. |
| `ctx.llm:remember_param(ref, name, value)` | Remembers a parameter value for a model in state.json `model_params`. Never from a child process. |
| `ctx.llm:note_param(model, note)` | Records an adjustment (shown in /profile, event `llm/params-adjusted`). |
| `ctx.llm:params_log()` | Recent adjustments (clamped / passed as is / on a model switch), oldest first. |
| `ctx.llm:spawn_params(model_ref)` | What a sub-agent on `model_ref` starts with in its agent layer (mare-host asks at `mare.subagent.spawn`; the spawn's `effort` and `params` go on top): this session's resolved values when it is the current model, nil for another model (that one uses its remembered values or defaults). |
| `ctx.llm:stream(req, sink)` | Retries per SPEC §8.1 (shared classifier; Retry-After over `retry_after_max_ms` fails at once; overloaded at most `overloaded_retries`; ±10% jitter; transport retries on a fresh connection); every provider gets an idle watchdog (`stream_idle_timeout_ms` × effort: high ×2, xhigh ×3, max ×4) and the same budget for response headers; SSE lines / events over `sse_max_line_bytes` / `sse_max_event_bytes` (16 MiB each) are a malformed_response. The provider sees a converted copy of the history (SPEC §5.3.1); a request that crashed mare `crash_limit` times is refused (error_kind crash_limit). `no_fallback`: never answer with `fallback_models` (the agent sets it during a persistence fault, SPEC §3.6 part four); an error `fallback_models` would have answered then carries `fallback_worthy = true`, so a caller running its own fallback order can follow it; `purpose`: reported with `llm/usage` ("agent" for the conversation's own requests, "compact", "title", …; default "other"). |
| `ctx.llm:constrain_tools(fn)` | Register a final, monotone tool declaration constraint. It is applied once per model request, after `request/build` and before executable binding: the agent's request and each fallback (a new request, rebuilt and constrained again). The retries of one request send that one snapshot, so what the model is told it may call and what its calls may execute never differ; a constraint changed meanwhile applies from the next request. Requests nothing bound (side requests) are constrained on each attempt. The callback receives request metadata and returns nil (no narrowing) or a dense list of allowed tool names; constraints intersect. Returns `remove`; the constraint also ends with the registering plugin. |
| `ctx.llm:constrain_request(req)` | Apply the registered tool declaration constraints to a request table, returning a constrained copy. |
| `ctx.llm:readiness(name, def)` | Register a request-readiness step (SPEC §3.6 part six): `order` ascending (llm 10, mcp 20, context 30: mare_lib.READY_ORDER), equal orders in registration order. `prepare(args)` runs before a prompt's first request (awaited, under `timeout_ms` when it is positive; an error stops the request); `ready(args)` votes like a policy voter (the first non-allow decision refuses). The step ends with the registering plugin, or with the returned dispose. |
| `ctx.llm:prepare_request(args)` | Run every readiness step's `prepare` in order (agent's preflight); the first error is raised. |
| `ctx.llm:request_ready(args)` | Run every readiness step's `ready` in order; the first non-allow vote, or nil. |
| `ctx.llm:classify(err, cancelled)` | The shared error classifier (SPEC §8.1, after pi utils/retry.ts): user cancel → non-retryable limits → retryable → context overflow. |
| `ctx.llm:http_error(label, resp, opts)` | An error table for a non-2xx provider response: message/code/type, Retry-After (seconds, HTTP date, retry-after-ms), x-should-retry, context overflow, 413 body too large, 401/403 auth. |
| `ctx.llm:close_response(resp)` | Close a provider response now (its connection is released at once, not at GC); a response without `close` (a transport plugin's) is left alone. |
| `ctx.llm:stream_error(label, e, opts)` | A provider's mid-stream error event as an error table classified like an HTTP error: `code`, `type`, `status` go through the same mapping (overflow, quota, rate limit, overloaded, auth). |
| `ctx.llm:transform_messages(messages, model, tools, policy)` | The history as the target model will see it (never written back): other models' thinking → text (no signatures), tool ids normalized, calls to tools no longer offered → text, images → paths when the model takes none. |
| `ctx.llm:fingerprint(req)` | The crash-guard key of a request (session, model, tail of the history). |
| `ctx.llm:invalidate_api_key(provider)` | Drop the cached key of a key helper (`api_key = {cmd=...}`): the next call runs it again. |
| `ctx.llm:complete(req)` | Non-streaming convenience: returns the assistant message. |
| `ctx.llm:supports_remote_compact(model)` | Whether compact_remote can work for `model` (default: the current model): its provider has a compaction endpoint and the model doesn't set `remote_compact = false`. |
| `ctx.llm:compact_remote(req)` | Provider-side compaction; nil, err, kind when it failed: kind "unsupported" / "server" / "transport" / "invalid" allow a local fallback, "cancelled" / "policy" stop the compaction. |
| `ctx.llm:text_of(msg)` |  |
| `ctx.llm:auth_get(key)` | `version` is reserved for the auth file format and cannot be used as a credential key. |
| `ctx.llm:auth_set(key, value, opts)` |  |
| `ctx.llm:refresh_credential(provider, key, refresh_fn, opts)` | Refresh a stored credential under the auth lock, sharing one owner per key. |
| `ctx.llm:logged_in()` | Providers with something stored in auth.json. |
| `ctx.llm:credential_sources(provider)` | Every credential present for a provider, the one in use first (never the secret). |
| `ctx.llm:active_credential(provider, env_names)` | The winning credential descriptor in unified priority (`init.lua` &gt; `auth.json` &gt; env), or nil. |
| `ctx.llm:status_lines()` | One line per provider (method, masked account, OAuth expiry) plus warnings for overridden sources. |
| `ctx.llm:auth_status(provider)` | JSON-safe masked credential status for all providers (or one provider). |
| `ctx.llm:has_auth(key)` | Whether auth.json holds a credential under `key`. Never returns the value, so status and readiness checks need no access to secrets. |
| `ctx.llm:has_credentials()` | Some provider has a usable credential (or the current model needs none). |
| `ctx.llm:alias_target(name)` | What an alias (`mare.model{ alias = ... }`, or declared by a provider via `aliases`) points at. |
| `ctx.llm:model_default(model, field)` | Default field declared for `model` via its provider's `model_defaults` globs (longest pattern wins). |
| `ctx.llm:refresh_catalog(opts)` | Refresh model lists (merged with models.dev metadata). |
| `ctx.llm:api_key(provider, env_names)` |  |
| `ctx.llm:has_api_key(provider, env_names)` |  |
| `ctx.llm:base_url(provider, default)` |  |
| `ctx.llm:model_sources(ref)` | Per-field provenance (`"user"` \| `"measured"` \| `"server"` \| `"static"` \| `"models_dev"` \| `"default"`) for debugging and `/doctor`. |
| `ctx.llm:invalidate_catalog(name)` | Invalidate in-memory catalog models for `name` (or all providers when omitted). |

## ctx.mcp

Defined in `types/mare/mcp.lua`, `types/mare/services/mcp.gen.lua`.

| | |
|---|---|
| `ctx.mcp:catalog(tier)` | Prepare/discover one exposure tier using existing lazy connection and tool registration. codemode tools are registered with nested exposure, excluded from default declarations. Use returned names in tools:definitions(model,names), then ToolContext.bind_tools(). Hidden/disabled/rejected tools are excluded; failures may return an incomplete catalog. |
| `ctx.mcp:connect(server)` | Connect one configured MCP server and return its status. |
| `ctx.mcp:get_prompt(server, name, arguments)` | Expand a prompt on a configured MCP server. |
| `ctx.mcp:list_prompts(opts)` | Prompts exposed by connected MCP servers (or one named server). |
| `ctx.mcp:list_resources(opts)` | Resources and resource templates exposed by connected MCP servers (or one named server). |
| `ctx.mcp:list_servers()` | Configured MCP servers and their current connection status (never connects). |
| `ctx.mcp:list_tools(opts)` | Tools discovered from configured MCP servers (or one named server). |
| `ctx.mcp:read_resource(server, uri)` | Read one MCP resource URI from a server. |
| `ctx.mcp:reconnect(server)` | Reconnect one configured MCP server and return its status. |

## ctx.message

Defined in `types/mare/services/message.gen.lua`, `types/mare/services/message.lua`.

| | |
|---|---|
| `ctx.message:append(opts)` | Append a custom message that enters model context while honoring display, delivery, and optional `request_id` idempotency. |
| `ctx.message:list_types()` | List currently registered custom message types in sorted name order. |
| `ctx.message:register_type(type, opts)` | Register a custom message type with optional validation and render callbacks; returns a disposer (`registration_id` over RPC). |
| `ctx.message:get_type(custom_type)` | Look up the normalized active spec for a registered custom message type. |

## ctx.permissions

Defined in `types/mare/services/agent.lua`.

| | |
|---|---|
| `ctx.permissions:request(profile, opts)` | Request structured permissions through the ordinary tool policy/approval/execution chain. |
| `ctx.permissions:grants()` | Detached snapshot of this turn's and session's grants. |
| `ctx.permissions:describe_request(call, expected)` | Describe the frozen call's structured permission request without granting it. |
| `ctx.permissions:resolve_request(call, constraints, scope, expected)` | Intersect approval constraints with the frozen request and current policy. A changed binding raises an error. Returns nil without a pending request. The resulting receipt records policy revision/generation for commit_request to recheck. |
| `ctx.permissions:commit_request(call)` | Recheck and commit the previously resolved request immediately before execution. |
| `ctx.permissions:preset()` |  |
| `ctx.permissions:set(name, opts)` | Switch preset (`confirm` asks before the first switch to full access). |
| `ctx.permissions:presets()` |  |
| `ctx.permissions:rules()` | Effective rules: init.lua `rules`, persisted ("always allow") and session rules. |
| `ctx.permissions:check(call, info)` | The vote this plugin casts for a call (for UIs and tests). |
| `ctx.permissions:rule_verdict(call, info)` | What the configured and remembered rules alone decide about a call (this agent's session-only rules aside): the host escalates a sub-agent sharing this configuration by it. |
| `ctx.permissions:describe(name)` | A preset's description (built-in or added through the `presets` option). |
| `ctx.permissions:add_rules(rules)` | Add a rule source owned by the calling plugin (removed when it is disposed). |
| `ctx.permissions:policy_revision()` |  |
| `ctx.permissions:is_partial()` |  |

## ctx.pkg

Defined in `types/mare/services/pkg.gen.lua`, `types/mare/services/pkg.lua`.

| | |
|---|---|
| `ctx.pkg:install(name, opts)` | Install missing declared git packages (`sync`); raises `pkg.failed` on error. |
| `ctx.pkg:list(kind)` | Declared/installed packages, parsed `mare-pkg.toml` manifests, and resource directories. |
| `ctx.pkg:uninstall(name, opts)` | Remove disabled or undeclared package checkouts (`clean`); raises `pkg.failed` on error. |
| `ctx.pkg:update(name, opts)` | Update declared git packages to their newest allowed revision (`upgrade`); raises `pkg.failed` on error. |
| `ctx.pkg:news()` | Show NEWS.md sections for mare / enabled extras whose version changed since last seen. |
| `ctx.pkg:choose_extras()` | Offer the optional extras, install selected packages, and return the outcome; nil when the offer is not due (answered already, or an extras.json shows extras were chosen: recorded as chosen). |

## ctx.policy

Defined in `types/mare/host/policy.lua`.

| | |
|---|---|
| `ctx.policy:voter(point, fn, opts)` | Register a voter for decision point `point`; an effect of the caller's fiber (it goes with it). The voter gets the decision's arguments (frozen) and returns nil (no objection), "allow", "deny", "ask" or a vote table (SPEC 3.2). |
| `ctx.policy:rewriter(point, fn, opts)` | Register a rewriter for rewrite point `point` (`tool/rewrite`): it gets a copy of the call with the arguments so far and returns nil (keep) or a table of new arguments. |
| `ctx.policy:decide(point, args, options)` | Decide `point` over `args`: the voters in order, the first deny stops, an error, timeout or invalid vote is a deny. Returns the folded decision `{decision, reason?, reasons, grant?, ...}`. |
| `ctx.policy:rewrite(point, call)` | Rewrite `call` through `point`'s rewriters: `{ok = true, arguments}`, or `{ok = false, reason}` (the owner of the point refuses what it was about to run). |
| `ctx.policy:epoch()` | The policy epoch: it moves when what a decision would answer may change (an approval's fingerprint). |
| `ctx.policy:has_voters(point)` | Whether any voter (rewriter) takes part in `point` now. |

## ctx.proc

Defined in `types/mare/services/proc.gen.lua`.

| | |
|---|---|
| `ctx.proc:kill(opts)` | Terminate an owned running process and its process group. |
| `ctx.proc:resize(opts)` | Resize the PTY of an owned process started with tty = true. |
| `ctx.proc:spawn(opts)` | Start a sandboxed piped or PTY child process bound to the caller lifecycle. |
| `ctx.proc:write(opts)` | Write base64 bytes to stdin or PTY of an owned process, optionally closing piped stdin. |

## ctx.query

Defined in `types/mare/services/query.gen.lua`.

| | |
|---|---|
| `ctx.query:call(operation, arguments, opts)` | Run an in-process query operation inside an ephemeral-read-only sandbox rooted at the active execution context's cwd, or at `mare.cwd` when called directly from Lua without an active `mare.exec.current()`. Lua callers may pass `cancel`, a function returning their cancel token or nil. |
| `ctx.query:providers()` | Registered query providers and the operations they serve, sorted by name. |
| `ctx.query:register(name, def)` | Register capability operations owned by this caller; removed automatically on disposal. Paginated results return next_cursor; subsequent requests receive cursor. |
| `ctx.query:supports(operation)` | Whether a registered in-process provider serves this operation. |

## ctx.review

Defined in `types/mare/services/extras.lua`.

| | |
|---|---|
| `ctx.review:run(target)` |  |
| `ctx.review:viewer(only)` |  |

## ctx.session

Defined in `types/mare/services/session.gen.lua`, `types/mare/services/session.lua`.

| | |
|---|---|
| `ctx.session:add_record(kind, data, opts)` | Append a custom plugin record outside the model message tree. |
| `ctx.session:archive(session_id)` | Archive a saved inactive session (and its child agent sessions) by id, unique prefix, or path. |
| `ctx.session:close(session_id, opts)` | Unload the active session runtime and release its lock without exiting the host. |
| `ctx.session:create(opts)` | Create a new idle session runtime (optionally named, in cwd, or idempotent by request_id). |
| `ctx.session:delete(session_id)` | Permanently delete a saved inactive session (and its child agent sessions) by id, unique prefix, or path. |
| `ctx.session:fork(opts)` | Create a new session forked from an active or saved session (optionally before an item). |
| `ctx.session:get(session_id)` | Fetch one session snapshot by id, unique prefix, or path. |
| `ctx.session:get_item(opts)` | Read one semantic item by session_id and item_id, inline or UTF-8 chunked, with optional neighbors. |
| `ctx.session:label_item(label, opts)` | Set or clear a label on a session entry (defaults to the current leaf). |
| `ctx.session:list(opts)` | List saved sessions in the index, newest first. |
| `ctx.session:list_items(opts)` | List semantic items of the open session, optionally filtered by branch, item type, or order. |
| `ctx.session:list_records(kind, opts)` | List custom plugin records of the given kind in the open session. |
| `ctx.session:load(opts)` | Load an existing session by session_id, unique prefix, name, or (for primary) path. |
| `ctx.session:rewind(opts)` | Move the active session leaf back before an item (optionally summarizing or restoring files). |
| `ctx.session:search(opts)` | Full-text and metadata search across persisted and live sessions in the active workspace. |
| `ctx.session:search_items(opts)` | Search matching semantic items inside one session under workspace policy. |
| `ctx.session:snapshot(opts)` | Create a persisted fork snapshot of an active or saved session without changing the active session target or cancelling running turns. |
| `ctx.session:snapshot_context(opts)` | Build a normalized SES-FORK context snapshot without switching or modifying the source session. |
| `ctx.session:trace(session_id)` | Trace ancestor and descendant session lineage under workspace policy. |
| `ctx.session:trace_item(opts)` | Trace the containing entry and compaction surface for one semantic item. |
| `ctx.session:unarchive(session_id)` | Restore an archived session (and its child agent sessions) by id, unique prefix, or path. |
| `ctx.session:update(name, opts)` | Rename the open session (optionally guarded by expected_revision) and return its Session snapshot. |
| `ctx.session:record(kind, data, opts)` | A plugin's own record ({type="custom", kind, data}); outside the message tree. When `opts.sync` is true, creates the session file if needed, flushes and fsyncs before returning, and refuses disabled, read-only or unstable sessions. |
| `ctx.session:records(kind, opts)` |  |
| `ctx.session:commit_step(record, messages, opts)` | Commit one model step's `agent/step-state` record and its validated context disclosure messages atomically (used by the agent's step participants). |
| `ctx.session:set_sandbox_mode(spec)` | Switch this session's sandbox policy: logged in the session, effective from the next call, restored on resume (emits `sandbox/changed {policy}`). |
| `ctx.session:add_workspace_dirs(dirs)` | Atomically validate, persist, and publish additional workspace directories (and extend `workspace-write` sandbox writable roots when active). |
| `ctx.session:set_default_sandbox_mode(spec)` | Optional permissions integration: retain the configured default policy used by a new session or by a resumed session with no sandbox/mode record. This does not change the current policy. |
| `ctx.session:info()` | `ephemeral`: `--no-session` — nothing is persisted, no resume, no crash recovery (SPEC §5.1) `readonly`: a read-only view; `unstable`: its end still moved on the re-read (SPEC §3.6) `planned`: where the file is or will be (fixed per session, before the first message); `generation`: a new opaque value whenever a session is loaded or replaced; `session_epoch`: the current event stream epoch (rotates on create/load/fork/switch); `children_dir`: directory containing this session service's agents/ tree; `resume_error`: why -c / --resume found nothing at startup (headless exits 1 on it) `crashed`: the run that last wrote this resumed session never closed it cleanly (no `{type="state", state="closed"}` after its last "running" marker, SPEC §3.6 part four) |
| `ctx.session:available()` | Whether the session store can be used now (the commands' "session" availability): false under `--no-session`, in a child agent and during a persistence fault, with the reason ("without a saved session (--no-session)", "in a child agent", ...). |
| `ctx.session:child(spec)` | A sub-session (e.g. a sub-agent conversation): `<session dir>/agents/<run_id>/<seq>-<label>.jsonl` in the normal session format, locked for writing like any session. The header records `parent_session`, `run_id`, `label`, `meta`; then `{type="state", state="running"}`, and "closed" when the handle closes (the agents list reads running / done / crashed from them). Closed when the caller is disposed. `meta` the agents list reads: `phase`, `task`, `type`. Raises an error without creating a transcript under `--no-session` or in a child agent. |
| `ctx.session:children(run_id)` | Sub-session files, newest run first. |
| `ctx.session:short_id(id)` | The shortest prefix (8+ characters) of a session id no other session in the index shares, like git's short hashes: what `-r <id>` and `/resume <id>` resolve back. |
| `ctx.session:load_transcript(path, title, opts)` | Open any session file — including one still being written — in the transcript view; refreshed live while open. |
| `ctx.session:entries(opts)` |  |
| `ctx.session:path_to(leaf)` |  |
| `ctx.session:leaf()` | The id of the entry the session continues from (nil before the first message). |
| `ctx.session:set_leaf(id)` | Move the leaf to an entry of this session (nil: before the first message). Moves only once the move is written; an unknown id is an error. |
| `ctx.session:entry_id(msg)` | The session entry id of a message in the current context (nil when unknown). |
| `ctx.session:tool_state(call, state, info, owner)` | Record one tool execution state marker for nested / sandbox orchestrators. |
| `ctx.session:id_of(msg)` | Alias for `entry_id`: the session entry id of a message in the current context. |
| `ctx.session:file_changes()` | Files edited by tools in this session (`old`/`new` content or false when absent). |
| `ctx.session:set_name(name)` | Written before it takes effect (kept for the first write when there's no file yet). |
| `ctx.session:rewind_conversation(before, opts)` | Move back to `before` (an entry id; false/nil = the start), put `text` in the input unless a draft is there, and with `summarize` carry a summary of what was left onto the new position (/rewind "files and conversation" / "summarize from here"). Refused while a turn runs. |
| `ctx.session:switching()` | True while a session switch is preparing or finishing, or after an indeterminate failure. Agent providers must reject prompt/continue and defer notification wakes during this interval. An indeterminate failure requires a new host/VM; plugin reload does not clear it. |
| `ctx.session:commit(batch, opts)` | Atomically append accepted user messages and the complete remaining identified inbox. |
| `ctx.session:append_compaction(summary, first_kept_msg, tokens_before, details, extra)` | Record a compaction entry and return the updated context. |
| `ctx.session:append_prune(map, meta)` | Record a message-content prune entry and return the updated context. |
| `ctx.session:live_snapshot()` | Detached live snapshot of the active session for step-bounded history queries. |
| `ctx.session:claim_operation(identity, cancel)` | Claim or replay one generic operation; concurrent duplicates wait on the same writer. |
| `ctx.session:release_operation(claim, reason)` | Release an uncommitted claim and wake duplicates. Never changes durable state. |
| `ctx.session:hold()` | Optional. Bind a call to the current session: switches are refused (retry) until every hold is released, so the call never acts on or reports another session. |
| `ctx.session:transition(spec, opts)` | Portable clean-context ("new") or workspace transition orchestration. Inside tools with `defer = true`, pass `cancel = tctx.run_cancel` (turn-scoped), NOT `tctx.cancel` (which expires on tool return); omitted `cancel` during an active turn also binds to turn abort. When `spec.initial` is present, its owner-bound `"pending"` record is persisted durably in the target commit before emitting `session/transition-committed`, then settled (reporting prompt/continue errors via `session/transition-failed` and retrying unsettled work safely on crash recovery) before `session/transition-finished` is emitted. |

## ctx.spill

Defined in `types/mare/services/spill.gen.lua`, `types/mare/services/spill.lua`.

| | |
|---|---|
| `ctx.spill:delete(spill_id)` | Invalidate and delete a session-owned spill object. |
| `ctx.spill:list_backends()` | Registered spill storage backends, with which one is currently selected. |
| `ctx.spill:read(spill_id, opts)` | Read a UTF-8 text page (default) or base64 byte page (`encoding = "base64"`) from a session-owned spill object. |
| `ctx.spill:register(name, backend)` | Register a named spill backend; removed automatically on disposal. |
| `ctx.spill:save(opts)` | Persist UTF-8 text (`content`) or strict padded base64 bytes (`data_base64`, max 8 MiB decoded) in the active session's spill storage. |
| `ctx.spill:save_owned(session_id, content, opts)` | Save UTF-8 recovery text under an explicit owning `session_id`. |
| `ctx.spill:save_bytes(session_id, bytes, opts)` | Save raw binary bytes under an explicit owning `session_id`. |
| `ctx.spill:read_owned(session_id, spill_id, opts)` | Read a page of UTF-8 text from `spill_id` owned by `session_id`. |
| `ctx.spill:read_bytes(session_id, spill_id, opts)` | Read raw bytes from `spill_id` owned by `session_id`. |
| `ctx.spill:delete_owned(session_id, spill_id)` | Delete a stored spill object owned by `session_id`. |

## ctx.status

Defined in `types/mare/services/status.gen.lua`.

| | |
|---|---|
| `ctx.status:get()` | The current unified agent status. |

## ctx.subagent

Defined in `types/mare/services/subagent.gen.lua`.

| | |
|---|---|
| `ctx.subagent:cancel(subagent_id)` | Request cancellation of a subagent and its descendants. |
| `ctx.subagent:drain()` | Close admission and wait for the current session's subagents and completion notices. |
| `ctx.subagent:get(subagent_id)` | Get a subagent by its subagent_id (or unique name). |
| `ctx.subagent:list(opts)` | List subagents started in this host (optionally paginated by cursor and limit). |
| `ctx.subagent:list_types()` | List current subagent type definitions in bytewise name order. |
| `ctx.subagent:register_type(definition, opts)` | Register a session-owned subagent type. Names use ASCII letters, digits, underscore, hyphen or dot; tool lists are dense, nonempty-string arrays without duplicates. |
| `ctx.subagent:start(opts)` | Start an isolated child subagent and return its subagent info. |
| `ctx.subagent:steer(subagent_id, text)` | Deliver steering input to a running subagent. |
| `ctx.subagent:wait(subagent_id, opts)` | Wait for a subagent to finish (non-consuming; timeout or cancellation does not cancel the child). |

## ctx.terminal

Defined in `types/mare/services/terminal.gen.lua`.

| | |
|---|---|
| `ctx.terminal:close(opts)` | Stop and close an owned PTY session cleanly. |
| `ctx.terminal:create(opts)` | Create an owner-bound PTY session; automatically closed when the caller context or RPC connection ends. |
| `ctx.terminal:list()` | List PTY sessions owned by the caller connection or plugin. |
| `ctx.terminal:read(opts)` | Read incremental `output_offset` or VT-paged output from an owned PTY, capped at `max_bytes` bytes. |
| `ctx.terminal:resize(opts)` | Resize an owned PTY window. |
| `ctx.terminal:send(opts)` | Send input bytes/text to an owned PTY and optionally wait for output/exit, capped at `max_bytes` bytes. |
| `ctx.terminal:signal(opts)` | Deliver a signal to the foreground process group of an owned PTY. |

## ctx.theme

Defined in `types/mare/services/theme.gen.lua`, `types/mare/services/theme.lua`.

| | |
|---|---|
| `ctx.theme:cancel_preview()` | End the current preview. |
| `ctx.theme:get()` | The active theme snapshot. |
| `ctx.theme:list()` | Installed and registered themes, sorted by name. |
| `ctx.theme:preview(theme)` | Preview a theme. Affects rendering only, never the preference; ends with its caller. |
| `ctx.theme:register(definition)` | Register a theme owned by the caller. Duplicate or invalid definitions fail without changing state; releasing the registration removes only it, and releasing the selected theme restores auto. |
| `ctx.theme:register_override(layer_id, styles)` | An owned style layer; later layers win, config.theme and explicit ui.style win over layers. Replacing a layer id keeps one layer; an older registration cannot remove its replacement. |
| `ctx.theme:select(theme, opts)` | Validate, optionally save atomically, then publish the selection. save defaults to false (process only); init.lua still wins on the next start. |
| `ctx.theme:inspect()` | Builtin, dynamic, inactive and override-only tokens. |

## ctx.tools

Defined in `types/mare/services/agent.lua`, `types/mare/services/tools.gen.lua`.

| | |
|---|---|
| `ctx.tools:register(name, def)` |  |
| `ctx.tools:shadow(name, def)` | Re-register a copy returned by get; it is revoked with its exact parent version. |
| `ctx.tools:command(def)` |  |
| `ctx.tools:get(name)` |  |
| `ctx.tools:list()` |  |
| `ctx.tools:generation()` |  |
| `ctx.tools:snippets(model)` | Prompt snippets for tools enabled for the given model, in registration order. |
| `ctx.tools:definitions(model, names)` |  |
| `ctx.tools:bind_declarations(declarations)` | Bind the declarations returned for this request. The tokens are opaque. |
| `ctx.tools:execute(call, opts)` | The one guarded entry for running a tool (SPEC §3.6 part one): `tool/rewrite` → schema check → frozen snapshot + hash → `tool/before` vote → approval bound to the snapshot → re-check (hash, cwd, policy generation, tool definition; any change restarts from the rewrite, at most 3 times) → `on_state("started")` → controlled execution. Any caller — including a replacement agent loop using this service — goes through it. `on_state` is required for persistent sessions; `--no-session` and child mode may omit it. The caller must persist the result and completed marker; replacing this Lua service or bypassing it does not enforce this pipeline. `opts.sandbox` can only narrow the voted policy. Returns the result and frozen call. Registered sensitive values are projected before voting. References require approval on every call (no remembered grants); the snapshot binds mare.projection.revision(). The frozen call carries protected_arguments and projection_version, and its parameters stay projected. Only the execute callback gets restored arguments, revalidated inside the approved sandbox after started persistence and cancellation checks. Partial output is withheld while projection is active; returned results/errors are projected. Plugins must not log/emit raw execution args. |
| `ctx.tools:edit_mode(model)` |  |
| `ctx.tools:observe(path, data)` | Read-before-edit records (SPEC §5.4): record that the agent has seen `path` now (`data` = its content when already read; a missing file is recorded as absent). Emits `fs/observed`. |
| `ctx.tools:observation(path)` |  |
| `ctx.tools:fs_guard(path, verb, tool)` | The guard edit tools run before writing: verb "edit" (must exist and have been read, unchanged since) or "write" (create; overwriting needs a read). Also dispatches the policy events `fs/edit-intent` / `fs/write-intent` {path, tool, exists, observation}. |
| `ctx.tools:fs_commit(path, content, cur, tool, opts)` | Atomic, version-checked write after fs_guard (re-compares right before writing; creates new files without clobbering; records the new version). |
| `ctx.tools:with_file_lock(paths, fn)` | Run `fn` with the in-process mutation lock of every file in `paths` (pi file-mutation-queue: keyed by realpath, taken in sorted order). Edit tools wrap guard + commit in it. |
| `ctx.tools:readonly(name)` |  |
| `ctx.tools:side_effect(name)` |  |
| `ctx.tools:disable(name)` |  |
| `ctx.tools:enable(name)` |  |
| `ctx.tools:shell_command(cmd)` |  |
| `ctx.tools:shell()` | The shell model commands default to (Windows: Git Bash; PowerShell, with `msys_blocked = true`, inside the default-tier sandbox where Git Bash cannot start — SPEC §2.2). |
| `ctx.tools:process_env()` |  |
| `ctx.tools:env_policy()` |  |
| `ctx.tools:register_executor(id, definition)` |  |
| `ctx.tools:register_search_source(definition)` | Prepare a search source before tool_search reads the deferred tool catalog; owned by the caller. |
| `ctx.tools:executor(exposure)` |  |
| `ctx.tools:touch()` | Bump the tool registry generation (e.g. after deferred tool loading changes). |
| `ctx.tools:register(name, opts)` | Register a tool owned by the caller; released on disposer/release or disconnect. Remote registrations force `unconfined = true` and dispatch `execute(args, ctx)` via `callback.call`. |

## ctx.ui

Defined in `types/mare/presentations.lua`, `types/mare/services/session.lua`, `types/mare/services/ui.gen.lua`, `types/mare/ui.lua`.

| | |
|---|---|
| `ctx.ui:markdown_presenter(language, def)` | Topmost registration for a language wins. Removing it restores the previous provider. Disposing the registering caller removes it and cancels its work. Callback results are bounded immutable snapshots. nil/invalid/error/timeout leaves original code. Opening fences keep source unless preview=true; closed blocks are scheduled once per source/profile. This service grants no permission to execute helpers: use the public guarded tools pipeline. |
| `ctx.ui:get_select_preview(select_id, index, tab)` | Evaluate the active `ui.select` preview callback for the highlighted item and tab. |
| `ctx.ui:widget(id, def)` | `render(width, max_height)`: max_height = rows the widget area may currently use. |
| `ctx.ui:status(id, def)` |  |
| `ctx.ui:invalidate(id)` |  |
| `ctx.ui:action(name, fn, opts)` | A named key action (`mare.keymap.action`), with optional default `keys`, removed when the plugin is disposed. |
| `ctx.ui:context(name, opts)` | A plugin-scoped keymap subcontext (`mare.keymap.context`), removed when the plugin is disposed. |
| `ctx.ui:card(spec)` | Emit a durable, reflowable titled markdown card in the transcript. When `spec.persist` is true, confirms owner-bound durable `session:record` persistence (`sync = true`) before pushing UI blocks or emitting `"ui/card"`; returns `nil, err` on failure. |
| `ctx.ui:renderer(kind, r)` | A renderer (`mare.ui.renderer`), removed when the plugin is disposed. |
| `ctx.ui:style(name, spec)` | Set a named style (`mare.ui.style`); the previous value returns when the plugin is disposed. |
| `ctx.ui:register_override(name, fn)` | Wrap or replace `select`, `input`, `confirm`, or `notify` (`mare.ui.override`); released on dispose. |
| `ctx.ui:notify(text, level)` |  |
| `ctx.ui:select(t)` |  |
| `ctx.ui:input(t)` |  |
| `ctx.ui:confirm(prompt, default, opts)` |  |
| `ctx.ui:overlay(title, node, opts)` |  |
| `ctx.ui:print(node)` |  |
| `ctx.ui:transcript(title, node, opts)` |  |
| `ctx.ui:transcript_title()` |  |
| `ctx.ui:transcript_close(title)` |  |
| `ctx.ui:flag(name, value)` |  |
| `ctx.ui:set_queued(n)` |  |
| `ctx.ui:set_queue_mode(mode)` |  |
| `ctx.ui:keymap()` |  |
| `ctx.ui:theme(colors)` |  |
| `ctx.ui:clear()` |  |
| `ctx.ui:exit(opts)` |  |
| `ctx.ui:exit_guard(on)` |  |
| `ctx.ui:render_text(node, width)` |  |
| `ctx.ui:working(label, detail, opts)` |  |
| `ctx.ui:width()` |  |
| `ctx.ui:editor(t)` |  |
| `ctx.ui:set_editor(text, opts)` |  |
| `ctx.ui:get_editor()` | Current raw editor input text (including leading `!`/`!!` in shell mode). |
| `ctx.ui:editor_state()` | Full editor state snapshot (`text`, `cursor`, `selection`, `empty`, `revision`). |
| `ctx.ui:editor_cursor()` | Current editor cursor position (`0-based {row, col}`, byte offset aligned to grapheme boundaries). |
| `ctx.ui:set_editor_cursor(row, col)` | Move the editor cursor to `(row, col)` (or `{row, col}`), clamped to valid grapheme boundaries, and clear selection. |
| `ctx.ui:editor_selection()` | Active editor selection `{start, end, anchor, head, text}`, or `nil` when collapsed. |
| `ctx.ui:set_editor_selection(anchor, head)` | Set `{anchor, head}` editor selection or pass `nil` to clear it. |
| `ctx.ui:editor_insert(text)` | Insert `text` at the current cursor (replacing any active selection) as an undoable edit. |
| `ctx.ui:editor_replace(range, text)` | Replace `range` (`{start, end}` or `nil` for selection/cursor) with `text` as an undoable edit. |
| `ctx.ui:editor_hint(text)` |  |
| `ctx.ui:editor_config(t)` |  |
| `ctx.ui:completion_register(spec)` | Register a completion source for `/` commands, `@` mentions, or custom triggers; withdrawn on dispose. |
| `ctx.ui:questions(t)` |  |
| `ctx.ui:handler(kind, name, opts, fn)` | An ordered handler of `input/submit` ("submit") or `key/interrupt` ("interrupt"): run in ascending `order` (ties in registration order) before ui's own routing; the first returning true handles the event (§14 ordered chains). Withdrawn with the caller. |
| `ctx.ui:call_keymap(context, key, action)` | Dispatch a key sequence or named keymap action in the session runtime. |
| `ctx.ui:cancel_markdown(document_id)` | Cancel outstanding presenter work for a Markdown document and fall back to source. |
| `ctx.ui:delete_keymap(context, key)` | Delete the topmost runtime keymap binding of a key sequence in a context. |
| `ctx.ui:delete_markdown(document_id)` | Remove a caller-owned Markdown document and cancel its pending work. |
| `ctx.ui:get_keymap(context)` | Return the runtime keymap snapshot (contexts, actions, bindings, and essential conflicts). |
| `ctx.ui:get_markdown(document_id)` | Latest rendered snapshot for a caller-owned Markdown document. |
| `ctx.ui:invalidate(component, opts)` | Invalidate a rendered widget or status segment, or update viewport dimensions and trigger resize. |
| `ctx.ui:list_markdown_presenters()` | Active fenced-code presenter registrations, sorted by language. |
| `ctx.ui:register_entry_renderer(kind, opts)` | Register a display-only custom entry renderer owned by the caller. |
| `ctx.ui:register_markdown_transform(opts)` | Register a Markdown transformer for selected message surfaces, owned by the caller. |
| `ctx.ui:render_markdown(document_id, source, opts)` | Render fenced blocks in a caller-scoped Markdown document asynchronously via registered presenters. |
| `ctx.ui:send_editor(text, opts)` | Submit the current editor buffer (or override text) to the session's agent lane. |
| `ctx.ui:set_external_editor(action, text)` | Acquire, commit, or cancel the per-session external editor lock. |
| `ctx.ui:set_keymap(context, key, action, opts)` | Bind or mask a key sequence in a context for the caller's lifetime. |
| `ctx.ui:transform_markdown(text, opts)` | Run registered Markdown transformers for a message surface. |
| `ctx.ui:update_editor(text, opts)` | Synchronize the external editor draft state and broadcast updated state to attached frontends. |
| `ctx.ui:artifact_image(artifact, opts)` | Bind a saved output image to the current session generation. Locator/digest/dimensions remain in history; reads use the same output service, with authorization and digest check. |

## ctx.usage

Defined in `types/mare/services/usage.gen.lua`.

| | |
|---|---|
| `ctx.usage:context_tokens()` | Tokens occupying the context window after the last request. |
| `ctx.usage:cost_text(format)` | Cost as text: "$0.1234", "subscription, not billed", or both. |
| `ctx.usage:get()` | Totals, context tokens and rate limits of the session in one object. |
| `ctx.usage:quota_lines()` | Subscription quota as display lines, one per window (/status, the statusline). |
| `ctx.usage:rate_limits()` | Latest subscription quota per provider (the llm/rate-limits event). |
| `ctx.usage:set_context(tokens, opts)` | Update the context token estimate and emit usage/changed; notify = false is silent. |
| `ctx.usage:totals()` | The session's totals: reset by a new session, recounted on resume. |

## ctx.web

Defined in `types/mare/services/web.gen.lua`.

| | |
|---|---|
| `ctx.web:fetch(url, opts)` | Fetch a URL using the currently selected fetch backend under active sandbox limits. |
| `ctx.web:list_providers(kind)` | Registered web backends of `kind` sorted by provider_id, each marked `selected` when active. |
| `ctx.web:register_fetch(opts)` | Register a fetch backend owned by the caller; removed on release or disconnect. |
| `ctx.web:register_search(opts)` | Register a search backend owned by the caller; removed on release or disconnect. |
| `ctx.web:search(queries, opts)` | Search the web using the currently selected search backend under active sandbox limits. |

## ctx.webserver

Defined in `types/mare/services/webserver.gen.lua`.

| | |
|---|---|
| `ctx.webserver:get()` | Status and bound endpoints of the host webserver listener. |
| `ctx.webserver:list_assets()` | Registered static asset mounts on the host webserver. |
| `ctx.webserver:list_routes()` | Registered HTTP routes on the host webserver. |
| `ctx.webserver:register_assets(dir, opts)` | Register a static asset directory served under a URL prefix on the host webserver. |
| `ctx.webserver:register_route(path, opts)` | Register a named HTTP route on the host webserver. Requests are forwarded to the caller handler. |

## mare

Defined in `types/mare.lua`, `types/mare/config.lua`, `types/mare/loader.lua`, `types/mare/profile.lua`, `types/mare/services/extras.lua`.

| | |
|---|---|
| `mare.setup(opts)` | Layers, lowest first: defaults &lt; state.json &lt; user init.lua &lt; project .mare/init.lua &lt; env `MARE_<NAME>` &lt; CLI `--set name=value`. An unknown name warns (did-you-mean); a wrong type or value is reported and keeps the default (`--strict-config` refuses to start on either); `/config` shows each value with its source and file:line. |
| `mare.plugin(name, overrides)` | Override a plugin's default config (lazy.nvim merge: tables merge recursively, lists replace). |
| `mare.config_clear(path)` | Clear one layer's override at `path` (`nil` cannot say "clear"). In a config file the value (any depth, e.g. `"plugins.web.search.engine"`) and its sources go, so the default or a later layer applies. At runtime the runtime write of a whole option (`"name"` or `"plugins.<plugin>.<option>"`) goes and the startup configuration shows through again, applied and announced like a write. Clearing what nothing set does nothing. |
| `mare.config_declared()` | Every declared plugin option, leaf by leaf (`"plugins.<plugin>.<path>"`; an object's fields are its leaves, a list, map or union is one), sorted — set or not. `/config` and `config.describe` list these. |
| `mare.config_sensitive(path)` | Hide a configuration path and all its descendants in `/config` diagnostics (for example, `plugins.myplugin.private_value`). This does not encrypt the configuration or redact arbitrary plugin output. Marks are retained during config reloads. |
| `mare.config_sensitive_paths()` |  |
| `mare.config_is_sensitive(path)` | Whether a dotted configuration path is sensitive (via `mare.config_sensitive`, `mare.options[k].sensitive`, or sensitive key/segment names such as `api_key`, `headers`, `query`). |
| `mare.config_redact(path, value)` | Redact sensitive values in a configuration value at `path`: the one redactor for every way a config value leaves (`/config`, RPC `options.get` / `config.describe`, `option/changed`). It knows every rule — `mare.config_sensitive` marks, `sensitive` in core options and in plugins' `config_schema` (at the path or a parent), key-name rules. |
| `mare.on(event, fn)` | Subscribe to a kernel event from init.lua, e.g. `mare.on("model/changed", function(e) ... end)`: a native listener (a plugin's `ctx:on`). A waterfall listener is `fn(value, ..., next)` and passes on with `next(...)`; a decision point is voted on with `mare.policy.voter`. Handlers are dropped and re-registered on `/reload config`. |
| `mare.packages(list)` | A package declaration (SPEC §3.3, lazy.nvim spec). `"owner/repo"`, `"owner/repo:subdir"` or a table; with no version field the newest semver tag is used, else the default branch. A package declared more than once is merged: the last write wins for single values and `opts` (deep merge); `dependencies` and `only` are merged; any `enabled = false` disables it (and the dependencies only it needs); a package only declared `optional = true` is dropped. |
| `mare.model(def)` | a provider with several routes (opencode-go): this model's route, above every other layer Anthropic route: replay unsigned thinking within the current tool loop (overrides the route) this model's parameters: a definition (mare.ParamDef) adds or changes one, a plain value is its default (or, with `alias`, the value the alias pins) Add a model or override fields of a built-in one. |
| `mare.params(rule)` | a route some plugin provides: a registered wire's `describe.route`, a provider's route, or one a plugin's own rules map (a third-party wire's route included); another one never matches and `/doctor` names it Model parameters and their wire mappings (SPEC §3.3.2 模型参数). Layers, low → high: built-in &lt; provider &lt; model &lt; user (init.lua; provider &lt; route &lt; family/glob &lt; one model; state.json's remembered values below init.lua's) &lt; trusted project (.mare/init.lua) &lt; agent &lt; session (/model, /effort, keys) &lt; request. Function mappings run with the trust of provider/request hooks; from project scope they can't write authorization / x-api-key. |
| `mare.provider(name, opts)` | "ENV_NAME", a literal key, or a key helper: a command whose stdout is the key (or JSON {key\|token, expires_at}); run one at a time, cached until `refresh_interval_ms` / `expires_at`, and run again after a 401 Configure a provider (endpoint / credentials). |
| `mare.config_origin()` | The currently executing config layer and its root file. An unrelated coroutine or ordinary plugin/runtime call returns {layer="runtime"}, even while init.lua yields. Host-owned, detached metadata; changing this table cannot change config provenance. |
| `mare.config_sources()` | Where each effective config value came from: `{ [key] = {layer, where?} }`. |
| `mare.config_describe(keys, opts)` | Describe configuration options and dotted paths with redacted effective/default values and provenance. |
| `mare.config_warnings()` | Config warnings (unknown names, wrong types) with file:line. |
| `mare.reload_config()` | Re-run init.lua and reload plugins whose options changed (`/reload config`). `pending`: plugins left waiting for a service nobody provides (not failures; they start when it appears). |
| `mare.reload()` | plugins started, plugins of removed packages disposed, everything else reloaded (a plugin whose new definition fails keeps the old one), packages' config() again. Also emitted as `reload/done`. |
| `mare.reload_version()` | The host's reload state as an opaque string: it changes with every config or plugin reload (and while one is running or incomplete). Compare it with an earlier value to tell whether a cached decision (e.g. a tool approval) predates a reload. `"closed"` once the host is gone. |
| `mare.log(level, msg)` | Write a log line attributed to the running plugin. |
| `mare.error(code, message, data)` | A mare.Error value to raise with `error(value, 0)`: a core code or one the service declares (`<service>.<name>`), with data its declaration describes. It keeps its fields through service proxies and mare.exec.run. |
| `mare.shared(name)` | One table per name for the life of the Lua VM, the same for every plugin and kept across plugin reloads and provider replacement: state the providers of one contract share (the session holds: `mare.shared("session.holds")`). |
| `mare.caller_site(skip)` | "file:line" of the nearest Lua caller outside the core prelude and the config API (`/config` shows where an option was set, like Neovim's `:verbose set`); `skip` skips that many more frames first (a helper names its caller's line, not its own). nil when there is none. |
| `mare.date(fmt, ms)` |  |

## mare.Service

Defined in `types/mare/host/service.lua`.

| | |
|---|---|
| `mare.Service.constructor(self, ctx, name, options)` | Construct and provide service `name` from `ctx` under its contract (admitted before anything is published; a refusal fails the providing fiber). |
| `mare.Service.new(ctx, ...)` | A new instance (`cordis.class` constructor form). |
| `mare.Service.is(value)` | Whether `value` is an instance of this class. |

## mare.activity

Defined in `types/mare/services/agent.lua`.

| | |
|---|---|
| `mare.activity.capture(provider)` | Synchronously invoke a provider and return its isolated JSON value; raises on yield, cycles, non-JSON values or resource limits. Used by activity registries, public to any plugin. |

## mare.approvals

Defined in `types/mare/services/approvals.lua`.

| | |
|---|---|
| `mare.approvals.check_human(token, binding, arguments, decision)` | Check native human evidence without consuming it. Lua cannot issue evidence. |
| `mare.approvals.consume_human(token, binding, arguments, revision, decision)` | Consume native evidence once, after matching all owner/turn/request/snapshot fields. |
| `mare.approvals.register_snapshot(binding, action)` |  |
| `mare.approvals.public_result(result)` | Project a full local result into the closed public audit DTO. No free-form reason, arguments, schema, permissions, amendment, snapshot, or receipt is exposed. |

## mare.clipboard

Defined in `types/mare/ui.lua`.

| | |
|---|---|
| `mare.clipboard.copy(text)` |  |

## mare.command

Defined in `types/mare/config.lua`.

| | |
|---|---|
| `mare.command.alias(short, target)` | `/short` runs `/target ...`. |

## mare.contracts

Defined in `types/mare/host/contracts.lua`.

| | |
|---|---|
| `mare.contracts.permitted(service, method, caller)` | Whether the explicit caller (or unrestricted host call when omitted) may call `service.method`. |
| `mare.contracts.validate(service, method, value)` | Check `value` against `service.method`'s result contract without calling anything. |

## mare.crash

Defined in `types/mare/store.lua`.

| | |
|---|---|
| `mare.crash.begin(fingerprint)` | Durably mark a request in flight (persisted before it returns); a mark a dead process left counts as one crash. The fingerprint is the stable request id (`llm` uses `"req:" .. id`). |
| `mare.crash.finish(fingerprint)` | The attempt ended normally: the entry ends (kept, evictable) and its count is cleared. |
| `mare.crash.release(fingerprint)` | The request was refused, not sent (crash limit): the entry ends (evictable) but keeps its count, so the same request stays refused and the refusal is not counted as another crash. |

## mare.crypto

Defined in `types/mare/text.lua`.

| | |
|---|---|
| `mare.crypto.sha256(s)` |  |
| `mare.crypto.random_bytes(n)` |  |
| `mare.crypto.random_hex(n)` |  |
| `mare.crypto.uuid()` |  |
| `mare.crypto.pkce()` |  |
| `mare.crypto.base64_encode(s)` |  |
| `mare.crypto.base64_decode(s)` |  |
| `mare.crypto.base64url_encode(s)` |  |
| `mare.crypto.base64url_decode(s)` |  |

## mare.env

Defined in `types/mare.lua`.

| | |
|---|---|
| `mare.env.get(name)` |  |
| `mare.env.hostname()` |  |

## mare.exec

Defined in `types/mare/proc.lua`.

| | |
|---|---|
| `mare.exec.run(ctx, fn, ...)` | Run `fn(...)` tagged with `ctx` (an outer context is never replaced: a nested run belongs to the outer call). While a session journal (`mare.store.open`) is open, a new call is admitted only on its durable start — a journal write with `ack = ctx.call_id` (SPEC §3.6); otherwise it raises `EXEC_NOT_DURABLE: <reason>` and `fn` never runs. Each ack admits once. `approval_key` names the frozen call (tools service): in a sub-agent, a call the parent approved is matched by it and escapes the inherited ceiling (SPEC §5.9 part six). lifetime="ephemeral-read-only" skips journal admission only with an explicit confined read-only sandbox blocking all network. Unknown or unsafe lifetimes fail before fn runs. |
| `mare.exec.current()` | A detached, read-only view of the calling code's context (nil outside tool calls). `denials` lists refusals so far; changing this view cannot change the active policy. |
| `mare.exec.check(op, target)` | Raise if `op` ("write"\|"read"\|"network") on `target` is refused for the calling code. |
| `mare.exec.check_mutation(operation)` | Refuse a host-state mutation inside ephemeral-read-only execution. Called before changing options or service state; filesystem/network/process operations also enforce their policies. |
| `mare.exec.refuse_unconfinable(what)` | Raise if `what` cannot be confined while a sandbox policy is active. |

## mare.flags

Defined in `types/mare/flags.lua`.

| | |
|---|---|
| `mare.flags.register(name, opts)` | Register a CLI flag (`--<name>` / `--<name>=<val>`). |
| `mare.flags.get(name)` | Read a registered CLI flag value (CLI override -&gt; default -&gt; nil; nil if unregistered). |
| `mare.flags.list()` | List all registered CLI flags and their resolved values. |

## mare.fs

Defined in `types/mare/fs.lua`.

| | |
|---|---|
| `mare.fs.resolve(p)` |  |
| `mare.fs.relative(p)` | `p` without the working directory in front when it lies below it, else `p` as given (Windows: separators, case and `\\?\` folded; canonical forms compared as a fallback). |
| `mare.fs.read(p, opts)` |  |
| `mare.fs.read_window(p, opts)` | Read a 1-based line slice of `p`, returning `{lines, total, size, hash}` or `nil, err`. |
| `mare.fs.write(p, data, opts)` | `sync_boundary`: for atomic writes, also sync ancestor entries up to this vouched durable directory. `atomic`: temp file + fsync + rename (keeps an existing file's permissions); `create_new`: fail if the path exists (with atomic: hard-linked into place, never clobbers). |
| `mare.fs.realpath(p)` | Canonical path (symlinks resolved), or the absolute path when it doesn't exist yet. |
| `mare.fs.resolve_path(path, base)` | Resolve the logical and physical forms of a path, failing if its identity is ambiguous. |
| `mare.fs.project_root()` | Current project resource root, or the session working directory when no root is present. |
| `mare.fs.compile_path_glob(pattern, base)` | Compile a separator-aware absolute or base-relative path glob. |
| `mare.fs.path_within(path, root, conservative)` |  |
| `mare.fs.exists(p)` |  |
| `mare.fs.git_dir(p)` | Return the validated Git directory of the worktree at `p` (Git's rules: a `.git` directory or gitfile naming one with a valid HEAD, objects and refs). nil when there is none or the `.git` directory is not valid (discovery goes on upward); nil, "invalid gitfile" for a `.git` file that names no valid Git directory (Git's discovery stops there: not a repository). Inside a tool call, an unreadable metadata path raises like the other fs functions. |
| `mare.fs.stat(p, opts)` |  |
| `mare.fs.identity(p)` | Stable cross-platform file identity (`dev:ino` on Unix; volume/index on Windows) when `p` exists. |
| `mare.fs.sniff(p)` | Async bounded content sniff for `p` (`binary`, `"text"`/`"empty"`/`"image"`/`"pdf"`/`"binary"`, and byte `size`). |
| `mare.fs.mkdir(p)` |  |
| `mare.fs.remove(p, recursive)` |  |
| `mare.fs.rename(a, b)` |  |
| `mare.fs.list(p, opts)` |  |
| `mare.fs.walk(dir, opts)` |  |
| `mare.fs.index(dir, opts)` | An incrementally maintained, gitignore-aware file list (the `@` completion index). |
| `mare.fs.watch(path, on_change)` | Watch `path` for policy-filtered filesystem changes, invoking `on_change({ changed_paths, truncated })`. |

## mare.http

Defined in `types/mare/net.lua`.

| | |
|---|---|
| `mare.http.request(opts)` | Failures read `transport: …` (retryable), `malformed_response: …` (an unparseable stream, including invalid UTF-8) or `aborted` (cancelled). `idle_timeout_ms`: no bytes at all for this long fails the read (heartbeat comments count as activity); `header_timeout_ms`: wait for the response headers; `fresh`: a new connection instead of a pooled one. Proxies come from HTTP(S)_PROXY / ALL_PROXY / NO_PROXY (SOCKS and PAC are a clear error); custom CAs from MARE_CA_CERTIFICATE, else SSL_CERT_FILE plus SSL_CERT_DIR (a directory of PEM / .crt files). `proxy`: this request's own HTTP(S) proxy (NO_PROXY still applies); `connect_timeout_ms`: its connect timeout (default 30 s). `sse_max_line_bytes` / `sse_max_event_bytes`: `next_event` fails with `malformed_response` once one SSE line, or one event's lines together, exceed this many bytes (default 16 MiB each). `redirect`: `"follow"` (default), `"manual"` (return 3xx without following), or `"same-origin"`. `max_redirects`: maximum redirects allowed (default 10). |
| `mare.http.retry_after(headers)` | `retry-after-ms`, or `Retry-After` in seconds or as an HTTP date, in milliseconds. |
| `mare.http.listen_once(opts)` | `ports`: the first free one is used; `on_bound(port)` runs once listening (build the redirect URL). |
| `mare.http.url_encode(s)` |  |
| `mare.http.build_url(base, query)` |  |
| `mare.http.websocket(opts)` |  |
| `mare.http.serve(opts)` | Start a loopback-only HTTP/1.1 + SSE + WebSocket server. Defaults to `127.0.0.1` and ephemeral port `0`. Rejects non-loopback `host` binds, validates `Host` against loopback names/IPs (and optional `trusted_hosts`) (DNS rebinding protection), and enforces `Sec-Fetch-Site` / `Origin` checks (rejects cross-site browser requests and WebSockets). Token authentication is mandatory by default: when `token` is omitted, uses the persisted 32-byte random runtime token (`<state>/host/token`, `0600`, rotated via `mare token rotate` for new requests/connections); pass `token = false` to explicitly disable authentication, or pass a non-empty string for a custom static token. `<state>/host/` is protected by the `fs_host_protect` sandbox capability (gated before creation/rotation unless `accept_partial = { "fs_host_protect" }` is set). Not protected by `fs_host_protect`: `danger-full-access`, disabled permissions plugin, approved unconfined escalations, custom static tokens, restricted processes launched with a raw Seatbelt profile before token creation, and pre-existing or external-process sandboxes on partial backends. Accepts `Authorization: Bearer <token>`, `x-mare-token`, or browser `GET ?token=<token>` (exchanged via `303 See Other` for an in-memory `HttpOnly; SameSite=Strict` session cookie); WebSocket upgrades also accept `?token=`. `header_read_timeout_ms` sets the HTTP header read timeout (default `30000`, at least 1) to mitigate slowloris. `ws_max_message_bytes` (default `4194304`) and `ws_max_frame_bytes` (default `1048576`) cap WebSocket sizes. `max_concurrency` and `max_connections` must be at least 1 and are clamped to Tokio's `Semaphore::MAX_PERMITS`. `close_grace_ms` sets the WebSocket close grace period in milliseconds (default `5000`, non-negative) before aborting a non-draining handler. `body_stall_ms` bounds how long a request body may stay unread while the client keeps sending, and how long a WebSocket may stay backpressured by a full, unconsumed inbound queue (default `60000`, non-negative); the connection is then cancelled and closed. Cancellation happens early when a disconnect is observable; otherwise the stall timeout is the backstop. `cancel` (optional `mare.Token`) only cancels waiting for the startup `.token.lock` (within the 5000 ms lock acquisition timeout when using the default runtime token); once `mare.http.serve` has started, cancelling it does not stop the server (call `HttpServer:close()` to shut down). |

## mare.image

Defined in `types/mare/ui.lua`.

| | |
|---|---|
| `mare.image.load(path, opts)` | Load, downscale (longest side ≤ max_dim) and encode an image file. |
| `mare.image.clipboard(opts)` |  |
| `mare.image.is_image(path)` |  |
| `mare.image.to_png(data)` | Decode base64-encoded image bytes within safety limits, downscale if oversized, and re-encode as PNG (or JPEG when large). |

## mare.json

Defined in `types/mare/text.lua`.

| | |
|---|---|
| `mare.json.encode(v, opts)` |  |
| `mare.json.decode(s)` |  |
| `mare.json.decode_unique(s)` | Decode JSON and reject duplicate object members at every depth (after key unescaping). |
| `mare.json.decode_lossless(s)` | Preserve null and empty containers from the serde_json parsed value; reject further Lua conversion loss. Raw number precision and duplicate keys may already be lost during parsing. |
| `mare.json.encode_strict(v)` | Encode a JSON value; reject functions, non-finite numbers, cycles, sparse arrays and unsupported metatables. |
| `mare.json.array(t)` |  |
| `mare.json.is_array(t)` | Whether a table carries the JSON array marker (including an empty array). |

## mare.keymap

Defined in `types/mare/keymap.lua`.

| | |
|---|---|
| `mare.keymap.set(context, key, action, opts)` | Bind a key (Neovim `vim.keymap.set`). context: "editor" (or a list of contexts). key: "&lt;C-t&gt;", "&lt;M-CR&gt;", "ctrl+t", ... `unique = true` raises when the key is already bound in that context. `when`: the binding takes the key only while these hold, otherwise the key goes on to the binding below it (then along the lookup chain). The handle undoes the binding (`handle:remove()`). Config bindings rank above plugin bindings: project above user, then first bound within a rank. `false` masks the caller's layer and all lower contexts along the chain; it accepts no `when` and ignores `unique`. |
| `mare.keymap.del(context, key)` | Remove the topmost binding of `key` in `context` in the caller's layer; the one below comes back. |
| `mare.keymap.context(name, opts)` | Declare a plugin subcontext (`name` must be `parent .. "." .. seg` with `seg` matching `^[a-z][a-z0-9_-]*$`). `handle:remove()` deletes the context, its descendants, and their bindings. |
| `mare.keymap.list()` | The topmost binding of each unmasked key in each context. |
| `mare.keymap.hint(action, context)` | The keys that trigger `action` with focus at `context` (default "editor"), ordered by source rank (project &gt; user &gt; runtime), then binding order. |
| `mare.keymap.actions()` | Registered core and Lua actions (`core = true` for core actions). |
| `mare.keymap.keys_for(action, context)` | Deprecated alias for `mare.keymap.hint(action, context or "editor")`. |
| `mare.keymap.action(name, fn, opts)` | A named Lua action, bound by name: `mare.keymap.set("editor", "<M-c>", "copy.last")`. Built-in ones: "copy.last" (copy), "agents" (/agents; bound to ← with `when = "editor_empty"`), "agents.back" / "agents.prev" / "agents.next" (Esc, Alt+←/→ in a sub-agent's view; they decline in views the agents plugin didn't open). `fn(ev)` runs as the key is handled, up to its first yield: returning exactly `false` declines (the key goes on to the binding below, then the editor), anything else takes the key; decide before waiting on anything. An error takes the key and shows a notice. The handle removes it (`ctx.ui:action` does that when the plugin is disposed). |
| `mare.keymap.remove(handle)` | Remove a specific binding returned by `set`. |
| `mare.keymap.callback(id)` | The Lua function bound under an action id (from `set`), or nil. |

## mare.loader

Defined in `types/mare/loader.lua`.

| | |
|---|---|
| `mare.loader.reset(path)` | Drop the whole cache, or one source file's entry. Returns how many entries were removed. |
| `mare.loader.prune()` | Drop entries for another mare version or a changed / missing source (also done at most daily on startup). |

## mare.lock

Defined in `types/mare/fs.lua`.

| | |
|---|---|
| `mare.lock.file(path, opts)` | Exclusive lock on `path` (created if missing); `cancel` / `timeout_ms` only end the wait. |

## mare.mcp

Defined in `types/mare/mcp.lua`.

| | |
|---|---|
| `mare.mcp.connect(spec)` |  |
| `mare.mcp.oauth_begin(url, key, opts)` |  |
| `mare.mcp.logout(key, url)` |  |
| `mare.mcp.has_credentials(key, url)` |  |
| `mare.mcp.spill(data, ext)` |  |
| `mare.mcp.log(server, level, msg)` |  |
| `mare.mcp.redact(s)` |  |

## mare.net.unix

Defined in `types/mare/net.lua`.

| | |
|---|---|
| `mare.net.unix.connect(path, opts)` |  |
| `mare.net.unix.request(path, line, opts)` | One connection, one line out, one line back; `timeout_ms` bounds the whole exchange. |
| `mare.net.unix.listen(path, handler, opts)` | Listen on a Unix socket: `handler(conn)` runs (async) once per accepted connection, so several clients can be connected at once. A stale socket file is replaced; one that still answers is refused ("already in use"). The file mode defaults to 0600. |

## mare.peers

Defined in `types/mare/net.lua`.

| | |
|---|---|
| `mare.peers.publish(namespace, fields)` | Put `fields` (JSON-serialisable, named) into this process's registry entry as `plugins.<namespace>`, replacing what that namespace held; `nil` removes it. Other namespaces and the core fields are never touched. `namespace`: lowercase letters, digits, `.`, `_`, `-` — by convention the publishing plugin's name (one owner per namespace). Written with the next registry rewrite (at most every 200 ms); kept, unwritten, while the session isn't registered. |
| `mare.peers.list()` | Registered sessions on this machine (this one included); dead ones are pruned. |
| `mare.peers.self()` | This session's entry, or nil when it isn't registered (headless/--rpc without --peer, or `peer = false`). |
| `mare.peers.dir()` | The registry directory. |
| `mare.peers.connect(target, opts)` | Open a registered peer. The caller owns the client; close it, e.g. from a ctx:effect cleanup. Clients survive session switches; each message names the session current when it is sent (`from.session_id`, self-reported; none for a message sent while the host is still starting). Default peer privileges never allow arbitrary control. No arbitrary socket path is accepted. |

## mare.pkg

Defined in `types/mare/pkg.lua`.

| | |
|---|---|
| `mare.pkg.status(opts)` |  |
| `mare.pkg.run(action, name, opts)` |  |
| `mare.pkg.install(name, opts)` | Install missing declared packages (`sync`). |
| `mare.pkg.update(name, opts)` | Update declared packages to their newest allowed revision (`upgrade`). |
| `mare.pkg.uninstall(name, opts)` | Remove disabled or undeclared package checkouts (`clean`). |
| `mare.pkg.manifest(name)` | Read `mare-pkg.toml` for an installed, enabled package. |
| `mare.pkg.extras()` | The extras catalog with `enabled` / `recommended` for this project (LazyVim extras). |
| `mare.pkg.doctor()` | `mare doctor` checks: git and its version, the lock, plugin names defined twice. |
| `mare.pkg.watched()` | Files whose change means "/reload to apply" (init.lua, extras.json, a trusted .mare/init.lua). |
| `mare.pkg.set_extra(name, on)` |  |
| `mare.pkg.fetch_catalog()` |  |
| `mare.pkg.mare_news()` |  |
| `mare.pkg.dirs(kind)` | The installed packages' `skills/`, `extensions/`, `prompts/`, `themes/` or `types/` directories (or custom paths declared in `mare-pkg.toml`, or package roots when `kind` is omitted), in load order (SPEC §3.3 part two; context reads skills and prompts, theme-default themes). Empty under `--no-user-plugins` (`mare.no_user_plugins`): no package loads, nor its content. |

## mare.plugins

Defined in `types/mare/plugins.lua`.

| | |
|---|---|
| `mare.plugins.status(name)` | The state of plugin `name`; an unknown name gives `defined = false`. |
| `mare.plugins.list()` | Every defined plugin, in definition order. |
| `mare.plugins.failures()` | What failed at startup or in the latest full /reload: plugins (also those whose definition could not be read) and config files. During a full /reload, returns the failures as they were when the reload started (a half-reloaded tree has no meaningful answer); live again when it ends, before `reload/done`. |
| `mare.plugins.declaring(field, value)` | The plugins whose definition declares `value` in `field` ("tags", "wires", or "providers"): the defined ones in definition order, then the ones turned off by the config (`enabled = false`, `plugins.preset`). Read from the definitions, so a plugin that is off or failed still counts. |
| `mare.plugins.report_problem(plugin, key, message)` | Record or replace a non-fatal declaration problem on `plugin` under `(plugin, reporter, key)`. Automatically cleared when either the target plugin or the reporter reloads or unloads. |
| `mare.plugins.clear_problem(plugin, key)` | Clear the declaration problem on `plugin` reported by the caller under `key`. |

## mare.policy

Defined in `types/mare/config.lua`.

| | |
|---|---|
| `mare.policy.voter(point, fn, opts)` | Vote on a decision point (`tool/before`, `tool/approval`, …) from init.lua, as a plugin's `ctx.policy:voter`: return nil to abstain, `"allow"`, `"ask"`, `"deny"`, or a vote table. Dropped and re-registered on `/reload config`. |

## mare.proc

Defined in `types/mare/proc.lua`.

| | |
|---|---|
| `mare.proc.shell(opts)` | Resolve the shell for commands. Unix: `shell_path`, $SHELL (bash/zsh), /bin/bash, bash, sh. Windows (pi's order): `shell_path` → %ProgramFiles%\Git\bin\bash.exe → %ProgramFiles(x86)%\Git\bin\bash.exe → bash.exe on PATH; the error lists every location checked. `model = true`: the default for model commands under the current sandbox — PowerShell inside the Windows default-tier sandbox (Git Bash cannot start there) unless `shell_path` is set. |
| `mare.proc.powershell()` | PowerShell 7 (pwsh) or Windows PowerShell with `-NoProfile -NonInteractive -ExecutionPolicy Bypass -Command`; Windows only. |
| `mare.proc.wsl_path(p)` | `C:\x\y` → `/mnt/c/x/y` (default WSL mount root only); nil for other paths. |
| `mare.proc.windows_path(p)` | `/mnt/c/x/y` → `C:\x\y`; nil outside `/mnt/<drive>`. |
| `mare.proc.alive(pid, start_time)` | Whether a process with `pid` currently exists (and matches `start_time` if both are known). |
| `mare.proc.start_time(pid)` | Start time token of `pid` (defaults to the current process), or nil when unavailable. |
| `mare.proc.spill_write(prefix, path, data, append)` | Write or append to a spill file the caller keeps: `<state>/spill/<prefix>-*.log`, the caller naming its own prefix (`[a-z0-9-]+`, e.g. "bash"). Any other path or prefix is refused. |
| `mare.proc.spill_remove(prefix, path)` | Remove a spill file the caller keeps (`<state>/spill/<prefix>-*.log`). |
| `mare.proc.env(opts)` | Scrubbed parent environment inherited by spawned children. |
| `mare.proc.spawn(opts)` |  |
| `mare.proc.run(opts)` | `sandbox_failed`/`sandbox_marker` "[sandbox: failed to start (...)]" = the sandbox itself could not start (not a denial); `sandbox_denied`/`denial`/`sandbox_marker` = the sandbox refused the command. |
| `mare.proc.manager()` | Create an owner-scoped process manager backing `proc.*`. |
| `mare.proc.start(opts)` | Start a long-running process whose output goes to a bounded ring buffer (SPEC §5.7). `spill` additionally receives the complete output. |
| `mare.proc.open(url)` |  |
| `mare.proc.which(name)` | The absolute path of an executable, or nil; starts no process (Neovim `exepath()`). A bare name is looked up in PATH (on Windows with the PATHEXT extensions, so `rg` finds `rg.exe`); a name containing a path separator is a path, relative to the working directory, and is returned only when it is an executable file. Plugins use it to offer a tool only when it is installed. |

## mare.proc.sandbox

Defined in `types/mare/proc.lua`.

| | |
|---|---|
| `mare.proc.sandbox.check(op, target, policy, cwd)` | Same rules as a sandboxed spawn. Inside a tool call core already enforces the current policy on mare.fs/proc/http/net (SPEC §3.6); this is for asking ahead. |
| `mare.proc.sandbox.policy(spec, cwd)` | Normalized policy (resolved roots), nil when the spec means unsandboxed. |
| `mare.proc.sandbox.current()` | The session's current policy (enforced inside tool calls), nil = unconfined. |
| `mare.proc.sandbox.snapshot_current()` | Capture the current session policy after enforcing the inherited ceiling, revalidating roots and omitting only roots that have disappeared. Refused inside a tool call. |
| `mare.proc.sandbox.snapshot_policy(spec)` | Normalize and capture a policy against the host workspace and inherited ceiling, without applying it. Missing roots are reported separately; other validation errors are refused. Refused inside a tool call. |
| `mare.proc.sandbox.restore_snapshot(snapshot)` | Restore a captured native snapshot through the host setter. Revalidates the policy and inherited ceiling, reporting only genuinely missing roots; bypasses replaceable Lua setters. Also accepts a normal policy spec with the same normalization as set_current. Refused inside a tool call. The returned snapshot captures the applied policy. |
| `mare.proc.sandbox.root_missing(path)` | True only for a genuinely absent root. Permission errors and invalid roots are false; callers must not silently omit them. Refused inside a tool call. |
| `mare.proc.sandbox.preflight_protection(spec, cwd)` | Check whether per-workspace protected mounts can be prepared; may briefly create an owned empty mount point. |
| `mare.proc.sandbox.generation()` | Changes whenever the current policy changes (approvals are bound to it). |
| `mare.proc.sandbox.set_current(spec, cwd)` | Replace the current policy (takes effect from the next call); errors on an invalid spec. Prefer `ctx.session:set_sandbox_mode(spec)`, which also logs it in the session. |
| `mare.proc.sandbox.intersect(a, b, cwd)` | Per-dimension intersection of two policies (nil = the current policy): each dimension keeps only what both allow. An approval answer narrows the requested policy with this. |
| `mare.proc.sandbox.within(path, roots, opts)` | Whether `path` (resolved; a dangling symlink counts as outside) lies under one of `roots`. |
| `mare.proc.sandbox.marker(level)` | "[sandbox: file access denied under &lt;level&gt; mode]" |
| `mare.proc.sandbox.msys_failure(o)` | SPEC §5.9: a sandboxed command that is an MSYS2/Cygwin program (Git Bash) and died with 0xC0000142 under a Windows mechanism: "SANDBOX_MSYS_UNSUPPORTED: …"; nil otherwise. |
| `mare.proc.sandbox.capabilities(cwd)` |  |

## mare.profile

Defined in `types/mare/profile.lua`.

| | |
|---|---|
| `mare.profile.mark(label)` | Add a point to the /profile timeline (e.g. a cache invalidation). |
| `mare.profile.report()` | The startup timeline and plugin load times. |
| `mare.profile.slow_callbacks()` | Callbacks over `slow_callback_record_ms`, newest last (128 kept). |
| `mare.profile.callback_timings(limit)` | Callback time per plugin and event, largest first. |

## mare.projection

Defined in `types/mare/text.lua`.

| | |
|---|---|
| `mare.projection.register(value)` | Register nonempty UTF-8 text; reject active duplicates and overlap with reserved references. Keep the lease alive; GC closes it. Close explicitly in a ctx:effect cleanup and on session switches. |
| `mare.projection.project(value, opts)` | Copy nested string VALUES, preserving table metatables. Cycles/depth&gt;64 and sensitive/reserved string keys fail closed. Functions/userdata are preserved opaque. Does not rewrite originals. Always returns a fresh copy. Non-UTF-8 string values fail unless opts.lossy (replace with U+FFFD, second result true when replaced) or opts.preserve_invalid (keep the bytes, projecting registered values inside their valid UTF-8 runs); the two are exclusive. Keys must be UTF-8. |
| `mare.projection.restore(value, revision)` | Restore only inside an execution context carrying a native projection_authorization, the approved approval_snapshot and matching projection_version. The capability permits only the exact projected arguments accepted by that human response, once. This is not a plaintext getter outside approved execution. Unknown/revoked/malformed references error. The tools service calls this only inside its approved execution context, after persistence and cancellation checks, then validates the restored arguments again. Custom execution services must implement equivalent approval/sandbox boundaries; this primitive alone grants no permission. |
| `mare.projection.revision()` |  |
| `mare.projection.active()` |  |
| `mare.projection.contains(value)` |  |
| `mare.projection.subscribe()` |  |
| `mare.projection.stream()` |  |

## mare.prompt

Defined in `types/mare/config.lua`.

| | |
|---|---|
| `mare.prompt.section(def)` | Add (or replace) a system-prompt section. |
| `mare.prompt.remove(name)` | Remove a system-prompt section by name (global and agent-specific variants). |

## mare.pty

Defined in `types/mare/proc.lua`.

| | |
|---|---|
| `mare.pty.capabilities()` | Discover enforced transport budgets and optional platform foreground capabilities. |
| `mare.pty.spawn(opts)` | Run a program in a pseudo-terminal (interactive tools). Per-call policy elevations are refused because their authority must not escape into later input calls. While a PTY tree is alive, sandbox policy changes raise PTY_POLICY_BUSY; close/stop terminals before switching policy. Inside a confined tool call (or with `sandbox`) the program is confined like `mare.proc`: Seatbelt / bubblewrap wrap it inside the PTY; Landlock (and bubblewrap's Unix-socket filter) apply in the terminal child before exec; on Windows the sandbox runner owns the ConPTY and bridges it. |

## mare.sandbox

Defined in `types/mare/sandbox.lua`.

| | |
|---|---|
| `mare.sandbox.complete()` | Return the opaque host-callback sentinel that ends the current sandbox run successfully. |
| `mare.sandbox.new(opts)` | Create a bounded Lua capability VM backed by a dedicated worker process. |
| `mare.sandbox.output_ledger(max_bytes)` | Create a bounded JSON output ledger with an exact `max_bytes` budget (4..16777216). |

## mare.schema

Defined in `types/mare/schema.lua`, `types/mare/text.lua`.

| | |
|---|---|
| `mare.schema.compile(schema)` | Compile an object-root JSON Schema into a reusable tool argument validator. |
| `mare.schema.compile_output(schema)` | Compile a tool output JSON Schema (or clone an existing `OutputSchema`). |
| `mare.schema.compile_value(schema)` | Canonical outputs may be any JSON type; does not relax argument-schema validation. |
| `mare.schema.redact(schema, value)` | Schema-directed removal, independent from key/pattern-based mare.text.redact. Structural JSON Schema subset: properties, additionalProperties schema, items, allOf/anyOf/oneOf. Annotate a secret node with ["x-mare-secret"]=true. Every union branch is visited conservatively; duplicate paths merge set=true. Object slots include missing ones; record/array slots include only existing entries. JSON null is set=true; Lua nil is unset. Array removals leave JSON null preserving zero-based string indexes in sidecar paths. Does not mutate input. Schema depth 64/nodes 10000; unsupported constructs (including $ref/conditionals) and malformed annotations error rather than silently exposing values. |

## mare.snapshot

Defined in `types/mare/fs.lua`.

| | |
|---|---|
| `mare.snapshot.configure(opts)` |  |
| `mare.snapshot.begin_turn(id)` |  |
| `mare.snapshot.turns()` |  |
| `mare.snapshot.content(hash)` |  |
| `mare.snapshot.restore(turn, opts)` | Restore files touched in `turn` or later to their content before it. Files changed outside mare since are `conflicts` (left alone unless `force`); links now are `refused`; trimmed backups are `missing`. |

## mare.spill

Defined in `types/mare/spill.lua`.

| | |
|---|---|
| `mare.spill.save(session_id, text, opts)` |  |
| `mare.spill.read(session_id, handle, opts)` | Bounded UTF-8 pagination (max 2000 lines/50KiB). next_byte continues a giant line exactly. |
| `mare.spill.remove(session_id, handle)` |  |
| `mare.spill.save_bytes(session_id, bytes, opts)` | Persist raw bytes (including NUL/non-UTF-8); at most 8 MiB per call. Same handles, owner checks, permission policy, cancellation cleanup and explicit remove as text save. |
| `mare.spill.read_bytes(session_id, handle, opts)` | Read a byte page without text decoding. Cursor is zero-based, beyond EOF is refused. Default limit 1 MiB, maximum 8 MiB. EOF returns empty bytes, more=false. Text read still rejects non-UTF-8; byte read works for both text and binary output. No image/MIME inference. |
| `mare.spill.new_local(opts)` | Construct an owned local backend, using the same text/binary I/O and permissions. Relative root resolves against the host session cwd, fixed at construction. cleanup_period_days defaults to 30; integer 0 disables cleanup. A one-shot background sweep removes only strictly expired managed private regular files, never follows links, preserves active directories and reports failures as warnings without blocking saves. Maintenance freezes its originating policy and optional cancellation token; it never reads a later wider global policy. Supply the operation token when constructing inside cancelable work; an available execution-context cancel token is inherited by default. Reads never start maintenance. Call dispose from the owning context's ctx:effect cleanup; cached methods then reject calls. Reconstructing the same root permits reading its surviving session-owned handles. |

## mare.state

Defined in `types/mare/state.lua`.

| | |
|---|---|
| `mare.state.read()` | The whole state (`{}` when missing); nil + error when the file is corrupt. |
| `mare.state.update(fn)` | `fn(state)` edits the table in place or returns a replacement; must not yield. Existing JSON nulls are passed as `mare.json.null` so unchanged values survive an update. |
| `mare.state.set(key, value)` | Set (nil removes) one key. |
| `mare.state.snapshot(request)` | Read one isolated private namespace under &lt;state&gt;/domains, without modifying legacy state.json. Namespace names are 1..128 ASCII letters/digits/._-, first character alphanumeric, never paths or authority. Null and empty object/array identities are preserved; malformed/unknown versions reject. No callbacks, resources or handles survive this call. Caller read restrictions still apply. |
| `mare.state.compare_exchange(request, options)` | Atomically replace a namespace at its exact revision, with temp fsync + rename + directory fsync. Conflict performs no write. Deletion requires value=mare.json.null and retains a revision tombstone. Values are strict JSON; functions, arbitrary userdata/metatables, cycles and unsafe numbers reject. Ephemeral-read-only mutation and deny_read contexts reject; no namespace grants permissions. Cancellation/drop during lock wait or before publication rejects; the final check after temp fsync admits the irreversible publication phase (CAS visibility linearizes at rename). After it, cancellation cannot promise rollback. unknown_state means publication may have happened: reread/reopen and reconcile before continuing, never pretend the old value is intact. Plugin unload aborts the owner future; the worker retains only detached JSON and a child cancel token. |

## mare.status

Defined in `types/mare/events.lua`.

| | |
|---|---|
| `mare.status.hook(def)` | Run a command when the unified state changes ("status"), on session start/resume/fork/switch ("session") and on exit ("exit", awaited with a timeout). The state goes to stdin as JSON and into MARE_STATE, MARE_MESSAGE, MARE_SESSION_ID, MARE_SESSION_PATH, MARE_CWD, MARE_SESSION_MODEL. "status" runs are coalesced (at most one per throttle_ms, latest state wins) and skipped when state and message are unchanged; a run is killed after timeout_ms; failures are only logged. |

## mare.store

Defined in `types/mare/store.lua`.

| | |
|---|---|
| `mare.store.open(path, opts)` | Open a session for writing (SPEC §3.6): a non-blocking flock on `<path>.lock` (re-checked against the inode at that path) first, then strict validation of the current format — all under the lock. Unsupported versions are refused unchanged. Fails with "session locked by another process", "session is already open in this process" (a second open here is refused until the first handle is closed) or "session file is corrupt" (file untouched). A torn final entry is cut before the first append. With a resume checkpoint in the session index (length + mtime), only the part after it is validated when it still holds — an optimization that assumes only mare appends; `mare doctor` parses every session in full. Appends are plain writes; `sync = true` (semantic boundaries) fsyncs, and a failed write or fsync truncates back to before it. `append_batch` writes several entries at once; `checkpoint()` records a checkpoint (also done on close); `close()` invalidates the handle immediately. An active snapshot read retains the session lock until that read and any deferred cleanup finish. `existing = true` (resume): a missing file fails with "session file not found" and nothing is created — a stale path never becomes a new, headerless session. The first ordinary handle becomes the active journal; after opening another ordinary handle, `activate()` selects it when the session switches. Switching or closing the active journal discards its pending acknowledgements; with ordinary handles open but none active, the gate refuses calls. Open unrelated/child transcripts with `auxiliary = true`: they neither activate nor gate execution and cannot acknowledge a call. On the active journal, `append(entry, { ack = call_id })` (also supported by `append_batch`) requires a matching entry with `type = "tool_state"`, `state = "started"`, and `call_id = call_id`; it implies `sync`. The host admits that call into `mare.exec.run` once after the write and fsync succeed. `defer_activation = true` opens an ordinary journal without activating it, even when it is the first. `create_new = true` refuses an existing path and creates atomically. |
| `mare.store.read_bound(path, lenient)` | Read a path-bound snapshot (optionally lenient), retaining the identity of the observed source rather than reopening it after selection. Refused inside a tool call. |
| `mare.store.read_fork_snapshot(path, expected_id)` | Read a strict fork snapshot independent of the source writer/lock, optionally requiring the observed session header identity. Refused inside a tool call. |
| `mare.store.read_snapshot(file, revision)` | Read through an independently opened handle verified against the locked writer. An optional revision must belong to this handle and still match its stamp/generation. The native read retains the session lock through deferred cleanup. Refused in tool calls. |
| `mare.store.read_tail_snapshot(file)` | Capture a stable tail and revision from the same locked writer observation. A subsequent full read can use its revision to reject source mutation. Refused inside a tool call. |
| `mare.store.snapshot_matches(file, revision)` | Check both the exact handle identity and its current journal generation/file stamp. A revision from another file returns false. Refused inside a tool call. |
| `mare.store.reserve_staging_attachments(path)` | Exclusively reserve the attachment directory for an unpublished session path. The stage owns cleanup until its owner and every pending write release it. Refused in tool calls and ephemeral read-only sessions. No existing directory is reused or overwritten. |
| `mare.store.read_attachment(journal, name, max_bytes)` | Read a session attachment constrained to `<session>.attachments/` without following directory or file symlinks, bounded by `max_bytes` and verified against its SHA-256 name. |
| `mare.store.read(path, opts)` | Read all entries, lock-free, up to the end as of the call; an unterminated final entry (still being written, or torn) never counts. Strict: any other unparseable line is an error ("session file is corrupt"). `lenient = true` (read-only views of a damaged file) skips bad lines and returns how many. Never migrates or rewrites the file. The file is stat'ed (inode, length, mtime) before and after; if it changed it is read once more — `stable = false` means it still changed, so the result may be incomplete. |
| `mare.store.list(dir)` |  |
| `mare.store.files(path)` | Every file of a session: the session file, its lock file, migration backup, attachments, snapshot journal and sub-agent sessions (`<dir>/agents/<run>/` naming it as parent). |
| `mare.store.delete(path)` | Delete a session and everything in `files(path)` under its lock: refused ("session locked by another process" / "already open in this process") while it is open. The index is the caller's: `index_append({id = id, path = path, deleted = true})` (never rebuild it). |
| `mare.store.dir(cwd)` |  |
| `mare.store.read_from_compaction(path)` | Reverse read back to the latest compaction (and the message it keeps from). Strict and read-only like `read`. |
| `mare.store.read_tail(path, n)` |  |
| `mare.store.search(path, query)` |  |
| `mare.store.index_append(entry)` | After appending to a session file, bring its index row up to date with the file: every field is derived from the file (a catch-up parses only what was appended), `cwd` records where a live writer runs. The row moves to the top when it gained messages; a `name`, `label` or `archive` entry changes its column only. `{id, path, deleted = true}`: the session was deleted, drop its row (and its sub-agents'). Multi-process safe. |
| `mare.store.index_read(opts)` | Sessions from the index, newest first (by `seq`); built from the session files on first use. When the index can't be opened the session files are scanned instead (slower, logged). `scope`: "all" (default), "cwd" (`cwd`, default `mare.cwd`), "project" (the same `project_root`); `archived`: false (default), true, "any"; `kind`: "session" (default: main sessions and forks), "main", "fork", "agent", "any"; `nonempty`: only sessions with messages; `id`, `id_prefix`, `parent`: exact filters; `limit`, `offset`: one page. Returns the page and how many rows match in all. |
| `mare.store.index_warn_unsupported(paths)` |  |
| `mare.store.index_reconcile()` | Make the index agree with the session files: unchanged files are only stat'ed, changed ones caught up, unknown ones added, rows of deleted files dropped (the session plugin runs it in the background at startup). |
| `mare.store.index_rebuild()` | Re-derive every row from the session files in one transaction (order and resume checkpoints kept). Returns the row count. |
| `mare.store.index_notice()` | Why the index had to be rebuilt in this process (a damaged file or a schema version change), once; nil when it wasn't or the reason was handed out. |
| `mare.store.file_contains(path, query)` |  |
| `mare.store.project_items(entries)` | Project session journal entries to message and tool-call items; control records are omitted. |
| `mare.store.search_sessions(opts, execution)` | Cwd-scoped policy-bound history, ONLY in tool execution context. Cwd comes from the call. Directory and each candidate must satisfy frozen read policy; denied metadata is omitted. No host index. Native session/agents-run containers only, never attachments or links. At most 10000 readable files/directories, nesting 32; headers &lt;=64 KiB. Selected raw snapshots &lt;=32 MiB total / 8 MiB each. Exceeding a budget is QUERY_BUDGET_EXCEEDED, never silent omission. Session/time filters run on authorized headers first, so a narrowed retry can fit the budget. Message text literal FTS5 phrase (unicode61), 1..512 chars (or title_query); query syntax remains inert data. Match-count descending, text-length ascending, time descending, stable id/seq tiebreaks; each session returns its strongest event. Pages default to 20 results. Opaque cursor binds corpus generation, query and filters; any observed corpus change rejects old cursors as stale. incomplete marks skipped sources. |
| `mare.store.search_events(opts, execution)` | Same authority/bounds/generation as search_sessions; all matching events in one session. seq is the zero-based position in the strict complete-entry snapshot (header is zero). text_offset is a Unicode character offset in the original flattened message text. |
| `mare.store.search_items(opts, execution)` | Search semantic message and tool-call items in one session under the same history policy. |
| `mare.store.read_event(opts, execution)` | Exact raw event at an opaque event_id from a hit, plus bounded neighbor summaries. before/after each 0..10. Single event &gt;64 KiB is refused inline (QUERY_EVENT_TOO_LARGE); pass offset/max_bytes for UTF-8 bounded chunked reads. Generation changes reject old event ids; missing/other-cwd/unreadable targets share errors. Does not load or switch sessions. No child-agent traversal. No persistent query cache. |
| `mare.store.read_item(opts, execution)` | Read a semantic item in one authorized session; event tokens are not item IDs. |
| `mare.store.trace_item(opts, execution)` | Trace the journal surface of a semantic item using its session-scoped ID. |
| `mare.store.trace_session(opts, execution)` | Genuine persisted/live lineage from authorized V2 header.parent_session, never directory inference. Only visible headers enter the projection. An unavailable parent is an anonymous boundary, no hidden parent id/title/path. complete describes the known parent chain, not a global corpus. Max 1000 nodes / descendant depth 32; over-budget/cycles/source changes fail explicitly. |
| `mare.store.trace_event(opts, execution)` | Event surface projection and lineage trace (compaction replacement chains, branch summaries, tool call/result links) for one event by event_id or (session_id, seq). |

## mare.stream

Defined in `types/mare/stream.lua`.

| | |
|---|---|
| `mare.stream.buffer()` |  |
| `mare.stream.coalescer()` |  |

## mare.subagent

Defined in `types/mare/subagent.lua`.

| | |
|---|---|
| `mare.subagent.spawn(opts)` | Run an independent agent loop in a new VM + thread. Root config `agents.max_active` (default 16) bounds all live descendant threads, including startup/shutdown; `agents.max_depth` (default 4) bounds edges from the root (zero disables children). Descendants cannot override these limits. Admission errors contain `agent_capacity_limit`, `agent_depth_limit`, or `agent_tree_closed`. cancel() cancels this child and its descendants. Host shutdown closes admission and waits for all descendant cleanup; cancellation is cooperative, not forced OS-thread termination. The sub-agent's prompt (SPEC §5.5, its VM's agent layer): `persona` replaces the identity (interpolated), `sections` adds or shadows sections ({name, order, text, tag?, raw?, interpolate?, complete?}, text a string) for this sub-agent only, `system` is the whole prompt (verbatim). `params` are the sub-agent's model-parameter selections (its agent layer, above its config and below its own session): on the parent's current model it starts with the parent session's values, `effort` = `params.effort`, `params` wins. The parent's parameter rules (`mare.params{}`, `mare.model{ params = }`) reach it with their Lua functions. In a saved, writable parent session, the host creates and writes a child transcript and assigns its identity. This is a message transcript, not a recoverable tool-state journal: child mode retains its no durable-start/ack gate and no crash-recovery semantics. `run_id` and `seq` are optional grouping metadata, not binding credentials. An ephemeral or read-only parent does not record a child transcript. A direct tool call against an as-yet-unsaved writable parent fails; an ordinary agent turn saves the parent before it starts its tools. |
| `mare.subagent.drain_session()` | Close admission for the current session and wait for its children and lifecycle events. |
| `mare.subagent.tool_allowed(name)` | Whether the host's inherited tool ceiling permits this tool name. |
| `mare.subagent.list()` | List subagents spawned by the current parent session. |
| `mare.subagent.get(id)` | Get a subagent by subagent_id or unique name in the current parent session. |
| `mare.subagent.wait(id, opts)` | Wait for a subagent to finish (non-consuming; timeout/cancel does not cancel the child). |
| `mare.subagent.steer(id, text)` | Steer a running subagent. |
| `mare.subagent.cancel(id)` | Cancel a subagent by subagent_id or name. |
| `mare.subagent.identity(id)` | A host-owned binding in the current parent session. For display association only. |
| `mare.subagent.uncarried(value)` | What of a config value would not reach a sub-agent's VM: "&lt;function site&gt;: &lt;reason&gt;" for each function inside it that can't be carried (it captures a userdata, a thread or a built-in the globals don't reach). `mare doctor` uses it for the parameter rules. |
| `mare.subagent.take_rule(token)` | The sub-agent rule the parent's approval dialog showed and the user chose to remember, once, by the `rule_token` of its `pipeline/approval-decided` event (the permissions plugin persists it). |
| `mare.subagent.rule_lift(call, info)` | In a sub-agent sharing its parent's permission configuration (the tools service calls it): lift the inherited ceiling for this allowed call when the parent's rules allow it too. |
| `mare.subagent.permission_lift(call)` | Apply host-owned scoped grants to a frozen call's ceiling. No caller-supplied grant is trusted. |
| `mare.subagent.permission_commit(call, permissions, scope)` | Commit the intersection of a pending host approval and the effective permissions. No matching pending approval means no grant; turn/session lifetime remains host-owned. |

## mare.task

Defined in `types/mare/task.lua`.

| | |
|---|---|
| `mare.task.spawn(fn, ...)` |  |
| `mare.task.sleep(ms, cancel)` |  |
| `mare.task.channel(capacity)` |  |
| `mare.task.token()` |  |
| `mare.task.select(...)` | Run functions concurrently; abort losing branches and wait for their Lua tasks to finish before returning the first branch's index and results. Cancelling select requests abort of every branch. A losing branch's cancellation or closing error does not replace the winner. Synchronous code and closing hooks can delay cleanup; separately spawned tasks, blocking work, processes and remote side effects may continue after the Lua task ends. |
| `mare.task.timeout(ms, fn, ...)` | On timeout, closes the callback's Lua scope before returning false, including in a tool context. Independently spawned work and blocking operations can still outlive the callback. |
| `mare.task.now()` |  |
| `mare.task.call_sync(fn, ...)` | Synchronous call in the same execution context; yielding is an error. |
| `mare.task.publish(fn, ...)` | Host-only synchronous publication. A thrown error or yield poisons readiness before returning. Does not roll back callbacks/IO; prepare everything before publishing. |
| `mare.task.fail_session(reason)` | Host-only unrecoverable publication diagnostic; blocks future admission until rebuilt. |
| `mare.task.session_error()` | Current unrecoverable session publication diagnostic, or nil when healthy. |
| `mare.task.spawn_completion(ctx, fn)` | Start a completion task owned by ctx. Registration failure poisons the Host synchronously. Refused in tool contexts, including full-access/inherited tools. |
| `mare.task.clock()` |  |
| `mare.task.id()` | Identifier of the running async task, or nil outside a Tokio task. |
| `mare.task.is_token(value)` |  |
| `mare.task.yield()` |  |

## mare.test

Defined in `types/mare/test.lua`.

| | |
|---|---|
| `mare.test.describe(name, fn)` | Group related spec cases under a named suite (may be nested). |
| `mare.test.it(name, fn)` | Define a single spec test case. Cases within the same spec file share an isolated file-level Lua environment (use `before_each` / `after_each` to reset shared state). |
| `mare.test.before_each(fn)` | Register a hook that runs before each test case in the current suite and its nested suites. |
| `mare.test.after_each(fn)` | Register a hook that runs after each test case in the current suite and its nested suites. |

## mare.test.expect

Defined in `types/mare/test.lua`.

| | |
|---|---|
| `mare.test.expect.eq(actual, expected, msg)` | Assert that `actual` equals `expected` (deep structural equality for tables). |
| `mare.test.expect.ne(actual, unexpected, msg)` | Assert that `actual` does not equal `unexpected` (deep structural equality for tables). |
| `mare.test.expect.truthy(value, msg)` | Assert that `value` is truthy (neither `nil` nor `false`). |
| `mare.test.expect.falsy(value, msg)` | Assert that `value` is falsy (`nil` or `false`). |
| `mare.test.expect.error(fn, pattern, msg)` | Assert that calling `fn` raises an error, optionally matching Lua pattern `pattern`. |
| `mare.test.expect.match(str, pattern, msg)` | Assert that string `str` matches Lua pattern `pattern`. |
| `mare.test.expect.snapshot(value, name)` | Assert that `value` matches the stored snapshot beside the spec file (`snapshots/<spec_stem>__<name>.snap`). When `name` is omitted, it is derived from the current test case name. |

## mare.text

Defined in `types/mare/text.lua`.

| | |
|---|---|
| `mare.text.redact(value)` | Redact credential-looking strings and sensitive keys in tables recursively. |
| `mare.text.regex(pattern)` |  |
| `mare.text.truncate(s, opts)` |  |
| `mare.text.cut(s, n, opts)` | The first (`keep = "head"`, default) or last `n` units of `s`, never splitting a UTF-8 sequence. `unit = "bytes"` (default): at most `n` bytes, the cut moved inward to a character boundary; `unit = "chars"`: `n` code points (raw bytes when `s` isn't valid UTF-8). |
| `mare.text.tokens(s)` | The one token estimate (compaction, /context, providers): a string is bytes / 4; a table is its JSON size with each inline image counted as `image_tokens`, not its base64 payload. |
| `mare.text.yaml(s)` | Parse the first document of a YAML 1.2 stream (yaml-rust2) into Lua values. |
| `mare.text.frontmatter(text)` | A leading `---` YAML block (SKILL.md, prompt templates). BOM and CRLF are normalised; a block that isn't valid YAML is read as `key: value` lines and `warning` says why. |
| `mare.text.width(s)` |  |
| `mare.text.trunc_width(s, w)` |  |
| `mare.text.sanitize(s)` |  |
| `mare.text.fuzzy(query, items, limit)` |  |
| `mare.text.replace(content, old, new, all)` |  |
| `mare.text.patch_paths(patch)` | Parse patch paths without opening any of the named files. |
| `mare.text.apply_patch(patch, opts)` |  |
| `mare.text.diff(old, new, opts)` | Unified diff of two texts (`context` lines around each hunk, default 3; `a/<path>` and `b/<path>` headers), with the added and removed line counts (as `diff_stats`) and the longer side's line count (`ui.Diff{unified=, lines=}`) from the same diff. |
| `mare.text.diff_stats(old, new)` |  |
| `mare.text.split_lines(s, from, to)` | Lines of `s` (`\n` or `\r\n` ends one; a final line break adds no empty line) and their count. With `from` only lines from..to (1-based, inclusive, `to` default the last) are returned, so a window of a big text builds only its own strings; `total` counts all. |
| `mare.text.is_utf8(s)` | Whether `s` is valid UTF-8 (what strict `utf8.len` accepts), checked in Rust. |
| `mare.text.shell_split(cmd)` | POSIX-shell word splitting (nil when quoting is malformed) and whether the command uses compound syntax outside quotes (`;` `&` `\|` `<` `>` newline, `$(…)`, backticks). Command rules must never match a compound command by its first words. |
| `mare.text.shell_parse(cmd, opts)` | Parse a shell command into plain-word segments joined by `&&` `\|\|` `;` `\|` (SPEC §5.9 part five). `analyzable = false` (with `reason`) for substitutions, expansions, subshells, redirections other than fixed sinks (`/dev/null`, `2>&1`), `eval`, nested shells beyond one `bash -c '…'` level, syntax errors, unknown syntax or an exhausted budget. `script` is the inner script of a `bash -lc '…'` / `pwsh -Command '…'` wrapper. PowerShell uses a conservative lexer (plain words, `\|`, `;` only). `safe_sinks`: extra fixed redirect targets that keep a command analyzable (e.g. "/dev/stderr"). Each segment's `unwrapped` is for conservative denial/prompt matching, never allow rules. `literal_paths` contains only statically identifiable argv words; it is not a complete inventory of the paths a script can access. |
| `mare.text.dangerous(cmd, opts)` | Built-in dangerous-command rules (Codex command_safety; SPEC §5.9 part 5.5): the rule a command hits ("forced_rm": rm -f/--force or find -delete anywhere, through sudo/env/trap/ bash -c/heredocs/command/exec/nohup/timeout/xargs/find -exec; a script too long to parse or with a syntax error falls back to a plain word scan, so it fails closed; "windows_force_delete": Remove-Item -Force, del /f, rd /s /q — on Windows or for PowerShell), or nil; plus every literal command in the script (argv lists) so plugins can add their own. |
| `mare.text.retain(s, opts)` | UTF-8 safe head/tail preview; suffix is kept intact inside both budgets. Errors if it cannot fit. |
| `mare.text.decode(bytes, charset, opts)` | Strictly decode at most 5 MB using a declared WHATWG charset (default UTF-8). Unknown charsets and malformed sequences raise an error; no replacement characters. |
| `mare.text.html_to_markdown(html, opts)` | Convert HTML on a worker thread, skipping script/style/head/template/noscript and embedded content. Parsed hidden/aria-hidden, hidden inputs and inline display/visibility remove their subtrees. External stylesheets/computed CSS are not evaluated. Hidden/template nodes still count toward work limits. max_tags bounds parse complexity (100000); DOM traversal checks max_nodes (50000) and max_depth (128) before recursive conversion. Ordinary wide pages are supported. Input and output ceilings are 5 MB and 1 MB; truncation preserves UTF-8. |

## mare.time

Defined in `types/mare/time.lua`.

| | |
|---|---|
| `mare.time.query(query)` | Synchronous, deterministic, bounded queries. Instants are integer epoch milliseconds in years 0001..9999; explicit local instants reject gaps/folds. Calendar/Cron/RRULE recurrence skips gaps and chooses earlier folds. Exhausted next_ms is mare.json.null (JSON null), never false or zero. RRULE is the bounded two-line DTSTART/RRULE profile: six frequencies, COUNT &lt;=1000, one BYSECOND, &lt;=10080 candidates per period, &lt;=31 effective BYSETPOS selectors; unsupported/duplicate fields, invalid combinations and unsafe integers reject. normalize applies the stricter new-rule authoring profile; next/resolve retain supported historical ineffective BYSETPOS rules. Cron normalization preserves the Vixie star flag. Errors return nil, diagnostic; no work is scheduled. No resource handles to dispose. Synchronous bounded calculation does not accept a cancellation token or yield mid-query. |

## mare.tool

Defined in `types/mare/config.lua`.

| | |
|---|---|
| `mare.tool.command(def)` | Register a tool that runs a command template (SPEC §5.6). |
| `mare.tool.describe(name, text)` | Override the model-facing description of a tool. |

## mare.tools

Defined in `types/mare/config.lua`.

| | |
|---|---|
| `mare.tools.disable(names)` |  |

## mare.webserver

Defined in `types/mare/webserver.lua`.

| | |
|---|---|
| `mare.webserver.get()` |  |
| `mare.webserver.list_routes()` |  |
| `mare.webserver.list_assets()` |  |
| `mare.webserver.register_route(owner_name, path, opts)` |  |
| `mare.webserver.register_assets(owner_name, dir, opts)` |  |

## mare.workspace

Defined in `types/mare/workspace.lua`.

| | |
|---|---|
| `mare.workspace.dirs()` | Return the active workspace directories (primary root first). |
| `mare.workspace.add(dir)` | Add a workspace directory (resolved via `mare.fs.resolve`); returns true if newly added. |
| `mare.workspace.remove(dir)` | Remove an added workspace directory (the primary root cannot be removed). |
| `mare.workspace.contains(p)` | Whether path `p` lies inside any active workspace directory. |
