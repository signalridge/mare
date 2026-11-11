---@meta
-- LuaLS type definitions for the mare plugin API (Lua 5.5).
-- Point your editor at this directory (see .luarc.json).

---@alias mare.Color string  Theme slot ("accent", "muted", "dim", "error", ...) or "#rrggbb"

---@class mare.Style
---@field fg? mare.Color
---@field bg? mare.Color
---@field bold? boolean
---@field dim? boolean
---@field italic? boolean
---@field underline? boolean
---@field strike? boolean
---@field reverse? boolean

---@alias mare.StyleName string Named style, e.g. "MareToolName", "MareDim", "MareDiffAdd", "MareAccent"

---@class mare.Span
---@field type "span"
---@field text string
---@field style? mare.Style|mare.Color
local Span = {}
---@param c mare.Color
---@return mare.Span
function Span:fg(c) end
---@param c mare.Color
---@return mare.Span
function Span:bg(c) end
---@return mare.Span
function Span:bold() end
---@return mare.Span
function Span:dim() end
---@return mare.Span
function Span:italic() end
---@return mare.Span
function Span:underline() end
---@return mare.Span
function Span:strike() end
---@return mare.Span
function Span:reverse() end
--- An OSC 8 hyperlink (http/https only) where the terminal supports them.
---@param url string
---@return mare.Span
function Span:link(url) end
---@param s mare.Style
---@return mare.Span
function Span:with_style(s) end
--- Use a named style (Neovim highlight-group style).
---@param name mare.StyleName
---@return mare.Span
function Span:hl(name) end

---@class mare.Line : mare.Span
---@field type "line"
---@field spans (mare.Span|string)[]
local Line = {}
---@param indent? (mare.Span|string)[]
---@return mare.Line
function Line:wrapped(indent) end
---@param c mare.Color
---@return mare.Line
function Line:filled(c) end
---@param x mare.Span|string
---@return mare.Line
function Line:push(x) end

---@alias mare.Node mare.Line|mare.Span|table|string|nil

-- ---------------------------------------------------------------------------
-- ui (component constructors + UI commands); also available as global `ui`
-- ---------------------------------------------------------------------------

---@class mare.ui
ui = {}

---@param text any
---@param style? mare.Style|mare.Color
---@return mare.Span
function ui.Span(text, style) end
---@param spans (mare.Span|string)[]|string
---@return mare.Line
function ui.Line(spans) end
--- Word-wrapped line; continuation lines get `indent`.
---@param x mare.Line|string
---@param indent? (mare.Span|string)[]
---@return mare.Node
function ui.Paragraph(x, indent) end
---@param items mare.Node[]
---@return mare.Node
function ui.Lines(items) end
ui.List = ui.Lines
---@param text string
---@return mare.Node
function ui.Markdown(text) end
---@param code string
---@param lang? string
---@return mare.Node
function ui.Code(code, lang) end
---@param t {old?: string, new?: string, path?: string, unified?: string}
---@return mare.Node
function ui.Diff(t) end
---@param first (mare.Span|string)[]|string
---@param child mare.Node
---@param rest? (mare.Span|string)[]|string
---@return mare.Node
function ui.Indent(first, child, rest) end
---@param n? integer
---@return mare.Node
function ui.Gap(n) end
---@param label (mare.Span|string)[]
---@return mare.Node
function ui.Spinner(label) end
---@param child mare.Node
---@param max integer
---@param tail? boolean
---@return mare.Node
function ui.Clip(child, max, tail) end
--- Bordered panel (SPEC §6.3.1): title in the top border, footer (`3 of 42`) in the bottom one.
--- `border_style` is a named style (MareBorder / MareBorderActive / MareBorderSearch); the
--- charset follows `mare.o.border` unless `border` is given.
---@param child mare.Node
---@param opts? {title?: string|(mare.Span|string)[], footer?: string, border_style?: string, border?: "rounded"|"single"|"double"|"thick"|"hidden"}
---@return mare.Node
function ui.Block(child, opts) end
--- Virtually scrolled list: only `height` rows around `selected` (1-based) are drawn; inside a
--- Block it gets a scrollbar. Selection = full-width MareSelection when focused, bold otherwise.
---@param items (mare.Node|string)[]
---@param opts? {selected?: integer, focused?: boolean, height?: integer}
---@return mare.Node
function ui.List(items, opts) end
--- Two panes (list + preview); stacked when narrower than `stack_below` (default 84) columns.
---@param left mare.Node
---@param right mare.Node
---@param opts? {ratio?: number, stack_below?: integer}
---@return mare.Node
function ui.Split(left, right, opts) end
--- Status capsules (Yazi): Powerline caps with a Nerd Font, padded background otherwise.
---@param list {text: string, style?: string}[]
---@param side? "left"|"right"
---@return mare.Span[]
function ui.Segments(list, side) end
---@param frac number 0..1
---@param width? integer
---@return string
function ui.Gauge(frac, width) end
--- Glyph for the active icon set (`mare.o.icons`): file, dir, command, branch, model, jobs,
--- workflow, info, warn, error, sep_left, sep_right. Sets live in `ui.icons[set][name]`.
---@param name string
---@return string
function ui.icon(name) end
--- The icon set for `icons = "auto"`; `caps` defaults to `mare.ui.caps()` (`emoji_wide = false`
--- → "ascii").
---@param caps? table
---@return "nerd"|"unicode"|"ascii"
function ui.detect_icons(caps) end
--- Terminal color depth: "truecolor" | "256" | "16" | "none" (env MARE_COLOR overrides; NO_COLOR
--- gives "none").
---@return "truecolor"|"256"|"16"|"none"
function ui.color_depth() end
--- Interface-shell components the core draws its overlays with (SPEC §6.3.1). Lua describes, the
--- core draws and caches: each method runs only when its input changes (an overlay opens, the
--- selection or a tab changes, a search starts), never per typed filter character.
---@class mare.ui.KeyHints
---@field lead string
---@field sep string
---@field key_style string
---@field desc_style string
---@field sep_style string
ui.KeyHints = {}
--- The status bar while an overlay is open.
---@param hints {key: string, desc: string}[]
---@return mare.Line
function ui.KeyHints:render(hints) end
---@class mare.ui.Tabs
---@field sep string
---@field sep_style string
---@field active_style string
---@field inactive_style string
---@field title_style string
ui.Tabs = {}
--- A panel's views as its border title (`Running │ All`).
---@param names string[]
---@param active integer 1-based
---@param title? string
---@return mare.Line
function ui.Tabs:render(names, active, title) end
---@class mare.ui.Select
---@field search_prompt string
---@field search_cursor string
---@field empty string
---@field preview string
ui.Select = {}
--- The frame of a list overlay; the core adds the rows, the search text and the count.
---@param s {title: string, tabs: string[], tab: integer, searching: boolean}
---@return {title: mare.Line, border: string, search: mare.Line, cursor: mare.Line, empty: mare.Line, footer_style: string, preview_title: mare.Line, preview_border: string}
function ui.Select:frame(s) end
---@class mare.ui.Confirm
---@field title string
---@field gap string between the buttons
ui.Confirm = {}
--- The yes / no dialog, drawn `c.width` cells wide (normally a ui.Block).
---@param c {prompt: string, yes: string, no: string, selected: 1|2, width: integer}
---@return mare.Node
function ui.Confirm:render(c) end
---@param s string "yes" → "[Y]es"
---@return string
function ui.Confirm.label(s) end
--- Startup logo component (SPEC §6.3.2). Replace `bitmap` (rows; "x" = pixel) or the methods.
---@class mare.ui.Logo
---@field bitmap string[]
---@field min_width integer narrower terminals get the one-line form
---@field hints {[1]: string, [2]: string}[] key hints under the full logo: { key, what }
ui.Logo = {}
---@return mare.Node[] text rows of the half-block logo (body MareLogo, shadow MareLogoShadow)
function ui.Logo:lines() end
---@param info {version: string, cwd: string, model?: string}
---@return mare.Node
function ui.Logo:render(info) end
---@param info {version: string, cwd: string, model?: string}
---@return mare.Node
function ui.Logo:compact(info) end
---@return string
function ui.icon_set() end
---@param name "nerd"|"unicode"|"ascii"
function ui.set_icons(name) end
---@param name "rounded"|"single"|"double"|"thick"|"hidden"
function ui.set_border(name) end
--- Markdown rendering options (SPEC §6.5.3; the ui plugin applies `mare.o.markdown`): glyph
--- overrides by key (bullet1/2/3, rule, quote, code_top, code_bottom, streaming, task_done,
--- task_todo, table_rule, note, tip, important, warning, caution) and code line numbers.
---@param opts {glyphs?: table<string, string>, code_line_numbers?: boolean}
function ui.set_markdown(opts) end
--- Width of East Asian ambiguous characters (`mare.o.ambiwidth`, like Vim's `ambiwidth`).
---@param name "single"|"double"
function ui.set_ambiwidth(name) end
--- An image node (SPEC §6.5.1): the terminal's protocol (Kitty / iTerm2 / sixel) or a one-line
--- placeholder; fitted into max_rows × max_cols cells (defaults 16 × 80).
---@param opts {path?: string, bytes?: string, max_rows?: integer, max_cols?: integer}
---@return table node
function ui.image(opts) end
--- Named style for a path by file type (Yazi filetype; rules in `ui.filetypes`).
---@param path string
---@return string
function ui.filetype_style(path) end
---@param path string
---@return string
function ui.file_icon(path) end
---@param items {text: string, done?: boolean, active?: boolean}[]
---@return mare.Node
function ui.Checklist(items) end

---@return boolean
function ui.connected() end
--- A directory for display: home as `~`, longer than `max_width` cells → `…/last/components`
--- (the rule the welcome line, the status bar and the trust question share). 0/nil = no limit.
---@param path string
---@param max_width? integer
---@return string
function ui.display_path(path, max_width) end
---@return integer
function ui.width() end
---@return integer
function ui.height() end
--- Push a transcript block; returns its id. kind: "user"|"assistant"|"thinking"|"tool"|"info"|"error"|...
---@param kind string
---@param t? {node?: mare.Node, markdown?: string, expanded?: mare.Node}
---@return integer
function ui.push(kind, t) end
---@param id integer
---@param t {node?: mare.Node, markdown?: string, append?: string, expanded?: mare.Node, kind?: string}
function ui.update(id, t) end
--- Streaming markdown append (fast path).
---@param id integer
---@param text string
function ui.append(id, text) end
--- Mark a block finished: it is committed to terminal scrollback in order.
---@param id integer
function ui.finish(id) end
---@param id integer
function ui.remove(id) end
---@param node mare.Node
function ui.print(node) end
---@param id string
---@param slot "above-editor"|"below-editor"|nil
---@param node mare.Node
---@param order? integer
function ui.set_widget(id, slot, node, order) end
---@param id string
---@param align "left"|"right"|nil
---@param node mare.Node
---@param order? integer
function ui.set_status(id, align, node, order) end
---@param label string|nil
---@param detail? string
function ui.working(label, detail) end
---@param text string
---@param level? "info"|"success"|"warning"|"error"
function ui.notify(text, level) end
---@async
--- Items may carry a `preview` node (shown in a pane next to the list); `tabs` gives tabbed
--- views (switch with Tab or [ ]); `kind = "confirm"` draws a centered [Y]es [N]o dialog.
--- `body` (a string or a list of lines) is shown above the options (e.g. the trust overlay).
--- `keys` adds action keys (shown in the hint bar): pressed while not searching they return the
--- highlighted item plus that key (e.g. `w` = write to file in /copy's picker); `"ctrl+d"`
--- keys also work while searching (so letters can always search). An item with `header = true`
--- is a group heading: shown, never selected, hidden while searching. The search is fuzzy;
--- `re:<regex>` and `"exact phrase"` (case-insensitive) narrow it. `vim = true`: j/k (with a
--- count prefix), g/G and h/l (tabs) move when typed before a search; ←/→ switch tabs anyway.
--- `on_highlight(index, tab) -> node|nil` builds the preview of the highlighted item lazily.
--- The 4th result is the search text then (re-open a picker after an action without losing it).
--- A `filter` given up front opens in searching mode: the first Esc clears the search, the next
--- one closes the select.
--- `on_open(sel)` is called once the select is open with its handle: `sel:update(items)` replaces
--- the items in place while the user is in it (an index that caught up, a list still loading),
--- keeping the search text, the searching state and the highlighted item — found again by the
--- item's `id`, else by its label. The index the select returns refers to the latest items.
---@param t {title?: string, items?: mare.SelectItem[], selected?: integer, filter?: string, tabs?: {name: string, items: mare.SelectItem[], selected?: integer}[], tab?: integer, kind?: "list"|"confirm", keys?: (string|{key: string, label?: string})[], body?: string|string[], vim?: boolean, on_highlight?: fun(index: integer, tab: integer): mare.Node|nil, on_open?: fun(sel: mare.SelectHandle)}
---@return integer|nil index, integer|nil tab, string|nil key, string|nil filter
function ui.select(t) end

---@alias mare.SelectItem string|{label: string, detail?: string, preview?: mare.Node, header?: boolean, id?: string|integer}

--- The handle of an open `ui.select` (its `on_open`). Only the TUI updates in place; elsewhere
--- (plain mode, RPC) `update` does nothing visible.
---@class mare.SelectHandle
local SelectHandle = {}
--- Replace the open select's items: a list of items, `{items = …}`, or `{tabs = {{name, items}, …}}`
--- for a tabbed select (each tab keeps its highlighted item). Returns false once the select has
--- closed (nothing is sent then).
---@param t mare.SelectItem[]|{items?: mare.SelectItem[], tabs?: {name: string, items: mare.SelectItem[]}[]}
---@return boolean open
function SelectHandle:update(t) end
--- Whether the select is still open.
---@return boolean
function SelectHandle:is_open() end
---@async
---@param t {title?: string, placeholder?: string, secret?: boolean}
---@return string|nil
function ui.input(t) end
---@param title string
---@param node mare.Node
function ui.overlay(title, node) end
--- Full-screen transcript view (Ctrl+T style) showing `node`. Calling it again with the same
--- title while open refreshes it in place (keeps the scroll position, follows the end).
---@param title string
---@param node mare.Node
function ui.transcript(title, node) end
--- Title of the plugin transcript view while it's open, else nil.
---@return string|nil
function ui.transcript_title() end
--- `keep_draft = true`: leave a non-empty input alone (the user's draft wins; /tree, /fork, /undo).
---@param text string
---@param opts? {keep_draft?: boolean}
function ui.set_editor(text, opts) end
--- Frontend display switch: "show_thinking" (full thinking instead of "Thought for N s"),
--- "expand_all" (the Ctrl+O compact/expanded view).
---@param name string
---@param value boolean
function ui.flag(name, value) end
--- How many messages wait in the agent queue (with an empty input, ↑ emits `input/queue-select`
--- and Enter emits `input/queue-menu`).
---@param n integer
function ui.set_queued(n) end
--- The queue editing state the key handler routes by: 0 nothing selected, 1 a queued message
--- selected (↑/↓ emit `input/queue-move`, Enter `input/queue-edit`, Delete `input/queue-remove`,
--- Esc `input/queue-cancel`), 2 one being edited (Esc emits `input/queue-cancel`).
---@param mode integer
function ui.set_queue_mode(mode) end
---@param text string
function ui.editor_hint(text) end
---@param key string e.g. "ctrl+x"
---@param action string emitted as event "key/<action>"
function ui.bind(key, action) end
---@param key string
function ui.unbind(key) end
---@return table<string, string>
function ui.keymap() end
---@param colors table<string, string>
function ui.theme(colors) end
function ui.clear() end
--- Leave mare. Without `force`, an exit guard (`ui.exit_guard`) gets to ask first.
---@param opts? {force?: boolean}
function ui.exit(opts) end
--- While on, a user's exit (quit keys, /exit) emits `app/exit_requested` instead of quitting;
--- the guard's owner calls `ui.exit{ force = true }` once confirmed (the jobs plugin does this
--- while background jobs run).
---@param on boolean
function ui.exit_guard(on) end
---@param node mare.Node
---@param width? integer
---@return string
function ui.render_text(node, width) end

-- ---------------------------------------------------------------------------
-- primitives
-- ---------------------------------------------------------------------------

---@class mare.Token
local Token = {}
function Token:cancel() end
---@return boolean
function Token:is_cancelled() end
---@return mare.Token
function Token:child() end
---@async
function Token:wait() end

---@class mare.Task
local Task = {}
---@async
---@return any ...
function Task:wait() end
function Task:abort() end
---@return boolean
function Task:done() end

---@class mare.JobStatus
---@field state "running"|"exited"
---@field code integer|nil
---@field signal integer|nil
---@field success boolean|nil
---@field elapsed_ms integer
---@field bytes integer total output bytes produced
---@field unread integer bytes after the read cursor
---@field timed_out boolean|nil (wait only)
---@field cancelled boolean|nil (wait only)

--- A process started with mare.proc.start: output lives in a bounded ring buffer in Rust.
---@class mare.ShellConfig
---@field path string
---@field args string[] arguments before the command
---@field transport "argv"|"stdin" stdin: pass the command as `input` (legacy WSL launcher)
---@field kind "bash"|"zsh"|"sh"|"wsl"|"powershell"
---@field msys_blocked? boolean ToolsService:shell() only: PowerShell because Git Bash cannot start in this sandbox

--- Resolve the shell for commands. Unix: `shell_path`, $SHELL (bash/zsh), /bin/bash, bash, sh.
--- Windows (pi's order): `shell_path` → %ProgramFiles%\Git\bin\bash.exe →
--- %ProgramFiles(x86)%\Git\bin\bash.exe → bash.exe on PATH; the error lists every location checked.
--- `model = true`: the default for model commands under the current sandbox — PowerShell inside
--- the Windows default-tier sandbox (Git Bash cannot start there) unless `shell_path` is set.
---@param opts? {shell_path?: string, model?: boolean}
---@return mare.ShellConfig|nil, string? err
function mare.proc.shell(opts) end
--- PowerShell 7 (pwsh) or Windows PowerShell with `-NoProfile -NonInteractive -ExecutionPolicy
--- Bypass -Command`; Windows only.
---@return mare.ShellConfig|nil, string? err
function mare.proc.powershell() end
--- `C:\x\y` → `/mnt/c/x/y` (default WSL mount root only); nil for other paths.
---@param p string
---@return string|nil
function mare.proc.wsl_path(p) end
--- `/mnt/c/x/y` → `C:\x\y`; nil outside `/mnt/<drive>`.
---@param p string
---@return string|nil
function mare.proc.windows_path(p) end

---@class mare.Job
local Job = {}
---@return integer|nil
function Job:pid() end
---@return mare.JobStatus
function Job:status() end
--- New output since the last read (moves the cursor). `dropped`: bytes pushed out of the ring
--- before they were read; `done`: the process exited and everything was read.
---@param opts? {max_bytes?: integer, stream?: "stdout"|"stderr"}
---@return {text: string, dropped: integer, offset: integer, done: boolean}
function Job:read(opts) end
--- Output from an absolute offset; does not move the cursor (dsh readAt).
---@param offset integer
---@param opts? {max_bytes?: integer, stream?: "stdout"|"stderr"}
---@return {text: string, next: integer, dropped: integer}
function Job:read_at(offset, opts) end
---@param n? integer bytes (default 4096)
---@return string
function Job:tail(n) end
---@async
---@param opts? {timeout_ms?: number, cancel?: mare.Token}
---@return mare.JobStatus
function Job:wait(opts) end
--- Signal the whole process group.
---@param sig? "TERM"|"KILL"|"INT"|"HUP"
function Job:kill(sig) end
--- Stop the whole process group (SPEC §3.6 part five): SIGTERM, `grace_ms` (default 3000), then
--- SIGKILL. `interrupt`: a user's interrupt, SIGINT and 1 s first (SPEC §6.8.1 row 4).
---@async
---@param opts? {grace_ms?: number, interrupt?: boolean}
---@return {stopped: boolean, stop_unconfirmed: boolean}
function Job:stop(opts) end
---@async
---@param data string
function Job:write(data) end
---@async
function Job:close_stdin() end

---@class mare.Process
local Process = {}
---@return integer|nil
function Process:pid() end
---@return mare.SandboxReport|nil
function Process:sandbox() end
--- Structured denial for this process given its output (nil when the sandbox did not refuse).
---@param output? string
---@return mare.SandboxDenial|nil
function Process:sandbox_denied(output) end
---@async
---@param data string
function Process:write(data) end
---@async
function Process:close_stdin() end
---@async
---@return string|nil
function Process:read_line() end
---@async
---@return string|nil
function Process:read() end
---@async
---@return string|nil
function Process:read_stderr_line() end
---@async
---@return {code: integer|nil, signal: integer|nil, success: boolean}
function Process:wait() end
---@param sig? "TERM"|"KILL"|"INT"|"HUP"
function Process:kill(sig) end

---@class mare.Response
---@field status integer
---@field ok boolean
---@field headers table<string, string>
local Response = {}
---@async
---@return string|nil
function Response:read() end
---@async
---@return string
function Response:text() end
---@async
---@return any
function Response:json() end
---@async
---@return {event: string, data: string, id?: string}|nil
function Response:next_event() end
---@async
function Response:close() end

---@class mare.Regex
local Regex = {}
---@param s string
---@return boolean
function Regex:is_match(s) end
---@param s string
---@param init? integer
---@return integer|nil, integer|nil
function Regex:find(s, init) end
---@param s string
---@return table|nil
function Regex:captures(s) end
---@param s string
---@param rep string
---@param all? boolean
---@return string
function Regex:replace(s, rep, all) end
---@param s string
---@return string[]
function Regex:split(s) end

-- ---------------------------------------------------------------------------
-- built-in services (ctx.<name>). Through ctx the caller ctx is bound automatically:
-- call as ctx.tools:register(...). Implementations receive (impl, caller, ...).
-- ---------------------------------------------------------------------------

---@class mare.Model
---@field id string
---@field ref string "provider/id"
---@field provider string
---@field name? string
---@field context_window? integer measured input limit
---@field max_output? integer
---@field reasoning? boolean
---@field efforts? string[]
---@field cost? {input?: number, output?: number, cache_read?: number, cache_write?: number} USD per million tokens
---@field edit_tool? "apply_patch"|"replace"
---@field reasoning_summary? boolean accepts `reasoning.summary` (OpenAI Responses)
---@field verbosity? "low"|"medium"|"high" default `text.verbosity`; omitted when nil
---@field truncation? {mode: "tokens"|"bytes", limit: integer} tool-output budget (Codex truncation_policy)
---@field images? boolean false: the model takes no images — they become "Attachment: <path>" text (SPEC §5.3.1)

---@class mare.Message
---@field role "user"|"assistant"|"tool_result"
---@field content table[]
---@field usage? {input?: integer, output?: integer, cache_read?: integer, cache_write?: integer}
--- `paused`: Anthropic pause_turn (the turn is sent back as it is, no user message); `filtered`:
--- refusal / content filter (never retried); `other`: a stop reason mare doesn't know (`raw_stop_reason`)
---@field stop_reason? "stop"|"tool_use"|"length"|"error"|"aborted"|"paused"|"filtered"|"other"
--- set with stop_reason "error": aborted|context_overflow|quota|usage_limit|invalid|auth|refusal|
--- malformed_response|payload_too_large|retry_delay_too_long|crash_limit|rate_limit|overloaded|server|
--- transport|stream_closed (SPEC §8.1 part one)
---@field error_kind? string
---@field tool_call_id? string
---@field tool_name? string
---@field is_error? boolean

---@class mare.Provider
---@field name string
---@field models? mare.Model[]
---@field default_model? string
---@field stream fun(req: table, sink: fun(ev: table)): mare.Message
---@field login? async fun()
---@field login_label? string
---@field is_configured? fun(): boolean
--- Called in request/prepare for the selected model before a prompt's first request (e.g. refresh
--- a token about to expire; SPEC §3.6 part six). Raising refuses the prompt ("not sent: model
--- <ref>: <message>"; kind "auth" adds how to log in again); an error with `retryable = true`
--- (a temporary failure: network, 429, 5xx; optional `retry_after_ms`) is tried again up to 2
--- times within a few seconds (Esc cancels the wait), then the prompt goes on.
---@field prepare? async fun(model: mare.Model, opts: {cancel?: any})
--- tool call id rules of this API: ids are sanitized to [A-Za-z0-9_-] and cut to `max` (made
--- unique) before every request (SPEC §5.3.1, Kimi tool-call-id.ts)
---@field tool_id_policy? {max?: integer}
--- Errors: error({message=, kind=, status=, code=, retry_after_ms=, should_retry=}) — `kind` from
--- the shared vocabulary (see mare.Message.error_kind); `llm:http_error` builds it from a response.
--- The end signal is the provider's job: a stream that ends without it raises kind "stream_closed".
--- Provider-side compaction (SPEC §5.5.1, e.g. OpenAI /responses/compact): returns the replacement
--- history as provider-native items, replayed by the provider's own message conversion.
---@field compact? fun(req: {model: mare.Model, system: string, tools: table[], messages: mare.Message[], session_id?: string, cancel?: any}): ({items: table[], model: string}|nil), string|nil

---@class mare.LlmService
---@field EFFORTS string[]
local LlmService = {}
---@param p mare.Provider
function LlmService:register_provider(p) end
---@return mare.Provider[]
function LlmService:providers() end
---@param name string
---@return mare.Provider|nil
function LlmService:provider(name) end
---@return mare.Model[]
function LlmService:models() end
---@param ref string
---@return mare.Model|nil
function LlmService:resolve(ref) end
---@return mare.Model|nil
function LlmService:current() end
---@param ref string
---@return mare.Model
function LlmService:set_model(ref) end
---@return string|nil effort clamped to the current model
function LlmService:effort() end
---@return string
function LlmService:raw_effort() end
---@param effort string
function LlmService:set_effort(effort) end
---@param model mare.Model
---@param effort? string
---@return string|nil
function LlmService:clamp_effort(model, effort) end
---@async
--- Retries per SPEC §8.1 (shared classifier; Retry-After over `retry_after_max_ms` fails at once;
--- overloaded at most `overloaded_retries`; ±10% jitter; transport retries on a fresh connection);
--- every provider gets an idle watchdog (`stream_idle_timeout_ms` × effort: high ×2, xhigh ×3, max ×4)
--- and the same budget for response headers; SSE lines / events over `sse_max_line_bytes` /
--- `sse_max_event_bytes` (16 MiB each) are a malformed_response. The provider sees a converted copy of the history
--- (SPEC §5.3.1); a request that crashed mare `crash_limit` times is refused (error_kind crash_limit).
--- `no_fallback`: never answer with `fallback_models` (the agent sets it during a persistence
--- fault, SPEC §3.6 part four); `purpose`: reported with `llm/usage` ("agent" for the
--- conversation's own requests, "compact", "title", …; default "other").
---@param req {model?: mare.Model, system?: string, messages: mare.Message[], tools?: table[], effort?: string, cancel?: mare.Token, cache?: boolean, session_id?: string, no_fallback?: boolean, purpose?: string}
---@param sink? fun(ev: table)
---@return mare.Message
function LlmService:stream(req, sink) end
--- The shared error classifier (SPEC §8.1, after pi utils/retry.ts): user cancel → non-retryable
--- limits → retryable → context overflow.
---@param err any provider error table or message
---@param cancelled? boolean
---@return string kind, boolean retryable
function LlmService:classify(err, cancelled) end
--- An error table for a non-2xx provider response: message/code/type, Retry-After (seconds, HTTP
--- date, retry-after-ms), x-should-retry, context overflow, 413 body too large, 401/403 auth.
---@param label string e.g. "Anthropic"
---@param resp mare.Response
---@param opts? {overflow?: fun(msg: string, code?: string): boolean, image_limit?: fun(msg: string, code?: string): boolean, map?: fun(err: table, api_err: table, body: any)}
---@return table
function LlmService:http_error(label, resp, opts) end
--- Close a provider response now (its connection is released at once, not at GC); a response
--- without `close` (a transport plugin's) is left alone.
---@param resp any
function LlmService:close_response(resp) end
--- Run `fn(resp)` and close the response on every exit (end, error, cancel); errors re-raised.
---@generic T
---@param resp any
---@param fn fun(resp: any): T
---@return T
function LlmService:with_response(resp, fn) end
--- A provider's mid-stream error event as an error table classified like an HTTP error: `code`,
--- `type`, `status` go through the same mapping (overflow, quota, rate limit, overloaded, auth).
---@param label string
---@param e {message?: string, code?: any, type?: string, status?: any}
---@param opts? {overflow?: fun(msg: string, code?: string): boolean, map?: fun(err: table, api_err: table)}
---@return table
function LlmService:stream_error(label, e, opts) end
--- The history as the target model will see it (never written back): other models' thinking → text
--- (no signatures), tool ids normalized, calls to tools no longer offered → text, images → paths
--- when the model takes none.
---@param messages mare.Message[]
---@param model mare.Model
---@param tools? table[]
---@param policy? {max?: integer}
---@return mare.Message[]
function LlmService:transform_messages(messages, model, tools, policy) end
--- The crash-guard key of a request (session, model, tail of the history).
---@param req table
---@return string
function LlmService:fingerprint(req) end
--- Drop the cached key of a key helper (`api_key = {cmd=...}`): the next call runs it again.
---@param provider string
function LlmService:invalidate_api_key(provider) end
---@async
---@return mare.Message
function LlmService:complete(req) end
--- Whether compact_remote can work for `model` (default: the current model): its provider has a
--- compaction endpoint and the model doesn't set `remote_compact = false`.
---@param model? mare.Model
---@return boolean
function LlmService:supports_remote_compact(model) end
--- Provider-side compaction; nil, err, kind when it failed: kind "unsupported" / "server" /
--- "transport" / "invalid" allow a local fallback, "cancelled" / "policy" stop the compaction.
---@async
---@param req {model?: mare.Model, system: string, tools: table[], messages: mare.Message[], session_id?: string, cancel?: any}
---@return {items: table[], model: string, provider: string}|nil, string|nil err, string|nil kind
function LlmService:compact_remote(req) end
---@param msg mare.Message
---@return string
function LlmService:text_of(msg) end
---@param key string
---@return any
function LlmService:auth_get(key) end
---@param key string
---@param value any
function LlmService:auth_set(key, value) end
--- Run a provider's login (`io`: say/ask/choose/key/method; defaults to the TUI), then refresh
--- its model list. SPEC §3.3.2.
---@async
---@param provider string
---@param io? {say?: fun(text: string), ask?: fun(title: string, opts?: table): string|nil, choose?: fun(title: string, items: table[]): integer|nil, key?: string, method?: "chatgpt"|"device"|"api_key"|"auto"}
function LlmService:login(provider, io) end
--- Remove every stored credential of a provider (its `auth_keys`), revoking tokens first.
---@async
---@param provider string
---@return {removed: string[], warnings: string[], kept: string[]}
function LlmService:logout(provider) end
--- Providers with something stored in auth.json.
---@return string[]
function LlmService:logged_in() end
--- Every credential present for a provider, the one in use first (never the secret).
---@return {source: string, kind: "oauth"|"api_key"|"command", account?: string, expires?: number, active: boolean}[]
function LlmService:credential_sources(provider) end
--- One line per provider (method, masked account, OAuth expiry) plus warnings for overridden sources.
---@return {text: string, provider: string, logged_in?: boolean, warning?: boolean}[]
function LlmService:status_lines() end
--- Some provider has a usable credential (or the current model needs none).
---@return boolean
function LlmService:has_credentials() end
--- What an alias (`mare.model{ alias = ... }`, built-in `sonnet` / `opus` / `haiku`) points at.
---@return string|nil
function LlmService:alias_target(name) end
--- Refresh model lists (merged with models.dev metadata).
---@async
---@param opts? {name?: string, force?: boolean, configured?: boolean, min_age_ms?: number, on_open?: boolean}
---@return table<string, integer|string>
function LlmService:refresh_catalog(opts) end
---@async
---@param provider string
---@param env_names? string[]
---@return string|nil
function LlmService:api_key(provider, env_names) end
---@return boolean
function LlmService:has_api_key(provider, env_names) end
---@param provider string
---@param default? string
---@return string|nil
function LlmService:base_url(provider, default) end

---@class mare.ToolResult
---@field content string|table[]
---@field is_error? boolean
---@field details? table
---@field display? mare.Node
---@field max_line_chars? integer
---@field no_truncate? boolean
---@field error_code? "tool_timeout"|string set by the tools service (e.g. the call hit its timeout)
---@field cancelled? boolean the call was cancelled (Esc, or its plugin was reloaded)

---@class mare.ToolsService
local ToolsService = {}
---@param name string
---@param def mare.ToolDef
function ToolsService:register(name, def) end
---@param def mare.CommandTool
function ToolsService:command(def) end
---@param name string
---@return mare.ToolDef|nil
function ToolsService:get(name) end
---@return mare.ToolDef[]
function ToolsService:list() end
---@param model? mare.Model
---@param names? string[]
---@return table[]
function ToolsService:definitions(model, names) end
---@async
---@param call {id: string, name: string, arguments: table}
--- The one guarded entry for running a tool (SPEC §3.6 part one): `tool/rewrite` → schema
--- check → frozen snapshot + hash → `tool/before` vote → approval bound to the snapshot →
--- re-check (hash, cwd, policy generation, tool definition; any change restarts from the
--- rewrite, at most 3 times) → `on_state("started")` → controlled execution. Any caller —
--- including a replacement agent loop using this service — goes through it. `on_state` is required
--- for persistent sessions; `--no-session` and child mode may omit it. The caller must persist the
--- result and completed marker; replacing this Lua service or bypassing it does not enforce this
--- pipeline. `opts.sandbox` can only narrow the voted policy. Returns the result and frozen call.
---@param opts? {cancel?: mare.Token, on_update?: fun(partial: table), sandbox?: any, on_state?: fun(call: table, state: "prepared"|"started", info: table): boolean?, string?, approve?: fun(call: table, info: table, verdict: table): table}
---@return mare.ToolResult result
---@return table frozen
function ToolsService:execute(call, opts) end
---@param model? mare.Model
---@return "apply_patch"|"replace"
function ToolsService:edit_mode(model) end
--- Read-before-edit records (SPEC §5.4): record that the agent has seen `path` now (`data` =
--- its content when already read; a missing file is recorded as absent). Emits `fs/observed`.
---@param path string
---@param data? string
function ToolsService:observe(path, data) end
---@param path string
---@return {kind: "present"|"absent", size?: integer, mtime?: number, hash?: string}|nil
function ToolsService:observation(path) end
--- The guard edit tools run before writing: verb "edit" (must exist and have been read,
--- unchanged since) or "write" (create; overwriting needs a read). Also dispatches the policy
--- events `fs/edit-intent` / `fs/write-intent` {path, tool, exists, observation}.
---@param path string
---@param verb "edit"|"write"
---@param tool string
---@return {version: table|nil, data: string|nil}|nil cur, string|nil err
function ToolsService:fs_guard(path, verb, tool) end
--- Atomic, version-checked write after fs_guard (re-compares right before writing; creates new
--- files without clobbering; records the new version).
---@param path string
---@param content string
---@param cur table result of fs_guard
---@param tool string
---@return boolean|nil ok, string|nil err
function ToolsService:fs_commit(path, content, cur, tool) end
--- Run `fn` with the in-process mutation lock of every file in `paths` (pi file-mutation-queue:
--- keyed by realpath, taken in sorted order). Edit tools wrap guard + commit in it.
---@generic T
---@param paths string[]
---@param fn fun(): T
---@return T
function ToolsService:with_file_lock(paths, fn) end
---@param name string
---@return boolean
function ToolsService:readonly(name) end
---@param name string
---@return "read"|"write"|"external" side_effect, boolean idempotent, boolean unconfined
function ToolsService:side_effect(name) end
---@param name string
function ToolsService:disable(name) end
---@param name string
function ToolsService:enable(name) end
---@param cmd string
---@return string shell, string[] args, string? input stdin for shells that read the script there
function ToolsService:shell_command(cmd) end
--- The shell model commands default to (Windows: Git Bash; PowerShell, with `msys_blocked = true`,
--- inside the default-tier sandbox where Git Bash cannot start — SPEC §2.2).
---@return mare.ShellConfig|nil, string? err
function ToolsService:shell() end
---@return table<string, string> MARE_* environment for child processes
function ToolsService:process_env() end

---@class mare.AgentService
local AgentService = {}
---@async
---@param text string
---@param opts? {images?: table[], system?: string, tools?: string[], messages?: mare.Message[]}
---@return {text: string, messages: mare.Message[], usage: table, error?: string}
function AgentService:prompt(text, opts) end
---@param text string
---@param opts? {images?: table[]}
function AgentService:steer(text, opts) end
---@param text string
function AgentService:follow_up(text) end
function AgentService:abort() end
---@return boolean
function AgentService:busy() end
---@return mare.Message[]
function AgentService:messages() end
---@param msgs mare.Message[]
function AgentService:set_messages(msgs) end
--- Restore recorded tool call states on resume: `{ [call_id] = {state, side_effect, idempotent} }`.
---@param states table
function AgentService:set_tool_states(states) end
--- Resume found a request marker without a reply (SPEC §3.6 part four): records `aborted`, counts
--- the attempt (persisted first) and retries with the same request id — TUI automatically after a
--- backoff, other frontends on `continue`; past `request_retries` it stays interrupted.
--- `opts.clean`: the session was closed cleanly after the marker (no crash) — the attempt isn't counted.
---@param rec {request_id: string, attempt: integer}
---@param opts? {clean?: boolean}
function AgentService:set_pending_request(rec, opts) end
--- The interrupted request a resume will retry, if any.
---@return {id: string, attempt: integer}|nil
function AgentService:pending_request() end
---@param msg mare.Message
function AgentService:append(msg) end
---@return table
function AgentService:state() end
--- The persistence fault (SPEC §3.6 part four): the failed session write's error, nil once
--- the missing records were written again.
---@return string|nil
function AgentService:persist_error() end

--- notify(text, {wake}): a notification for the model (e.g. a finished background job). While
--- busy it joins the next step; when idle and wake = true it starts a new turn.
---@param text string
---@param opts? {wake?: boolean}
function AgentService:notify(text, opts) end

---@class mare.JobInfo
---@field id string "<kind>-<16 hex>"
---@field kind string
---@field description string|nil
---@field label string short display label (label > description > kind)
---@field owner string
---@field status "running"|"completed"|"failed"|"killed"|"interrupted"
---@field code integer|nil
---@field background boolean
---@field started integer epoch ms
---@field ended integer|nil
---@field handle mare.Job|table

--- The built-in permissions plugin (SPEC §5.9). Presets read-only / auto / full-access; "custom"
--- when the session's sandbox matches no preset. Emits `permission/changed {preset, label, partial?}` (`partial = true`, label "PARTIAL": the sandbox restricts the network but the backend can not and that was accepted — Windows default tier without `mare sandbox setup`).
---@class mare.PermissionsService
local PermissionsService = {}
---@return "read-only"|"auto"|"full-access"|"custom"
function PermissionsService:preset() end
--- Switch preset (`confirm` asks before the first switch to full access).
---@param name "read-only"|"auto"|"full-access"|"yolo"
---@param opts? {confirm?: boolean}
---@return string|nil preset, string? err
function PermissionsService:set(name, opts) end
---@return string[]
function PermissionsService:presets() end
--- Effective rules: init.lua `rules`, persisted ("always allow") and session rules.
---@return table[]
function PermissionsService:rules() end
--- The vote this plugin casts for a call (for UIs and tests).
---@param call table
---@param info? {side_effect?: string, unconfined?: boolean}
---@return {decision: "allow"|"ask"|"deny", reason?: string, sandbox?: any, amendment?: table}
function PermissionsService:check(call, info) end
--- What the configured and remembered rules alone decide about a call (this agent's
--- session-only rules aside): the host escalates a sub-agent sharing this configuration by it.
---@param call table
---@param info? {side_effect?: string, unconfined?: boolean}
---@return {decision: "allow", sandbox: any}|{decision: "deny", reason?: string}|nil
function PermissionsService:rule_verdict(call, info) end
--- A preset's description (built-in or added through the `presets` option).
---@param name string
---@return {label: string, desc: string, like: "read-only"|"auto"|"full-access", level: string}|nil
function PermissionsService:describe(name) end
--- Add a rule source owned by the calling plugin (removed when it is disposed).
---@param rules table[] rules in the permissions.json format
function PermissionsService:add_rules(rules) end

---@class mare.JobsService
local JobsService = {}
---@param spec {kind?: string, description?: string, cmd: string, args?: string[], cwd?: string, env?: table, spill?: string, sandbox?: table, owner?: string, background?: boolean}
---@return mare.JobInfo|nil, string? err
function JobsService:start(spec) end
--- Track anything with the mare.Job interface (sub-agents, terminals) as a job.
---@param spec {kind: string, description?: string, handle: table, owner?: string, background?: boolean}
---@return mare.JobInfo
function JobsService:track(spec) end
---@param id string
---@param owner? string
---@return mare.JobInfo|nil
function JobsService:get(id, owner) end
---@param owner? string
---@return mare.JobInfo[]
function JobsService:list(owner) end
---@param id string
function JobsService:background(id) end
---@param id string
---@param reason? string
---@param opts? {silent?: boolean}
---@return boolean
function JobsService:kill(id, reason, opts) end
--- New output with a trailing "[status: ...]" line (consumes it).
---@param id string
---@return string|nil
function JobsService:read(id) end

---@class mare.SessionService
local SessionService = {}
--- A plugin's own record ({type="custom", kind, data}); outside the message tree.
---@param kind string
---@param data table
---@return boolean|nil, string? err
function SessionService:record(kind, data) end
---@param kind string
---@return table[]
function SessionService:records(kind) end
--- Switch this session's sandbox policy: logged in the session, effective from the next call,
--- restored on resume (emits `sandbox/changed {policy}`).
---@param spec mare.SandboxSpec|nil
---@return mare.SandboxPolicy|nil
function SessionService:set_sandbox_mode(spec) end
--- `ephemeral`: `--no-session` — nothing is persisted, no resume, no crash recovery (SPEC §5.1)
--- `readonly`: a read-only view; `unstable`: its end still moved on the re-read (SPEC §3.6)
--- `planned`: where the file is or will be (fixed per session, before the first message);
--- `resume_error`: why -c / --resume found nothing at startup (headless exits 1 on it)
--- `crashed`: the run that last wrote this resumed session never closed it cleanly (no
--- `{type="state", state="closed"}` after its last "running" marker, SPEC §3.6 part four)
---@return {id: string, path?: string, planned?: string, name?: string, leaf?: string, count: integer, ephemeral?: boolean, readonly?: boolean, unstable?: boolean, resume_error?: string, crashed?: boolean}
function SessionService:info() end
--- Whether the session store can be used now (the commands' "session" availability): false
--- under `--no-session`, in a child agent and during a persistence fault, with the reason
--- ("without a saved session (--no-session)", "in a child agent", ...).
---@return boolean available
---@return string|nil why
function SessionService:available() end
--- A sub-session (e.g. a sub-agent conversation): `<session dir>/agents/<run_id>/<seq>-<label>.jsonl`
--- in the normal session format, locked for writing like any session. The header records
--- `parent_session`, `run_id`, `label`, `meta`. Closed when the caller is disposed.
---@param spec {run_id: string, seq?: integer, label?: string, meta?: table}
---@return {path: string, id: string, append: fun(entry: table, opts?: {sync?: boolean}), close: fun()}
function SessionService:child(spec) end
--- Sub-session files, newest run first.
---@param run_id? string
---@return {path: string, run_id: string, name: string}[]
function SessionService:children(run_id) end
--- Open any session file — including one still being written — in the transcript view;
--- refreshed live while open.
---@param path string
---@param title? string
function SessionService:open_transcript(path, title) end
---@return table[]
function SessionService:entries() end
---@param leaf? string
---@return table[]
function SessionService:path_to(leaf) end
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
---@return boolean|nil ok, string? err
function SessionService:rewind_conversation(before, opts) end
---@param all? boolean
---@return table[]
function SessionService:list(all) end

---@class mare.ContextService
local ContextService = {}
---@param def mare.PromptSection
function ContextService:section(def) end
--- Hide a section by name in every scope (global and agent-specific) until the caller is
--- disposed; sections registered under that name later stay hidden too.
---@param name string
function ContextService:remove(name) end
---@param model? mare.Model
---@param agent? string
---@return string
function ContextService:system_prompt(model, agent) end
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

---@class mare.CommandsService
local CommandsService = {}
---@param name string
---@param def {description?: string, run: fun(args: string), complete?: fun(prefix: string): table[], local_only?: boolean, availability?: mare.CommandAvailability|mare.CommandAvailability[], args?: string, auto_execute?: boolean}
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
---@return boolean handled
function CommandsService:run(line) end
---@return table[]
function CommandsService:list() end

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
--- Tokens at which auto compaction triggers for `model` (default: the current model); nil when
--- `auto` is off or the model's budgets are invalid.
---@param model? mare.Model
---@return integer|nil
function CompactService:threshold(model) end
function CompactService:abort() end
--- The offload stage on its own, for a provider's `image_limit` error (SPEC §5.5.1): images older
--- than the most recent `opts.keep` (default `offload_keep_images`; 0 = every image) become
--- attachment files, persisted like the stage. Returns how many were offloaded (0 = none left).
---@param opts? {keep?: integer}
---@return integer|nil count, string|nil err
function CompactService:offload_images(opts) end

---@class mare.UsageService
local UsageService = {}
--- The session's totals: reset by a new session, recounted from the session file on resume.
---@return {input: integer, output: integer, cache_read: integer, cache_write: integer, cost: number, requests: integer, subscription_requests: integer, side_requests: integer}
function UsageService:totals() end
---@return integer
function UsageService:context_tokens() end
--- "$0.1234", "subscription, not billed", or both when the session mixes them.
---@return string
function UsageService:cost_text() end
--- Latest subscription quota per provider (the `llm/rate-limits` event).
---@return table<string, {primary?: {used_percent: number, window_minutes?: number, reset_at?: number}, secondary?: table, credits?: string, reached?: string, at: number}>
function UsageService:rate_limits() end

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

---@class mare.Ctx
---@field name string
---@field id integer
---@field config table
---@field llm mare.LlmService
---@field tools mare.ToolsService
---@field agent mare.AgentService
---@field session mare.SessionService
---@field jobs mare.JobsService
---@field context mare.ContextService
---@field commands mare.CommandsService
---@field compact mare.CompactService
---@field usage mare.UsageService
---@field ui mare.UiService
---@field [string] any other injected services
---@class mare.PolicyVote
---@field decision "allow"|"deny"|"ask"
---@field reason? string
---@field grant? "allow"|"allow_session"|"allow_amend" with allow: the approval decision (SPEC §3.6)
---@field abort? boolean with deny: also end the turn
---@field unavailable? boolean with deny: nobody could answer (recorded as `unavailable`)
---@field amendment? table a rule the permissions plugin may persist (opaque to the core)
---@field sandbox? table|string a per-call sandbox
local Ctx = {}
---@param event string
---@param fn fun(...): any
---@param opts? {priority?: integer, timeout_ms?: integer|false, slot?: string, once?: boolean} timeout_ms: for policy / rewrite events, a listener that hasn't answered by then votes deny (default `policy_timeout_ms`, 30 s; `0` or `false`: no limit, for a listener that waits for a person); slot: a stateful policy check's decision slot — only the first registered listener of a slot decides; once: removed before its first call
---@return fun() unsubscribe
function Ctx:on(event, fn, opts) end
--- `ctx:on` with `once = true` (Cordis `once`).
---@param event string
---@param fn fun(...): any
---@param opts? {priority?: integer, timeout_ms?: integer|false, slot?: string}
---@return fun() unsubscribe
function Ctx:once(event, fn, opts) end
--- Run `fn` once after `ms`; cancelled when the plugin is disposed (Cordis `timer`). Errors are
--- shown in the UI.
---@param ms number
---@param fn async fun()
---@return mare.Task
function Ctx:after(ms, fn) end
--- Run `fn` every `ms` until it returns false or the plugin is disposed. Errors are shown in the
--- UI (the timer keeps going).
---@param ms number
---@param fn async fun(): boolean?
---@return mare.Task
function Ctx:every(ms, fn) end
---@async
---@param event string
function Ctx:emit(event, ...) end
--- Emit in listener order and raise when a listener fails or times out. Uses the policy listener
--- timeout (`timeout_ms = false` allows an interactive wait); `emit` remains best-effort.
---@async
---@param event string
---@param ... any
function Ctx:emit_checked(event, ...) end
---@async
---@param event string
---@return any first non-nil listener result
function Ctx:bail(event, ...) end
--- Security dispatch (SPEC §3.2 `policy`): listeners run in order (priority, then registration)
--- and the **first deny stops it** (final); otherwise ask > allow. Errors, timeouts,
--- cancellation and invalid votes count as deny. Used for `tool/before`, `tool/approval`,
--- `net/approval`. A vote is nil (no objection), "allow" | "deny" | "ask", or a mare.PolicyVote
--- table with only known fields (unknown decisions or fields = invalid = deny). Votes never
--- rewrite: `arguments` in a vote is invalid (deny) — rewriting happens before, in `tool/rewrite`.
---@async
---@param event string
---@return {decision: "allow"|"ask"|"deny", reason?: string, reasons: {plugin: string, decision: string, reason?: string}[], grant?: "allow"|"allow_session"|"allow_amend", abort?: true, unavailable?: true, amendment?: table, sandbox?: any, block?: string}
function Ctx:policy(event, ...) end
--- Strict rewrite chain (`tool/rewrite`): each listener gets a copy of the call with the
--- arguments so far and returns nil (keep) or new arguments. An error, timeout or non-table
--- result fails the rewrite (the call is refused).
---@async
---@param event string
---@param call {id?: string, name: string, arguments: table}
---@return table? arguments
---@return string? error
function Ctx:rewrite(event, call) end
---@param event string
---@return boolean
function Ctx:has_listeners(event) end
--- Wait until no plugin reload is in progress.
---@async
function Ctx:reload_barrier() end
--- Add a point to the /profile timeline.
---@param label string
function Ctx:profile_mark(label) end
---@async
---@param event string
---@param value any
---@return any
function Ctx:waterfall(event, value, ...) end
--- Provide a service. Methods are called as impl.method(impl, caller_ctx, ...).
---@param name string
---@param impl table
function Ctx:provide(name, impl) end
---@param name string
---@return table|nil proxy
function Ctx:inject(name) end
---@param name string
---@return table|nil raw implementation
function Ctx:service(name) end
---@param fn fun()
function Ctx:on_dispose(fn) end
---@param fn async fun(...)
---@return mare.Task
function Ctx:spawn(fn, ...) end
---@param level "debug"|"info"|"warn"|"error"
---@param msg string
function Ctx:log(level, msg) end
---@async
---@param name? string
---@return string[]
function Ctx:reload(name) end
---@return {name: string, origin: string, active: boolean}[]
function Ctx:plugins() end
---@return string[]
function Ctx:problems() end

---@class mare.ToolDef
---@field description string|fun(model: table, mode: string): string
---@field parameters table|fun(model: table, mode: string): table JSON schema
---@field execute async fun(args: table, tctx: {cancel: mare.Token, update?: fun(partial: table), cwd: string, call_id: string, idempotency_key: string}): table|string
---@field readonly? boolean no side effects: consecutive read-only calls run in parallel
---@field side_effect? "read"|"write"|"external" SPEC §3.6 (default: "read" when readonly, else "external"); write = local files only, external = anything beyond them (shell, network, git push)
---@field idempotent? boolean safe to run twice (default: true only for read); a side-effecting non-idempotent call that crashed mid-way resumes as outcome_unknown, never replayed
---@field unconfined? boolean runs outside this process (MCP, RPC host): the local sandbox can't confine it; the permissions layer requires approval under safe/auto
---@field snippet? string one line for the system prompt's tool list
---@field guidelines? string[] rules added to the system prompt
---@field summary? fun(args: table): string e.g. "Read(src/main.rs)"
---@field render? fun(args: table, result: table, expanded: boolean): mare.Node
---@field enabled? fun(model: table, edit_mode: string): boolean
---@field timeout_ms? number
---@field freeform? {description?: string, syntax?: "lark"|"regex", definition: string} grammar form; providers that support custom tools (OpenAI Responses) declare it instead of `parameters`, the raw input arrives as `args.input`

---@class mare.RateLimitWindow
---@field used_percent number
---@field window_minutes? number
---@field reset_at? number unix seconds

---@class mare.RateLimits event `llm/rate-limits`: {provider: string, limits: mare.RateLimits}
---@field primary? mare.RateLimitWindow
---@field secondary? mare.RateLimitWindow
---@field credits? string
---@field reached? string

---@class mare.PluginDef
---@field name string
---@field inject? string[] required services
---@field optional? string[] optional services (applied after their providers)
---@field provide? string[]
--- true: if this plugin fails to start, every request is refused (with the reason) until a full
--- `/reload` succeeds — as for the built-in agent, llm, tools, permissions and session plugins
--- and plugins from packages. Otherwise a failure only warns and requests continue without it.
---@field required? boolean
--- true: this definition may replace a same-name built-in (or other lower-precedence) plugin.
--- Without it the definition is not loaded and the earlier one stays; the error names the two
--- fixes (`override = true`, or `mare.builtins.disable { name }`). `/plugins` and `mare doctor`
--- show "overrides built-in <name>".
---@field override? boolean
---@field config? table defaults; overridden by [plugins.<name>] in config.toml
---@field apply? async fun(ctx: mare.Ctx, cfg: table)

---@class mare
mare = {}
---@type string
mare.version = ""
---@type string
mare.cwd = ""
---@type "tui"|"print"|"json"|"rpc"|"acp"|"child"
mare.mode = "tui"
--- in a child agent (mare.agent.spawn): its id, e.g. "agent-3"; nil in the main session
---@type string|nil
mare.agent_id = nil
--- `--no-user-plugins`: only the built-in plugins load — no init.lua, no user or project
--- plugins, no package (`mare.pkg.dirs` returns nothing: no package skills, prompts, themes, types)
---@type boolean
mare.no_user_plugins = false
--- process id of this mare
---@type integer
mare.pid = 0
---@type string
mare.os = ""
---@type string
mare.arch = ""
---@type table
mare.config = {}
---@type table
--- `mare.args.trust`: "trusted" | "untrusted" | "undecided" (protected project resources were
--- skipped because nobody could be asked) | "none" (nothing protected, nothing saved). Context
--- labels a project's AGENTS.md "from an untrusted project" when untrusted or undecided.
mare.args = {}
---@type {config: string, state: string, data: string, auth: string, sessions: string, packages: string}
mare.paths = {}
---@class mare.env
---@overload fun(name: string): string|nil
---@field os string
---@field arch string
---@field home string|nil
mare.env = {}
---@param name string
---@return string|nil
function mare.env.get(name) end
---@return string
function mare.env.hostname() end
---@param level string
---@param msg string
function mare.log(level, msg) end
---@param fmt? string strftime format
---@param ms? number epoch milliseconds
---@return string
function mare.date(fmt, ms) end

--- OS sandbox for a spawned process (SPEC §5.9, after dsh). Levels on one ladder:
--- read-only → workspace-write → danger-full-access (`full-access` is an alias; it and `false`
--- mean unsandboxed). `"current"` = the session's current policy. read-only: no writes, network
--- blocked unless set; workspace-write: cwd + `writable` + temp dirs, network open unless set.
--- `writable` dirs must be existing absolute physical directories (no symlinks) — re-checked at
--- every spawn (`SANDBOX_INVALID_ROOT`). A table `network` filters by domain through a local proxy
--- (`*.example.com` = subdomains, `**.example.com` = apex too; bare `*` is rejected; local and
--- private addresses need `allow_local`). Backends: Seatbelt (macOS), bubblewrap then Landlock
--- (Linux); none usable → error `SANDBOX_UNAVAILABLE`, never an unconfined run.
---@alias mare.SandboxLevel "read-only"|"workspace-write"|"danger-full-access"|"full-access"
---@class mare.SandboxNetwork
---@field allow? string[]
---@field deny? string[]
---@field default? "deny"|"allow"
---@field allow_local? boolean
---@class mare.SandboxPolicy
---@field level? mare.SandboxLevel default "workspace-write"
---@field cwd? string workspace root (default: the call's cwd)
---@field writable? string[] extra writable dirs (absolute, `~` expanded)
---@field roots? string[] (normalized output) every effective writable root
---@field readable? string[] extra readable dirs (matters with restrict_read)
---@field restrict_read? boolean only system roots + writable + readable are readable
---@field network? boolean|mare.SandboxNetwork
---@field profile? string raw seatbelt profile (macOS)
---@field unix_sockets? string[] Unix sockets reachable while the network is restricted (policy layer and kernel use this one list; the askpass socket is always included)
---@field accept_partial? mare.SandboxCap[] dimensions accepted as unenforced when the backend lacks them (else the call is refused with SANDBOX_INSUFFICIENT); "network" = net_block + net_proxy + unix_socket
---@field marker? string (normalized output) the denial marker for this level
---@alias mare.SandboxSpec boolean|mare.SandboxLevel|"current"|mare.SandboxPolicy
--- A sandbox capability dimension (SPEC §5.9 part one). A policy requires fs_write (always),
--- fs_read (restrict_read), net_block (network = false) or net_proxy (domain filtering) plus
--- unix_socket (any restricted network); a backend lacking one refuses the call
--- (`SANDBOX_INSUFFICIENT: …`) unless it is in `accept_partial`.
---@alias mare.SandboxCap "fs_read"|"fs_write"|"net_block"|"net_proxy"|"unix_socket"|"network"|"read"|"write"
--- What a sandbox actually enforces here: every required dimension is in `enforced` or
--- `unavailable`; `enforcement` is "partial" only when something required is unavailable, which
--- happens only for dimensions the policy listed in `accept_partial`.
---@class mare.SandboxReport
---@field level mare.SandboxLevel
---@field mechanism "seatbelt"|"bwrap"|"landlock"|"windows-acl"|"windows-user"|"none"
---@field reads? string Windows default tier: "not controlled"; enhanced tier: deny-read ACLs
---@field enhanced? string Windows default tier: why the enhanced tier (`mare sandbox setup`) is not in use — not set up, or which self-test check failed
---@field network_control? string Windows default tier with a non-open network: not enforced (no WFP filters)
---@field enforcement "full"|"partial"
---@field network "open"|"blocked"|"filtered"
---@field proxy? string
---@field enforced mare.SandboxCap[]
---@field unavailable mare.SandboxCap[]
---@field accepted_partial? mare.SandboxCap[] the unavailable dimensions the user accepted
---@field note? string backend caveat (e.g. an older Landlock ABI)
---@field temp? string Windows workspace-write with a writable root containing %TEMP%: "temp directory not separately isolated …" (SPEC §3.6)
--- Only set when the sandbox itself refused (never for ordinary failures).
---@class mare.SandboxDenial
---@field sandbox_denied "write"|"read"|"network"|"unavailable"|"insufficient"
---@field path? string
---@field host? string
---@field marker? string e.g. "[sandbox: file access denied under workspace-write mode]"

mare.proc = {}
---@param opts {cmd: string, args?: string[], cwd?: string, env?: table<string,string>, clear_env?: boolean, stdin?: boolean, stderr?: "pipe"|"merge", sandbox?: mare.SandboxSpec}
---@return mare.Process
function mare.proc.spawn(opts) end
---@async
---@param opts {cmd: string, args?: string[], cwd?: string, env?: table<string,string>, input?: string, timeout_ms?: number, cancel?: mare.Token, on_output?: fun(chunk: string), max_output?: integer, stderr?: "pipe"|"merge", sandbox?: mare.SandboxSpec}
--- `sandbox_failed`/`sandbox_marker` "[sandbox: failed to start (...)]" = the sandbox itself could not
--- start (not a denial); `sandbox_denied`/`denial`/`sandbox_marker` = the sandbox refused the command.
---@return {code: integer|nil, signal: integer|nil, success: boolean, stdout: string, stderr: string, timed_out: boolean, cancelled: boolean, dropped: integer, sandbox?: mare.SandboxReport, sandbox_denied?: "write"|"read"|"network", denial?: mare.SandboxDenial, sandbox_failed?: string, sandbox_marker?: string}
function mare.proc.run(opts) end
mare.proc.sandbox = {}
--- Same rules as a sandboxed spawn. Inside a tool call core already enforces the current policy
--- on mare.fs/proc/http/net (SPEC §3.6); this is for asking ahead.
---@param op "write"|"read"|"network"|"exec"
---@param target string path, host (or URL) for "network"
---@param policy? mare.SandboxSpec nil = the current policy
---@param cwd? string
---@return boolean allowed, string|nil reason, mare.SandboxDenial|nil denial
function mare.proc.sandbox.check(op, target, policy, cwd) end
--- Normalized policy (resolved roots), nil when the spec means unsandboxed.
---@param spec mare.SandboxSpec
---@param cwd? string
---@return mare.SandboxPolicy|nil
function mare.proc.sandbox.policy(spec, cwd) end
--- The session's current policy (enforced inside tool calls), nil = unconfined.
---@return mare.SandboxPolicy|nil
function mare.proc.sandbox.current() end
--- Changes whenever the current policy changes (approvals are bound to it).
---@return integer
function mare.proc.sandbox.generation() end
--- Replace the current policy (takes effect from the next call); errors on an invalid spec.
--- Prefer `ctx.session:set_sandbox_mode(spec)`, which also logs it in the session.
---@param spec mare.SandboxSpec|nil
---@param cwd? string
---@return mare.SandboxPolicy|nil
function mare.proc.sandbox.set_current(spec, cwd) end
--- Per-dimension intersection of two policies (nil = the current policy): each dimension keeps
--- only what both allow. An approval answer narrows the requested policy with this.
---@param a mare.SandboxSpec|nil
---@param b mare.SandboxSpec|nil
---@param cwd? string
---@return mare.SandboxPolicy|nil
function mare.proc.sandbox.intersect(a, b, cwd) end
--- Whether `path` (resolved; a dangling symlink counts as outside) lies under one of `roots`.
---@param path string
---@param roots string[]
---@return boolean
function mare.proc.sandbox.within(path, roots) end
--- Judge a one-call escalation (`sandbox_permissions` + `justification`): repeating the current
--- level passes; only strictly wider levels are valid and they need the user's approval.
---@param current? mare.SandboxLevel default: the current policy's level
---@param sandbox_permissions? mare.SandboxLevel
---@param justification? string
---@return {level: mare.SandboxLevel, needs_approval: boolean}|nil, string|nil err
function mare.proc.sandbox.escalate(current, sandbox_permissions, justification) end
--- "[sandbox: file access denied under <level> mode]"
---@param level mare.SandboxLevel
---@return string
function mare.proc.sandbox.marker(level) end
--- SPEC §5.9: a sandboxed command that is an MSYS2/Cygwin program (Git Bash) and died with
--- 0xC0000142 under a Windows mechanism: "SANDBOX_MSYS_UNSUPPORTED: …"; nil otherwise.
---@param o {mechanism?: string, code?: integer, program?: string, output?: string}
---@return string|nil
function mare.proc.sandbox.msys_failure(o) end
---@type mare.SandboxLevel[]
mare.proc.sandbox.levels = {}
---@param cwd? string workspace to check for the %TEMP% note
---@return {platform: string, mechanism: "seatbelt"|"bwrap"|"landlock"|"windows-acl"|"windows-user"|"none", enforcement: "full"|"partial"|"none", levels: mare.SandboxLevel[], caps: mare.SandboxCap[], missing: mare.SandboxCap[], summary: string, network_scope: string, network_filter: boolean, network_block: boolean, restrict_read: boolean, escalation_reads: string, temp?: string} capability dimensions are probed on this host (not inferred from the backend name); `escalation_reads` says whether an approved escalation can stay sandboxed with the session's denied reads kept here (else it is refused); `network_scope` says what domain rules guarantee (the connection target, not names inside HTTPS tunnels); with `cwd`, `temp` is set on Windows when that workspace contains %TEMP% ("temp directory not separately isolated", SPEC §3.6)
function mare.proc.sandbox.capabilities(cwd) end
--- Start a long-running process whose output goes to a bounded ring buffer (SPEC §5.7).
--- `spill` additionally receives the complete output.
---@param opts {cmd: string, args?: string[], cwd?: string, env?: table<string,string>, clear_env?: boolean, stdin?: boolean, input?: string, sandbox?: table, buffer_bytes?: integer, spill?: string} `input`: written to stdin, then stdin is closed
---@return mare.Job
function mare.proc.start(opts) end
---@param url string
function mare.proc.open(url) end
---@param name string
---@return string|nil
function mare.proc.which(name) end

mare.fs = {}
---@type string
mare.fs.cwd = ""
---@type string|nil
mare.fs.home = nil
---@param p string
---@return string
function mare.fs.resolve(p) end
---@param p string
---@return string|nil content, string|nil err
function mare.fs.read(p) end
---@param p string
---@param data string
--- `atomic`: temp file + fsync + rename (keeps an existing file's permissions); `create_new`:
--- fail if the path exists (with atomic: hard-linked into place, never clobbers).
---@param opts? {mode?: integer, append?: boolean, atomic?: boolean, create_new?: boolean}
---@return boolean|nil ok, string|nil err
function mare.fs.write(p, data, opts) end
--- Canonical path (symlinks resolved), or the absolute path when it doesn't exist yet.
---@param p string
---@return string
function mare.fs.realpath(p) end
---@param p string
---@return boolean
function mare.fs.exists(p) end
---@param p string
---@return {kind: "file"|"dir"|"other", size: integer, mtime: number, mode?: integer}|nil `mode`: Unix permission bits (absent on Windows)
function mare.fs.stat(p) end
---@param p string
function mare.fs.mkdir(p) end
---@async
---@param p string
---@param recursive? boolean
function mare.fs.remove(p, recursive) end
---@param a string
---@param b string
function mare.fs.rename(a, b) end
---@param p string
---@return {name: string, kind: "file"|"dir"}[]
function mare.fs.list(p) end
---@async
---@param dir? string
---@param opts? {hidden?: boolean, gitignore?: boolean, max_depth?: integer, limit?: integer, glob?: string|string[], dirs?: boolean}
---@return string[]
function mare.fs.walk(dir, opts) end

---@class mare.FileIndex
local FileIndex = {}
--- Build on first use, later re-list only the directories whose mtime changed (at most every
--- `min_interval_ms`, default 1000). Returns a generation that changes with the file list.
---@async
---@param opts? {min_interval_ms?: integer}
---@return integer
function FileIndex:refresh(opts) end
---@return string[]
function FileIndex:files() end
--- An incrementally maintained, gitignore-aware file list (the `@` completion index).
---@param dir? string
---@param opts? {hidden?: boolean, gitignore?: boolean, dirs?: boolean, limit?: integer}
---@return mare.FileIndex
function mare.fs.index(dir, opts) end

---@class mare.UnixConn
local UnixConn = {}
--- Write one line ("\n" appended if missing). Default timeout 5000ms.
---@async
---@param line string
---@param opts? {timeout_ms?: integer}
---@return true|nil ok, string? err
function UnixConn:write_line(line, opts) end
--- Read one line (without the newline). err is "timeout", "eof" or an I/O error.
---@async
---@param opts? {timeout_ms?: integer}
---@return string|nil line, string? err
function UnixConn:read_line(opts) end
---@async
function UnixConn:close() end

--- Generic line-oriented Unix socket client. Failures return `nil, err`, never raise.
mare.net = {}
mare.net.unix = {}
---@async
---@param path string
---@param opts? {timeout_ms?: integer}
---@return mare.UnixConn|nil conn, string? err
function mare.net.unix.connect(path, opts) end
--- One connection, one line out, one line back; `timeout_ms` bounds the whole exchange.
---@async
---@param path string
---@param line string
---@param opts? {timeout_ms?: integer}
---@return string|nil response, string? err
function mare.net.unix.request(path, line, opts) end

---@class mare.UnixServer
local UnixServer = {}
---@return string
function UnixServer:path() end
--- Stop accepting and remove the socket file (also happens when the server is collected).
function UnixServer:close() end

--- Listen on a Unix socket: `handler(conn)` runs (async) once per accepted connection, so
--- several clients can be connected at once. A stale socket file is replaced; one that still
--- answers is refused ("already in use"). The file mode defaults to 0600.
---@param path string
---@param handler async fun(conn: mare.UnixConn)
---@param opts? {mode?: integer}
---@return mare.UnixServer|nil server, string? err
function mare.net.unix.listen(path, handler, opts) end

-- Peer sessions (SPEC §5.11): sessions serving RPC on <state>/peers/<pid>.sock register here.
---@class mare.PeerEntry
---@field name string "<cwd basename>-<short id>" unless `peer = { name = ... }`
---@field pid integer
---@field cwd string
---@field socket string path of the session's peer socket (least-privilege RPC subset, docs/rpc.md)
---@field mode string tui|print|json|rpc
---@field started integer epoch ms
---@field status mare.Status|nil unified status (§5.10), kept current
mare.peers = {}
--- Registered sessions on this machine (this one included); dead ones are pruned.
---@return mare.PeerEntry[]
function mare.peers.list() end
--- This session's entry, or nil when it isn't registered (headless/--rpc without --peer,
--- or `peer = false`).
---@return mare.PeerEntry|nil
function mare.peers.self() end
--- The registry directory.
---@return string
function mare.peers.dir() end

mare.http = {}
---@async
--- Failures read `transport: …` (retryable), `malformed_response: …` (an unparseable stream,
--- including invalid UTF-8) or `aborted` (cancelled). `idle_timeout_ms`: no bytes at all for this
--- long fails the read (heartbeat comments count as activity); `header_timeout_ms`: wait for the
--- response headers; `fresh`: a new connection instead of a pooled one. Proxies come from
--- HTTP(S)_PROXY / ALL_PROXY / NO_PROXY (SOCKS and PAC are a clear error); a custom CA bundle from
--- MARE_CA_CERTIFICATE, else SSL_CERT_FILE. `proxy`: this request's own HTTP(S) proxy (NO_PROXY
--- still applies); `connect_timeout_ms`: its connect timeout (default 30 s). `sse_max_line_bytes`
--- / `sse_max_event_bytes`: `next_event` fails with `malformed_response` once one SSE line, or one
--- event's lines together, exceed this many bytes (default 16 MiB each).
---@param opts {url: string, method?: string, headers?: table<string,string>, body?: string, json?: any, form?: table<string,string>, timeout_ms?: number, cancel?: mare.Token, idle_timeout_ms?: number, header_timeout_ms?: number, fresh?: boolean, proxy?: string, connect_timeout_ms?: number, sse_max_line_bytes?: number, sse_max_event_bytes?: number}
---@return mare.Response
function mare.http.request(opts) end
--- `retry-after-ms`, or `Retry-After` in seconds or as an HTTP date, in milliseconds.
---@param headers table<string,string>
---@return integer|nil
function mare.http.retry_after(headers) end

--- The system clipboard (SPEC §6.5.2; Codex clipboard_copy.rs): over SSH tmux's clipboard
--- (`tmux load-buffer -w -`) or OSC 52; locally the native clipboard, then PowerShell on WSL, then
--- the terminal. OSC 52 goes through the single write exit (or `/dev/tty` without a TUI) and is
--- capped at `max_osc52_bytes`; it can't be confirmed, so `verified = false` — never say "copied".
mare.clipboard = {}
---@type integer
mare.clipboard.max_osc52_bytes = 100000
---@async
---@param text string
---@return {ok: boolean, method?: "native"|"tmux"|"osc52"|"wsl", verified?: boolean, bytes: integer, error?: string}
function mare.clipboard.copy(text) end

---@class CopyService
--- The built-in `copy` plugin's service (SPEC §6.5.2), replaceable as a whole.
local CopyService = {}
--- Copy the Nth-last response (default 1): a code-block picker when it has code blocks.
---@async
---@param n? integer
function CopyService:last(n) end
--- Copy text, reporting the clipboard path used; emits `copy/done`.
---@async
---@param text string
---@param target? string what was copied, for the notice
---@return {ok: boolean, method?: string, verified?: boolean, bytes: integer, error?: string}
function CopyService:text(text, target) end
--- Write text to mare-copy-<time>.<ext> in the working directory; returns the path.
---@param text string
---@param lang? string
---@return string|nil
function CopyService:write(text, lang) end
--- Markdown source of the Nth-last response (1 = last), or nil.
---@param n? integer
---@return string|nil
function CopyService:response(n) end
--- Fenced code blocks of a Markdown text, in order.
---@param md string
---@return {lang: string, code: string, first: string}[]
function CopyService:blocks(md) end
--- Re-pad every GFM table so its columns line up (keeps alignment markers).
---@param md string
---@return string
function CopyService:align_tables(md) end
-- events: copy/request {text, kind?, from?} (asks the copy plugin to copy text: Ctrl+T `y`, /tree
-- `y`), copy/done {method = "native"|"tmux"|"osc52"|"wsl"|"file", bytes, target, ok, verified}

--- Requests that crash mare (SPEC §3.6 part four; core, survives restarts, bounded to 64 entries —
--- only ended entries are evicted, never a request still recovering).
mare.crash = {}
--- Durably mark a request in flight (persisted before it returns); a mark a dead process left
--- counts as one crash. The fingerprint is the stable request id (`llm` uses `"req:" .. id`).
---@async
---@param fingerprint string
---@return integer crashes so far
function mare.crash.begin(fingerprint) end
--- The attempt ended normally: the entry ends (kept, evictable) and its count is cleared.
---@async
---@param fingerprint string
function mare.crash.finish(fingerprint) end
--- The request was refused, not sent (crash limit): the entry ends (evictable) but keeps its
--- count, so the same request stays refused and the refusal is not counted as another crash.
---@async
---@param fingerprint string
function mare.crash.release(fingerprint) end

---@class mare.FileLockGuard
local FileLockGuard = {}
function FileLockGuard:release() end
--- Cross-process locks (e.g. credential refreshes shared by sub-agents).
mare.lock = {}
--- Exclusive lock on `path` (created if missing); `cancel` / `timeout_ms` only end the wait.
---@async
---@param path string
---@param opts? {timeout_ms?: number, cancel?: mare.Token}
---@return mare.FileLockGuard
function mare.lock.file(path, opts) end

--- mare's runtime state (`<state>/state.json`): locked, atomic read-modify-write; a corrupt file
--- is backed up to `state.json.bak` and never overwritten (the write fails instead).
mare.state = {}
--- The whole state (`{}` when missing); nil + error when the file is corrupt.
---@return table|nil state, string|nil err
function mare.state.read() end
--- `fn(state)` edits the table in place or returns a replacement; must not yield.
---@param fn fun(state: table): table|nil
---@return table
function mare.state.update(fn) end
--- Set (nil removes) one key.
---@param key string
---@param value any
function mare.state.set(key, value) end

--- MCP client (SPEC §2, official Rust SDK rmcp): stdio and streamable HTTP, OAuth via `oauth_begin`.
---@class mare.McpClient
local McpClient = {}
--- Server info from `initialize` (wire form: `serverInfo`, `capabilities`, `protocolVersion`).
---@return table
function McpClient:info() end
--- Every tool, all pages, in MCP wire form ({name, description?, inputSchema, annotations?}).
---@async
---@return table[]
function McpClient:tools() end
--- `tools/call`; the `CallToolResult` in wire form ({content, structuredContent?, isError?}).
---@async
---@param name string
---@param args? table
---@param opts? {timeout_ms?: number}
---@return table
function McpClient:call(name, args, opts) end
---@async
function McpClient:close() end
---@class mare.McpOAuthLogin
---@field url string open this in a browser
local McpOAuthLogin = {}
--- Wait for the loopback redirect and store the tokens (0600, `<state>/mcp-oauth/<key>.json`).
---@async
---@param timeout_ms? number default 300000
function McpOAuthLogin:finish(timeout_ms) end
--- true in development builds (debug assertions on)
---@type boolean
mare.debug_build = false
mare.mcp = {}
--- stdio: `{command, args?, env?, cwd?, env_include?, env_exclude?}` (scrubbed parent env, then
--- `env`); HTTP: `{url, headers?, bearer_token?, oauth? = key}`; `timeout_ms` bounds startup.
---@async
---@param spec table
---@return mare.McpClient
function mare.mcp.connect(spec) end
---@async
---@param url string
---@param key string credential name (the server's name)
---@return mare.McpOAuthLogin
function mare.mcp.oauth_begin(url, key) end
--- Forget stored OAuth tokens; true when something was removed.
---@param key string
---@return boolean
function mare.mcp.logout(key) end

--- `update-check` service (builtin plugin): one request to GitHub releases, none when disabled.
---@class UpdateCheckService
local UpdateCheckService = {}
---@return {latest: string, current: string, newer: boolean}|nil, string|nil reason
function UpdateCheckService.check() end
---@async
--- `ports`: the first free one is used; `on_bound(port)` runs once listening (build the redirect URL).
---@param opts {port?: integer, ports?: integer[], on_bound?: fun(port: integer), path?: string, host?: string, timeout_ms?: number, cancel?: mare.Token}
---@return {path: string, query: table<string,string>, port: integer}|nil, string|nil err
function mare.http.listen_once(opts) end
---@param s string
---@return string
function mare.http.url_encode(s) end
---@param base string
---@param query? table<string,string>
---@return string
function mare.http.build_url(base, query) end

mare.json = {}
---@param v any
---@param opts? {pretty?: boolean}
---@return string
function mare.json.encode(v, opts) end
---@param s string
---@return any|nil value, string|nil err
function mare.json.decode(s) end
---@param t? table
---@return table
function mare.json.array(t) end
mare.json.null = nil

mare.crypto = {}
---@param s string
---@return string hex
function mare.crypto.sha256(s) end
---@param n integer
---@return string
function mare.crypto.random_bytes(n) end
---@param n integer bytes
---@return string
function mare.crypto.random_hex(n) end
---@return string
function mare.crypto.uuid() end
---@return {verifier: string, challenge: string}
function mare.crypto.pkce() end
function mare.crypto.base64_encode(s) end
function mare.crypto.base64_decode(s) end
function mare.crypto.base64url_encode(s) end
function mare.crypto.base64url_decode(s) end

---@async
---@async
---@async
---@async
mare.text = {}
---@param pattern string
---@return mare.Regex|nil, string|nil
function mare.text.regex(pattern) end
---@param s string
---@param opts? {max_lines?: integer, max_bytes?: integer, keep?: "head"|"tail"|"middle", max_line_chars?: integer}
---@return string, {truncated: boolean, total_lines: integer, shown_lines: integer, omitted_lines: integer}
function mare.text.truncate(s, opts) end
--- The first (`keep = "head"`, default) or last `n` units of `s`, never splitting a UTF-8
--- sequence. `unit = "bytes"` (default): at most `n` bytes, the cut moved inward to a character
--- boundary; `unit = "chars"`: `n` code points (raw bytes when `s` isn't valid UTF-8).
---@param s string
---@param n integer
---@param opts? {keep?: "head"|"tail", unit?: "bytes"|"chars"}
---@return string
function mare.text.cut(s, n, opts) end
--- The one token estimate (compaction, /context, providers): a string is bytes / 4; a table is
--- its JSON size with each inline image counted as `image_tokens`, not its base64 payload.
---@param s string|table
---@return integer
function mare.text.tokens(s) end
--- Estimated tokens of one inline image (pi ESTIMATED_IMAGE_CHARS / 4).
---@type integer
mare.text.image_tokens = 1200
--- Parse the first document of a YAML 1.2 stream (yaml-rust2) into Lua values.
---@param s string
---@return any value, string? err
function mare.text.yaml(s) end
--- A leading `---` YAML block (SKILL.md, prompt templates). BOM and CRLF are normalised; a block
--- that isn't valid YAML is read as `key: value` lines and `warning` says why.
---@param text string
---@return table fields, string body, string? warning
function mare.text.frontmatter(text) end
---@param s string
---@return integer
function mare.text.width(s) end
---@param s string
---@param w integer
---@return string
function mare.text.trunc_width(s, w) end
---@param s string
---@return string
function mare.text.sanitize(s) end
---@param query string
---@param items string[]
---@param limit? integer
---@return string[]
function mare.text.fuzzy(query, items, limit) end
---@param content string
---@param old string
---@param new string
---@param all? boolean
---@return string|nil, string|nil
function mare.text.replace(content, old, new, all) end
---@param patch string
---@param opts? {dry_run?: boolean}
---@return {changes: {path: string, kind: string, move_to?: string, old?: string, new?: string}[], summary: string}|nil, string|nil
function mare.text.apply_patch(patch, opts) end
---@param old string
---@param new string
---@param opts? {context?: integer, path?: string}
---@return string
function mare.text.diff(old, new, opts) end
---@return integer added, integer removed
function mare.text.diff_stats(old, new) end
---@param s string
---@return string[]
function mare.text.split_lines(s) end

--- POSIX-shell word splitting (nil when quoting is malformed) and whether the command uses
--- compound syntax outside quotes (`;` `&` `|` `<` `>` newline, `$(…)`, backticks). Command rules
--- must never match a compound command by its first words.
---@param cmd string
---@return string[]|nil argv, boolean compound
function mare.text.shell_split(cmd) end
--- Parse a shell command into plain-word segments joined by `&&` `||` `;` `|` (SPEC §5.9 part
--- five). `analyzable = false` (with `reason`) for substitutions, expansions, subshells,
--- redirections other than fixed sinks (`/dev/null`, `2>&1`), `eval`, nested shells beyond one
--- `bash -c '…'` level, syntax errors, unknown syntax or an exhausted budget. `script` is the
--- inner script of a `bash -lc '…'` / `pwsh -Command '…'` wrapper. PowerShell uses a
--- conservative lexer (plain words, `|`, `;` only).
---@param cmd string
--- `safe_sinks`: extra fixed redirect targets that keep a command analyzable (e.g. "/dev/stderr").
---@param opts? {shell?: "bash"|"powershell", budget_ms?: integer, max_nodes?: integer, safe_sinks?: string[]}
---@return {analyzable: boolean, reason?: string, segments: {argv: string[], op?: "&&"|"||"|";"|"|"}[], script?: string}
function mare.text.shell_parse(cmd, opts) end
--- Built-in dangerous-command rules (Codex command_safety; SPEC §5.9 part 5.5): the rule a
--- command hits ("forced_rm": rm -f/--force or find -delete anywhere, through sudo/env/trap/
--- bash -c/heredocs/command/exec/nohup/timeout/xargs/find -exec; a script too long to parse or
--- with a syntax error falls back to a plain word scan, so it fails closed;
--- "windows_force_delete": Remove-Item -Force, del /f, rd /s /q — on Windows or for PowerShell),
--- or nil; plus every literal command in the script (argv lists) so plugins can add their own.
---@param cmd string
---@param opts? {shell?: "bash"|"powershell"}
---@return string|nil rule, string[][] commands
function mare.text.dangerous(cmd, opts) end

--- Tasks, channels, sleeping and clocks. Timers (one-shot and periodic) are `ctx:after(ms, fn)` and
--- `ctx:every(ms, fn)`: they belong to the plugin, so unloading or reloading it cancels them; the
--- returned `mare.Task` cancels one early with `:abort()`, and an error in `fn` is shown in the UI
--- without stopping an `every` timer (return `false` to stop it).
mare.task = {}
---@param fn async fun(...): any
---@return mare.Task
function mare.task.spawn(fn, ...) end
---@async
---@param ms number
---@param cancel? mare.Token
---@return boolean elapsed false when cancelled
function mare.task.sleep(ms, cancel) end
---@return {send: fun(self, v: any): boolean}, {recv: async fun(self): any, try_recv: fun(self): any}
function mare.task.channel() end
---@return mare.Token
function mare.task.token() end
--- Run functions concurrently; returns the index and results of the first to finish.
---@async
---@param ... async fun(): any
---@return integer, any ...
function mare.task.select(...) end
---@async
---@param ms number
---@param fn async fun(...): any
---@return boolean finished, any ...
function mare.task.timeout(ms, fn, ...) end
---@return number epoch ms
function mare.task.now() end
---@return number monotonic ms
function mare.task.clock() end
---@async
function mare.task.yield() end

---@async
mare.store = {}
---@type string
mare.store.root = ""
--- Open a session for writing (SPEC §3.6): a non-blocking flock on `<path>.lock` (re-checked
--- against the inode at that path) first, then strict validation and migration of an old
--- format (keeping `<path>.v<N>.bak`) — all under the lock. Fails with "session locked by
--- another process", "session is already open in this process" (a second open here is refused
--- until the first handle is closed) or "session file is corrupt" (file untouched). A torn final
--- entry is cut before the first append. With a resume checkpoint in the session index (length
--- + mtime), only the part after it is validated when it still holds — an optimization that
--- assumes only mare appends; `mare doctor` parses every session in full. Appends are plain
--- writes; `sync = true` (semantic boundaries) fsyncs, and a failed write or fsync truncates back
--- to before it. `append_batch` writes several entries at once; `checkpoint()` records a
--- checkpoint (also done on close); `close()` releases the session now.
--- `existing = true` (resume): a missing file fails with "session file not found" and nothing
--- is created — a stale path never becomes a new, headerless session.
---@param path string
---@param opts? {existing?: boolean}
---@return {append: fun(self, entry: table, opts?: {sync?: boolean}), append_batch: fun(self, entries: table[], opts?: {sync?: boolean}), flush: fun(self): boolean, close: fun(self), path: fun(self): string, checkpoint: async fun(self): boolean, stats: fun(self): {scanned_from: integer, checkpoint_mismatch: boolean, torn_bytes: integer}}
function mare.store.open(path, opts) end
--- Read all entries, lock-free, up to the end as of the call; an unterminated final entry
--- (still being written, or torn) never counts. Strict: any other unparseable line is an error
--- ("session file is corrupt"). `lenient = true` (read-only views of a damaged file)
--- skips bad lines and returns how many. Never migrates or rewrites the file. The file is
--- stat'ed (inode, length, mtime) before and after; if it changed it is read once more —
--- `stable = false` means it still changed: mark the read-only view unstable, never fork from it.
---@async
---@param path string
---@param opts? {lenient?: boolean}
---@return table[] entries, integer skipped, integer intact, boolean stable
function mare.store.read(path, opts) end
---@async
---@param dir string
---@return {path: string, header?: table, mtime: number, size: integer}[]
function mare.store.list(dir) end
--- Every file of a session: the session file, its lock file, migration backup, attachments,
--- snapshot journal and sub-agent sessions (`<dir>/agents/<run>/` naming it as parent).
---@param path string
---@return string[]
function mare.store.files(path) end
--- Delete a session and everything in `files(path)` under its lock: refused ("session locked
--- by another process" / "already open in this process") while it is open. The index is the
--- caller's: `index_append({id = id, path = path, deleted = true})` (never rebuild it).
---@async
---@param path string
---@return boolean ok, string? err
function mare.store.delete(path) end
---@param cwd string
---@return string
function mare.store.dir(cwd) end
--- Reverse read back to the latest compaction (and the message it keeps from). Strict and
--- read-only like `read`.
---@async
---@param path string
---@return {entries: table[], partial: boolean, stable: boolean, header?: table}
function mare.store.read_from_compaction(path) end
---@async
---@param path string
---@param n integer
---@return table[] last n entries
function mare.store.read_tail(path, n) end
--- A row of the session index (`<sessions dir>/index.sqlite`, SPEC §6.7): metadata derived
--- from the session file, which stays the only source of truth (the index can be rebuilt).
---@class mare.store.IndexRow
---@field id string
---@field path string
---@field kind "main"|"fork"|"agent"
---@field cwd string
---@field project_root? string nearest ancestor of `cwd` holding `.git`
---@field parent_session? string the fork origin / the sub-agent's owner
---@field run_id? string sub-agent run
---@field title? string the last `name` entry (a sub-agent: its label)
---@field preview? string the first own prompt
---@field labels? string[] the session tree's labels
---@field archived boolean
---@field archived_at? number ms
---@field model? string
---@field provider? string
---@field git_branch? string
---@field created number ms
---@field updated number last message, ms
---@field seq integer activity order (higher = more recent)
---@field messages integer
---@field tokens_in integer
---@field tokens_out integer
--- After appending to a session file, bring its index row up to date with the file: every
--- field is derived from the file (a catch-up parses only what was appended), `cwd` records
--- where a live writer runs. The row moves to the top when it gained messages; a `name`,
--- `label` or `archive` entry changes its column only. `{id, path, deleted = true}`: the
--- session was deleted, drop its row (and its sub-agents'). Multi-process safe.
---@async
---@param entry {path?: string, cwd?: string, id?: string, deleted?: boolean}
---@return mare.store.IndexRow? row
function mare.store.index_append(entry) end
--- Sessions from the index, newest first (by `seq`); built from the session files on first
--- use. When the index can't be opened the session files are scanned instead (slower, logged).
--- `scope`: "all" (default), "cwd" (`cwd`, default `mare.cwd`), "project" (the same
--- `project_root`); `archived`: false (default), true, "any"; `kind`: "session" (default: main
--- sessions and forks), "main", "fork", "agent", "any"; `nonempty`: only sessions with messages;
--- `id`, `id_prefix`, `parent`: exact filters; `limit`, `offset`: one page. Returns the page and
--- how many rows match in all.
---@async
---@param opts? {scope?: "all"|"cwd"|"project", cwd?: string, archived?: boolean|"any", kind?: "session"|"main"|"fork"|"agent"|"any", nonempty?: boolean, id?: string, id_prefix?: string, parent?: string, limit?: integer, offset?: integer}
---@return mare.store.IndexRow[] rows
---@return integer total
function mare.store.index_read(opts) end
--- Make the index agree with the session files: unchanged files are only stat'ed, changed ones
--- caught up, unknown ones added, rows of deleted files dropped (the session plugin runs it in
--- the background at startup).
---@async
---@return {files: integer, updated: integer, removed: integer, failed: integer}
function mare.store.index_reconcile() end
--- Re-derive every row from the session files in one transaction (order and resume
--- checkpoints kept). Returns the row count.
---@async
---@return integer count
function mare.store.index_rebuild() end
--- Why the index had to be rebuilt in this process (a damaged file or a schema version
--- change), once; nil when it wasn't or the reason was handed out.
---@return string? reason
function mare.store.index_notice() end
---@async
---@param path string
---@param query string
---@return boolean
function mare.store.file_contains(path, query) end

mare.agent = {}
--- Run an independent agent loop in a new VM + thread.
---@param opts {prompt: string, model?: string, effort?: string, system?: string, cwd?: string, tools?: string[], messages?: table[], config?: table}
---@return {next_event: async fun(self): {name: string, payload: any}|nil, wait: async fun(self): {text: string, messages: table[], usage: table, error?: string}, cancel: fun(self), steer: fun(self, text: string): boolean}
function mare.agent.spawn(opts) end
--- The sub-agent rule the parent's approval dialog showed and the user chose to remember, once,
--- by the `rule_token` of its `tool/approval-result` (the permissions plugin persists it).
---@param token integer
---@return table|nil rule
function mare.agent.take_rule(token) end
--- In a sub-agent sharing its parent's permission configuration (the tools service calls it):
--- lift the inherited ceiling for this allowed call when the parent's rules allow it too.
---@async
---@param call table the frozen call (id, approval_key, name, arguments, cwd)
---@param info table
---@return boolean lifted
function mare.agent.rule_lift(call, info) end

---@class mare.Sandbox
local Sandbox = {}
---@async
---@param code string
---@return {result: any, output: string}|nil result
---@return string|nil err
function Sandbox:run(code) end

mare.sandbox = {}
--- Whitelist VM for codemode: only table/string/math/utf8/coroutine + exposed functions.
---@param opts? {expose?: table<string, any>, timeout_ms?: number}
---@return mare.Sandbox
function mare.sandbox.new(opts) end

mare.ui = ui

-- ---------------------------------------------------------------------------
-- configuration (init.lua; SPEC §9)
-- ---------------------------------------------------------------------------

---@class mare.SetupOpts
---@field model? string "provider/id"
---@field effort? "off"|"minimal"|"low"|"medium"|"high"|"xhigh"|"max"
---@field theme? table<mare.StyleName, string|mare.Style>
---@field keys? table<string, string|false> key → action shorthand
---@field models? table<string, table> per-model overrides, e.g. ["openai/gpt-6.1-terra"] = { context_window = 921000 }
---@field notify? "always"|"unfocused"|"never"
---@field scroll_lines? integer
---@field editor? string external editor for Ctrl+G (default $VISUAL/$EDITOR)

--- Layers, lowest first: defaults < state.json < user init.lua < project .mare/init.lua
--- < env `MARE_<NAME>` < CLI `--set name=value`. Unknown names / wrong types only warn
--- (did-you-mean), they never fail; `/config` shows each value with its source and file:line.
---@param opts mare.SetupOpts
function mare.setup(opts) end
--- Override a plugin's default config (lazy.nvim merge: tables merge recursively, lists replace).
---@param name string
---@param overrides table
function mare.plugin(name, overrides) end
--- Hide a configuration path and all its descendants in `/config` diagnostics (for example,
--- `plugins.myplugin.private_value`). This does not encrypt the configuration or redact arbitrary
--- plugin output. Marks are retained during config reloads.
---@param path string
function mare.config_sensitive(path) end
---@return table<string, boolean>
function mare.config_sensitive_paths() end

---@class mare.OptionInfo
---@field type string
---@field default any
---@field desc string
---@field sensitive? boolean hide this entire option in configuration diagnostics
--- Registry of core options (name → type/default/description).
---@type table<string, mare.OptionInfo>
mare.options = {}
--- Core options, Neovim `vim.o` style: reads fall back to the default; writes are checked
--- and take effect immediately (an `option/changed` event is emitted).
---@type mare.SetupOpts
mare.o = {}

---@class mare.builtins
---@field profile? "minimal" only agent, llm, the current provider, tools, session, context, ui, statusline, commands, theme-default
mare.builtins = {}
--- Don't load these built-in plugins (a user plugin of the same name may replace them).
---@param names string[]
function mare.builtins.disable(names) end
---@param names string[]
function mare.builtins.enable(names) end

--- Subscribe to a kernel event from init.lua, e.g. `mare.on("model/changed", function(e) ... end)`.
--- Handlers are dropped and re-registered on `/reload config`.
---@param event string
---@param fn fun(payload: any): any
function mare.on(event, fn) end

mare.prompt = {}
---@class mare.PromptSection
---@field name string
---@field text string|fun(): string?
---@field order? integer
--- Add (or replace) a system-prompt section.
---@param def mare.PromptSection
function mare.prompt.section(def) end
--- Remove a system-prompt section by name (global and agent-specific variants).
---@param name string
function mare.prompt.remove(name) end

mare.command = {}
--- `/short` runs `/target ...`.
---@param short string
---@param target string
function mare.command.alias(short, target) end
--- A package declaration (SPEC §3.3, lazy.nvim spec). `"owner/repo"`, `"owner/repo:subdir"` or a
--- table; with no version field the newest semver tag is used, else the default branch.
--- A package declared more than once is merged: the last write wins for single values and
--- `opts` (deep merge); `dependencies` and `only` are merged; any `enabled = false` disables it
--- (and the dependencies only it needs); a package only declared `optional = true` is dropped.
---@class mare.PackageSpec
---@field [1]? string "owner/repo", "owner/repo:subdir" or a git URL
---@field name? string the shown name next to [1] (lazy.nvim); the source itself when there is no [1]
---@field url? string clone URL (default https://github.com/<owner/repo>.git)
---@field only? string[] plugins of a monorepo to load
---@field subdir? string
---@field version? string semver range over the tags ("^1.2")
---@field tag? string
---@field branch? string
---@field commit? string an exact commit (upgrade leaves it)
---@field rev? string any revision; "=<commit>" is an exact pin
---@field pin? boolean upgrade leaves it alone
---@field opts? table<string, table>|fun(pkg: {name: string}, opts: table): table? per plugin: defaults under that plugin's options (deep-merged, the last declaration wins; mare.plugin wins over all); a function gets the opts so far and returns new ones (or changes them in place)
---@field opts_extend? string[] dotted paths in opts ("todo.sources") whose lists are appended across declarations instead of replaced
---@field config? true|fun(pkg: {name: string, dir: string, subdir?: string}, opts: table) runs after the package's plugins load (again after /reload); true = the default (opts already reach the plugins). Not run for a package that isn't installed or can't load
---@field init? fun(pkg: {name: string, dir: string, subdir?: string}) runs before the package's plugins load
---@field optional? boolean only counts when the package is declared elsewhere too
---@field submodules? boolean false: don't fetch git submodules
---@field enabled? boolean|fun(spec: mare.PackageSpec): boolean false: neither installed nor loaded (its lock entry stays)
---@field dependencies? (string|mare.PackageSpec)[] loaded first (declared too)
---@field dir? string a local directory (lazy.nvim `dir`): loaded from there, never installed
---@field import? string modules under the config dir's `lua/`: `lua/<import>.lua`, `lua/<import>/init.lua`, `lua/<import>/*.lua`, `lua/<import>/<dir>/init.lua`, each returning declarations; imported once, cycles and nesting deeper than 16 are refused; may carry `enabled`
---@param list (mare.PackageSpec|string)[]
function mare.packages(list) end

--- State that survives `/reload` and is gone when mare exits (SPEC §3.6 part five; WezTerm
--- `wezterm.GLOBAL`, Neovim `vim.g`). Strings, numbers, booleans and tables only; reads return
--- copies; no lock — key by plugin name (`mare.g["my-plugin"]`).
---@type table<string, any>
mare.g = {}

--- File snapshot journal (SPEC §5.4.1): core backs files up before tools write, remove or
--- rename them. The `changes` plugin points it at the session and starts turns.
mare.snapshot = {}
---@param opts {dir: string, cap_bytes?: integer}|nil nil turns it off
function mare.snapshot.configure(opts) end
---@param id string later captures belong to this turn
function mare.snapshot.begin_turn(id) end
---@return {turn: string, files: {path: string, before?: string|false, after?: string|false, missing?: boolean}[]}[]|nil
function mare.snapshot.turns() end
---@param hash string a backup's hash
---@return string|nil content nil when trimmed
function mare.snapshot.content(hash) end
--- Restore files touched in `turn` or later to their content before it. Files changed outside
--- mare since are `conflicts` (left alone unless `force`); links now are `refused`; trimmed
--- backups are `missing`.
---@async
---@param turn string
---@param opts? {force?: boolean}
---@return {restored: string[], conflicts: string[], missing: string[], refused: string[], failed: {path: string, error: string}[]}
function mare.snapshot.restore(turn, opts) end

--- Package manager for `/pkg` (SPEC §3.3); the same operations as `mare pkg …`.
mare.pkg = {}
---@async
---@return {name: string, display: string, url: string, dir: string, local: boolean, installed: boolean, disabled: boolean, commit?: string, locked?: string, branch?: string, dirty: boolean, problem?: string, constraint?: string}[] commit: what is checked out (HEAD); locked: the lock's
function mare.pkg.status() end
---@async
---@param action "sync"|"upgrade"|"restore"|"clean"|"log"|"diff"
---@param name? string only this package (log / diff need it)
---@param opts? {on_line?: fun(line: string), cancel?: mare.Token} on_line: the log as it comes; cancel stops git
---@return {ok: boolean, log: string[], error?: string}
function mare.pkg.run(action, name, opts) end
--- The extras catalog with `enabled` / `recommended` for this project (LazyVim extras).
---@async
---@return {name: string, plugin: string, source: string, category: string, description: string, required: string[], optional: string[], conflicts: string[], extras: string[], needed_by: string[], enabled: boolean, managed: boolean, recommended: boolean, recommend_lua?: string, version?: string, news?: string}[]
function mare.pkg.extras() end
--- `mare doctor` checks: git and its version, the lock, plugin names defined twice.
---@async
---@return {name: string, ok: boolean, detail: string}[]
function mare.pkg.doctor() end
--- Files whose change means "/reload to apply" (init.lua, extras.json, a trusted .mare/init.lua).
---@return string[]
function mare.pkg.watched() end
---@async
---@param name string "category.name"
---@param on boolean
---@return true|nil ok
---@return string? err a conflict with an enabled extra
function mare.pkg.set_extra(name, on) end
---@async
---@return {ok: boolean, log: string[], error?: string}
function mare.pkg.fetch_catalog() end
---@return string text mare's NEWS.md
function mare.pkg.mare_news() end
--- The installed packages' `skills/`, `prompts/`, `themes/` or `types/` directories, in load
--- order (SPEC §3.3 part two; context reads skills and prompts, theme-default themes).
--- Empty under `--no-user-plugins` (`mare.no_user_plugins`): no package loads, nor its content.
---@param kind "skills"|"prompts"|"themes"|"types"
---@return {name: string, dir: string}[]
function mare.pkg.dirs(kind) end
---@type string
mare.pkg.extras_repo = "signalridge/mare-plugins"

---@class ChangesService
local ChangesService = {}
---@return {turn: string, label: string, shell: boolean, files: table[]}[]
function ChangesService:turns() end
---@param turn string
---@param opts? {force?: boolean}
function ChangesService:rewind(turn, opts) end

---@class PkgService
local PkgService = {}
--- Show NEWS.md sections for mare / enabled extras whose version changed since last seen.
---@return string[] titles shown
function PkgService:news() end

mare.tool = {}
---@class mare.CommandToolParam
---@field type? "string"|"integer"|"number"|"boolean"
---@field required? boolean
---@field default? any
---@field description? string
---@class mare.CommandTool
---@field name string
---@field description string
---@field command string[] argv template; "{param}" placeholders are filled from arguments
---@field params? table<string, mare.CommandToolParam>
---@field timeout_ms? number
--- Register a tool that runs a command template (SPEC §5.6).
---@param def mare.CommandTool
function mare.tool.command(def) end
--- Override the model-facing description of a tool.
---@param name string
---@param text string
function mare.tool.describe(name, text) end
mare.tools = {}
---@param names string[]
function mare.tools.disable(names) end

---@class mare.ModelDef
---@field provider string
---@field id string
---@field name? string
---@field context_window? integer measured input limit
---@field max_output? integer
---@field reasoning? boolean
---@field efforts? string[]
---@field cost? {input?: number, output?: number, cache_read?: number, cache_write?: number} USD per 1M tokens
---@field edit_tool? "apply_patch"|"replace"
--- Add a model or override fields of a built-in one.
---@param def mare.ModelDef
function mare.model(def) end

---@class mare.ProviderOpts
---@field base_url? string e.g. a proxy
--- "ENV_NAME", a literal key, or a key helper: a command whose stdout is the key (or JSON
--- {key|token, expires_at}); run one at a time, cached until `refresh_interval_ms` / `expires_at`,
--- and run again after a 401
---@field api_key? string|{cmd: string[], refresh_interval_ms?: integer}
--- Configure a provider (endpoint / credentials).
---@param name string
---@param opts mare.ProviderOpts
function mare.provider(name, opts) end

-- ---------------------------------------------------------------------------
-- customizable UI (SPEC §6.6)
-- ---------------------------------------------------------------------------

--- Set (or with one argument, read) a named style.
---@param name mare.StyleName
---@param spec? mare.Style|string
---@return table|nil
function ui.style(name, spec) end
---@return mare.StyleName[]
function ui.styles() end
--- Set a theme default (not recorded as an explicit override; themes use this).
---@param name string
---@param spec table
function ui.theme_style(name, spec) end
--- Explicit `mare.ui.style` calls, which win over any theme.
---@return table<string, table>
function ui.style_overrides() end
--- Drop the explicit override of `name` and restore `spec` as its default.
---@param name string
---@param spec? table
function ui.reset_style(name, spec) end
---@param prompt string
---@param default? boolean
---@return boolean
function ui.confirm(prompt, default) end
---@param t {prompt?: string, placeholder?: string, busy_placeholder?: string, border?: mare.StyleName}
function ui.editor_config(t) end
--- Register a renderer. kind: "tool:<name>", "message:user", "message:assistant", "message:thinking".
---@param kind string
---@param r mare.Renderer
function ui.renderer(kind, r) end
--- The topmost renderer registered for `kind`, or nil.
---@param kind string
---@return {compact?: function, expanded?: function}?
function ui.get_renderer(kind) end

---@class mare.Renderer
---@field compact? function (call, result) or (text) → mare.Node
---@field expanded? function same arguments, for Ctrl+T

---@class mare.ui.UserMessage
ui.UserMessage = {}
---@param text string
---@return mare.Node
function ui.UserMessage:render(text) end

--- The dim line closing each turn ("worked 4s · 1.2k tokens · 02:46" / "interrupted after 4s").
---@class mare.ui.TurnEnd
ui.TurnEnd = {}
---@param info {secs: number, interrupted: boolean, failed: boolean, output_tokens: integer, clock: string}
---@return mare.Node? nil shows nothing
function ui.TurnEnd:render(info) end

---@class mare.ui.AssistantMessage
---@field render? fun(self, text: string): mare.Node replace the finished message (streaming stays native)
ui.AssistantMessage = {}
---@return string
function ui.AssistantMessage:marker() end

---@class mare.ui.Thinking
ui.Thinking = {}
---@param text string
---@param secs number
---@return mare.Node
function ui.Thinking:render(text, secs) end
---@return mare.Node
function ui.Thinking:expanded(text, secs) end

---@class mare.ui.Notice
ui.Notice = {}
---@return mare.Node
function ui.Notice:render(text, level) end

---@class mare.ToolCallInfo
---@field summary string e.g. "Read(src/main.rs)"
---@field tool? table tool definition
---@field text? string result text
---@field live? string streaming output while running

---@class mare.ui.ToolCall
---@field tenses table<string, string[]> lower-case tool name → { present, past } verb ("Reading", "Read")
ui.ToolCall = {}
--- The tool's verb for `state`: present while running, past when done; nil when it has none.
---@param name string
---@param state "running"|"ok"|"error"
---@return string?
function ui.ToolCall:verb(name, state) end
---@param summary string
---@param state "running"|"ok"|"error"
---@return mare.Node
function ui.ToolCall:header(summary, state) end
---@param node mare.Node
---@return mare.Node
function ui.ToolCall:body(node) end
---@return mare.Node
function ui.ToolCall:result_text(text, is_error, expanded) end
---@param call {id: string, name: string, arguments: table}
---@param result? {content: any, is_error?: boolean, details?: table}
---@param expanded boolean
---@param info mare.ToolCallInfo
---@return mare.Node
function ui.ToolCall:render(call, result, expanded, info) end

---@class mare.ui.Status
---@field LEFT integer
---@field RIGHT integer
---@field sep string
ui.Status = {}
---@param fn fun(self): mare.Node
---@param order? integer
---@param side? integer ui.Status.LEFT|ui.Status.RIGHT
---@return integer id
function ui.Status:children_add(fn, order, side) end
---@param id integer
---@param side? integer
function ui.Status:children_remove(id, side) end
---@return mare.Line left, mare.Line right
function ui.Status:render() end
--- Install the function that pushes the rendered status bar to the core (UI plugins).
---@param fn fun()
function ui.Status.set_redraw(fn) end

---@class mare.ui.Editor
---@field prompt string
---@field placeholder string
---@field busy_placeholder string
---@field border mare.StyleName
ui.Editor = {}
function ui.Editor:apply() end

---@alias mare.KeyAction "interrupt"|"transcript"|"clear-or-quit"|"quit-if-empty"|"quit"|"redraw"|"suspend"|"steer"|"history-search"|"external-editor"|"paste-image"|"follow-up"|"complete"|"newline"|string|fun()
mare.keymap = {}
--- Bind a key (Neovim `vim.keymap.set`). mode: "editor" (or a list of modes). key: "<C-t>",
--- "<M-CR>", "ctrl+t", ... `unique = true` raises when the key is already bound in that mode.
--- The handle undoes the binding (`handle:remove()`).
---@param mode string|string[]
---@param key string
---@param action mare.KeyAction
---@param opts? {desc?: string, unique?: boolean}
---@return {key: string, entry: table, entries: table[], remove: fun(self)}
function mare.keymap.set(mode, key, action, opts) end
---@param mode string
---@param key string
function mare.keymap.del(mode, key) end
---@return {key: string, mode: string, desc: string}[]
function mare.keymap.list() end
--- Tool execution context (SPEC §3.6). The tools service runs every tool call through
--- `run`; inside it every mare.fs / proc / http / net / store call (also from tasks and
--- coroutines it starts) is checked by core against the sandbox policy.
mare.exec = {}
--- Run `fn(...)` tagged with `ctx` (an outer context is never replaced).
---@async
--- `approval_key` names the frozen call (tools service): in a sub-agent, a call the parent
--- approved is matched by it and escapes the inherited ceiling (SPEC §5.9 part six).
---@param ctx {tool: string, call_id?: string, approval_key?: string, cwd?: string, sandbox?: any, unconfined?: boolean}
---@param fn async fun(...): ...
function mare.exec.run(ctx, fn, ...) end
--- The calling code's context (nil outside tool calls). `denials` lists refusals so far.
---@return {tool: string, call_id?: string, denials?: {sandbox_denied: string, path?: string, host?: string, op: string}[]}|nil
function mare.exec.current() end
--- Raise if `op` ("write"|"read"|"network") on `target` is refused for the calling code.
---@param op string
---@param target string
function mare.exec.check(op, target) end

--- Remove a specific binding returned by `set`.
---@param handle {key: string, entry: table, entries?: table[]}
function mare.keymap.remove(handle) end
--- The Lua function bound under an action id (from `set`), or nil.
---@param id string
---@return function?
function mare.keymap.callback(id) end

--- Where each effective config value came from: `{ [key] = {layer, file?, line?} }`.
---@return table<string, {layer: string, file?: string, line?: integer}>
function mare.config_sources() end
--- Config warnings (unknown names, wrong types) with file:line.
---@return string[]
function mare.config_warnings() end
--- Re-run init.lua and reload plugins whose options changed (`/reload config`).
---@return {changed: string[], reloaded: string[], warnings: string[]}
function mare.reload_config() end
--- Full reload (`/reload`): init.lua again, newly declared packages installed and their
--- plugins started, plugins of removed packages disposed, everything else reloaded (a plugin
--- whose new definition fails keeps the old one), packages' config() again. Also emitted as
--- `reload/done`.
---@async
---@return {added: string[], removed: string[], replaced: string[], reloaded: string[], notices: string[]}
function mare.reload() end

---@class mare.RequestLease
local RequestLease = {}
--- Give the lease back now (also done when its `<close>` variable goes out of scope, or on GC).
function RequestLease:release() end
--- The request gate (SPEC §3.6 part five): a model request holds this lease from assembly through
--- streaming, so no `/reload` or `/reload config` replaces plugins under it. Refused while a
--- reload is running or incomplete, while startup blocks requests, or while another request
--- holds it — returns nil and the reason. Hold it in a `<close>` variable:
--- `local lease <close> = assert(mare.request_lease())`. Tools run after it is released.
---@return mare.RequestLease? lease
---@return string? reason
function mare.request_lease() end
--- The host's reload state as an opaque string: it changes with every config or plugin reload
--- (and while one is running or incomplete). Compare it with an earlier value to tell whether a
--- cached decision (e.g. a tool approval) predates a reload. `"closed"` once the host is gone.
---@return string
function mare.reload_version() end
--- Deprecated alias of `mare.request_lease` (removed in mare 0.2).
---@deprecated
---@return mare.RequestLease? lease
---@return string? reason
function mare._request_lease() end
--- Deprecated alias of `mare.reload_version` (removed in mare 0.2).
---@deprecated
---@return string
function mare._reload_version() end
--- Mark an API deprecated (Neovim `vim.deprecate`): call it from the old function; warns once
--- per call site, naming the caller. Returns the message, or nil when already shown.
---@param old string
---@param new? string
---@param version? string the mare version that removes it
---@return string?
function mare.deprecate(old, new, version) end
--- Bytecode cache (Neovim `vim.loader`, ~/.cache/mare/luac).
mare.loader = {}
--- Drop the whole cache, or one source file's entry. Returns how many entries were removed.
---@param path? string
---@return integer
function mare.loader.reset(path) end
--- Drop entries for another mare version or a changed / missing source (also done at most
--- daily on startup).
---@return integer
function mare.loader.prune() end

-- Events (ctx:on): app/ready, app/shutdown (every clean exit: /quit, Ctrl+D, double Ctrl+C,
--   headless end, SIGTERM/SIGHUP — listeners are awaited), session/start {id, path, resumed},
-- session/new {id, path}, session/loaded, session/changed {id, path, reason =
--   "resume"|"new"|"fork"} (path = the session JSONL file, fixed before its first write),
-- agent/start {text, continue?, notification?, turn_id}, agent/turn-start {turn} (before
-- context/transform and request/build),
-- agent/turn-end {message, results, usage}, agent/stream (chunked), agent/message,
-- agent/tool-start {call = {id, name, arguments}}, agent/tool-update, agent/tool-end,
-- agent/end {messages, error}, agent/error {error},
-- agent/persist (bail {message, durable}: the session stores the message),
-- agent/request / agent/request-end / agent/request-aborted (bail {request_id, attempt, durable}:
--   the request markers the session stores, SPEC §3.6 part four), agent/request-resumed
--   {request_id, attempt, clean?}, repeat-guard/reminder {tool, count},
-- agent/turn-stopping (bail: return a message to keep the loop going),
-- tool/before (policy: (call, {side_effect, idempotent, unconfined}) — vote deny/ask/allow;
--   an allow/ask vote may carry `sandbox` = the per-call policy), tool/approval (policy, same
--   args + the tool/before verdict: answers an "ask" with allow | allow_session | allow_amend
--   (+ amendment) | deny | abort; without listeners the TUI asks, headless denies; an RPC host
--   with capabilities.approvals answers via approval.request),
-- tool/approval-result {call, info, decision, amendment?, source = "policy"|"user"|"none"|"rule",
--   rule_token? (a sub-agent's remembered rule: see mare.agent.take_rule)}
--   (what was decided — the permissions plugin caches allow_session / persists amendments),
-- net/approval (policy {host, port}: a sandboxed command wants a host outside the network
--   allow list; nobody listening = refused; allow_session / allow_amend are cached per
--   session and host:port in core), net/approval-result {host, port, decision},
-- agent/tool-state (bail {call_id, name, state = "prepared"|"started"|"completed", side_effect,
--   idempotent}; the session stores it durably),
--   PERSISTENCE ACKNOWLEDGEMENT: a listener of agent/persist, agent/request,
--   agent/request-end, agent/request-aborted or agent/tool-state that stores the record must
--   return exactly `true` (stored) or `{error = "..."}` (failed). Any other value — `nil`,
--   `{ok = true}`, a string — counts as "not acknowledged": in a persistent session (anything but
--   --no-session and child agents) that is a persistence fault — the record is kept and retried,
--   no automatic request retry happens and every tool call is refused ("Not run: the session
--   can't be saved") until a write is acknowledged. A replacement session store must follow this.
-- request/prepare {model, cancel} (before the first request of each prompt: refresh what it needs),
-- request/ready {model} (policy: a deny/error/timeout prevents the built-in agent from sending;
--   replacement agents must call and honor it to provide the same readiness contract). Both run
--   in a fixed order (SPEC §3.6 part six): the host's vote (priority math.maxinteger: config error,
--   packages, blocking plugin failures, reloads), then llm (300: model, provider, credentials,
--   token refresh), mcp (200: required servers), context (100: the system prompt), then listeners
--   without a priority (0) — the first deny is the reason shown as "not sent: <reason>",
-- tool/after (waterfall; result.sandbox_denials = refusals recorded by the core policy layer),
-- workspace/changed, input/submit, input/follow-up, input/complete (bail),
-- input/transform / context/transform / request/build / context/system (waterfall),
-- llm/model-changed, model/changed {model, ref, provider, id}, llm/retry, usage/changed,
-- llm/usage {usage = {input, output, cache_read, cache_write}, model (ref), provider,
--   subscription?, purpose, request_id?} (after every provider request that reported usage, each
--   fallback attempt on its own; purpose "agent" = the conversation's requests, which also arrive
--   on their assistant message — usage plugins count the others from here),
-- tool/rewrite (strict chain, before voting: return new arguments or nil; see Ctx:rewrite),
-- tool/snapshot-void {call, reason} (an approval was voided: the call changed before it ran),
-- permission/parse (tighten only: listeners get a copy of the built-in shell_parse result and
--   may set analyzable = false (+ reason), segments[i].unanalyzable / .note, deny_reasons = {...},
--   notes = {...}; any other change, or a different parse, is ignored; extra {command, tool, shell}),
-- permission/verdict (policy vote, {call, info, preset, verdict}: participants can only tighten
--   the permissions plugin's verdict — deny, or ask instead of allow; allow votes change nothing;
--   errors, timeouts and invalid results count as deny),
-- provider/request (waterfall {provider, url, headers, body, model}: the wire request before it is
--   sent), provider/transport (bail {provider, transport, request, cancel} -> a response with
--   `:next_event()` to take over the transport, e.g. WebSocket), provider/event (waterfall: each raw
--   stream event; dispatched only while someone listens),
-- theme/palette (waterfall: the palette of a flavor after blending, before styles are built;
--   extra {flavor, background}),
-- compact/before (bail {reason, tokens, threshold}: false cancels, any other value = handled
--   by the plugin), compact/stage {stage, phase = "before"|"after", changed, reason, tokens_before,
--   tokens_after}, compact/pruned / compact/offloaded {count, tokens_before, tokens_after, reason?},
--   compact/summary-error (waterfall {error, kind, messages} → return {summary = "..."} to
--   substitute), compact/approaching {tokens, threshold}, compact/start, compact/end {summary,
--   tokens_before, tokens_after, error, changed, split?, mid_turn? (mid-turn: the whole turn was
--   summarized and the summary is the last message, Codex)}, compact/after {reason, ok, error, tokens_before,
--   tokens_after}, ui/resize,
-- trust/resolve (waterfall {cwd, resources = {category = count}, saved = true|false|nil,
--   default = "ask"|"trust"|"distrust"} → set `decision = true|false` and return the table to
--   decide this folder's project trust for the session; the first listener that decides owns it
--   (after --approve/--no-approve, before saved decisions and `trust_default`; nothing is
--   saved). Runs once user-level plugins have started; project plugins can't take part),
-- trust/changed {trusted, saved, source? = "plugin"|"default"} (the trust overlay was answered,
--   or a trust/resolve plugin / the configured default decided),
-- ui/caps (waterfall: the capability table → return a modified table to add or override
--   capabilities; `sync`, `scroll_region` and `truecolor` are applied by the renderer),
-- ui/commit:before (waterfall {lines = {"plain text", ...}} → return {lines = {...}} to rewrite or
--   append lines before they go into scrollback; unchanged entries keep their styles, new text may
--   carry SGR colors; held at most 2s), ui/commit:after {lines} (what went into scrollback),
-- fs/observed {path, observation} (read-before-edit records), fs/edit-intent / fs/write-intent
--   {path, tool, exists, observation} (policy events before edit tools write — SPEC §5.4),
-- fs/changes-inexact {tool, paths} (an edit's effect is uncertain — a write errored and the file
--   changed: drop or recompute change summaries / diffs derived from these files),
-- changes/rewound {turn, restored, conflicts, missing, refused, failed} (/rewind restored files)
-- pkg/done {action, ok}; pkg/extra {name, enabled} (the /pkg panel)
-- ui/wait-start / ui/wait-end {kind = "select"|"input"|"confirm"|"approval"|"sudo"|..., title} (callers pass `wait_kind` to name it) (waiting for
--   the user; emitted around mare.ui.select/input/confirm whoever implements them — other waits
--   such as approvals or sudo prompts emit them with their own kind),
-- jobs/changed {job = {id, kind, label, description, status = "running"|"completed"|"failed"|
--   "killed"|"interrupted", background}},
-- mcp/ready {server, tools}, mcp/error {server, error}, mcp/exit {server} (builtin `mcp` plugin:
--   stdio MCP servers from `mare.plugin("mcp", { servers = { name = { command, args?, env?, cwd? } } })`;
--   their tools are registered as unconfined `mcp__<server>__<tool>`),
-- peer/inbound {id, from = {name, pid, cwd?, sessionId?}, text, policy?, policy_verified = false,
--   notify_when_idle} (bail: a message from another session via the peer socket; `from` and
--   `policy` are self-reported — display only (the socket admits only the same OS user). Return a
--   value to take it over; otherwise core holds it for the user), peer/held, peer/released,
--   peer/rejected, peer/message (same
--   payload; peer/message = handed to the agent inside a <peer-message> data boundary; SPEC §5.11),
-- status/changed / status/session / status/exit {mare.Status} (the unified state, SPEC §5.10),
-- key/<action>, key/press, kernel/reloaded,
-- kernel/error {message, plugin, event, what, error} (a plugin's listener, task, timer or dispose
--   hook failed, every time: `what` is "hook `<event>`" for a listener, else "task", "timer", …;
--   `error` is the first line without the traceback; ctx:problems() keeps the latest per handler.
--   The ui plugin shows it under the turn's prompt during a turn, as a notice outside one).

--- The unified agent state (status builtin, SPEC §5.10).
---@class mare.Status
---@field state "idle"|"working"|"blocked"
---@field message string what it is doing ("bash: cargo test") or waiting for ("waiting: …")
---@field session {id?: string, path?: string, resume?: string[]} resume = {"mare", "-r", id}
---@field cwd string
---@field model? string
---@field pid integer
---@field seq integer strictly increasing

---@class StatusService
local StatusService = {}
---@return mare.Status
function StatusService:get() end

mare.status = {}
--- Run a command when the unified state changes ("status"), on session start/resume/fork/switch
--- ("session") and on exit ("exit", awaited with a timeout). The state goes to stdin as JSON and
--- into MARE_STATE, MARE_MESSAGE, MARE_SESSION_ID, MARE_SESSION_PATH, MARE_CWD, MARE_MODEL.
--- "status" runs are coalesced (at most one per throttle_ms, latest state wins) and skipped when
--- state and message are unchanged; a run is killed after timeout_ms; failures are only logged.
---@param def {on?: ("status"|"session"|"exit")[], cmd: string[]|fun(s: mare.Status): string[], throttle_ms?: integer, timeout_ms?: integer}
function mare.status.hook(def) end

-- context service: system-prompt sections (dsh-style)
---@class mare.PromptSection
---@field name string
---@field order? number lower first; volatile runtime facts use >= 10000
---@field text string|fun(model: table, info: {agent?: string}): string|nil
---@field when? fun(model: table): boolean
---@field agent? string agent-scoped override of the same-named global section
---@field complete? boolean replaces the whole prompt
---@field raw? boolean don't wrap in <name> tags

---@class mare.Pty
local Pty = {}
---@param data string
function Pty:write(data) end
---@async
---@return string|nil chunk nil when the program exited
function Pty:read() end
---@param cols integer
---@param rows integer
function Pty:resize(cols, rows) end
function Pty:kill() end
---@return integer|nil exit code, nil while running
function Pty:try_wait() end
---@return integer|nil
function Pty:pid() end
--- What the sandbox actually enforces for this terminal (nil when unconfined).
---@return mare.SandboxReport|nil
function Pty:sandbox() end

mare.pty = {}
--- Run a program in a pseudo-terminal (interactive tools). Inside a confined tool call (or with
--- `sandbox`) the program is confined like `mare.proc`: Seatbelt / bubblewrap wrap it inside the
--- PTY; Landlock (and bubblewrap's Unix-socket filter) apply in the terminal child before exec;
--- on Windows the sandbox runner owns the ConPTY and bridges it.
---@param opts {cmd: string, args?: string[], cwd?: string, env?: table<string,string>, cols?: integer, rows?: integer, sandbox?: mare.SandboxSpec}
---@return mare.Pty
function mare.pty.spawn(opts) end

---@class mare.ImageBlock
---@field type "image"
---@field data string base64
---@field mime string
---@field width integer
---@field height integer

mare.image = {}
--- Load, downscale (longest side ≤ max_dim) and encode an image file.
---@async
---@param path string
---@param opts? {max_dim?: integer}
---@return mare.ImageBlock|nil, string|nil err
function mare.image.load(path, opts) end
---@async
---@param opts? {max_dim?: integer}
---@return mare.ImageBlock|nil
function mare.image.clipboard(opts) end
---@param path string
---@return boolean
function mare.image.is_image(path) end

--- Desktop notification (OSC 9 / 777 / kitty 99, tmux & screen passthrough, BEL fallback);
--- returns false when suppressed.
---@param text string
---@param opts? {only_unfocused?: boolean, protocol?: "auto"|"osc9"|"osc777"|"osc99"}
---@return boolean
function ui.notify_os(text, opts) end
--- Set the terminal window title (OSC 2); no-op without a TUI.
---@param text string
---@return boolean sent
function ui.set_title(text) end
---@return boolean
function ui.focused() end
--- Terminal capabilities: static table + startup probe (DECRQM 2026/2027, XTGETTCAP, kitty
--- keyboard, cursor position) + the `terminal_caps` option + `ui/caps` listeners. `width_method`
--- is the width rule ("unicode" = grapheme clusters, "wcwidth" = code point by code point; set it
--- through `terminal_caps` or `MARE_WIDTH_METHOD`); `emoji_wide = false` switches `icons = "auto"`
--- to the ASCII set.
---@return {sync: boolean, scroll_region: boolean, position_known: boolean, truecolor: boolean, grapheme: boolean, kitty_keyboard: boolean, probed: boolean, term: string, term_program: string, multiplexer: ""|"tmux"|"zellij"|"screen", images: "kitty"|"iterm2"|"sixel"|"none", hyperlinks: boolean, xtversion: string, da1: integer[], cell_px?: integer[], emoji_wide: boolean, terminal: string, width_method: "unicode"|"wcwidth"}
function ui.caps() end
--- Frames that took longer than 16ms, newest last (128 kept): {at_ms, ms, what}.
---@return {at_ms: integer, ms: number, what: string}[]
function ui.slow_frames() end

-- std additions installed by the core
---@generic T
---@param t T[]
---@param x T
---@return integer|nil
function table.find(t, x) end
---@generic T: table
---@param t T
---@return T
function table.copy(t) end
