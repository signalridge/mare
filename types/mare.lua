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
---@param items {text: string, done?: boolean, active?: boolean}[]
---@return mare.Node
function ui.Checklist(items) end

---@return boolean
function ui.connected() end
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
---@param t {title?: string, items: (string|{label: string, detail?: string})[], selected?: integer}
---@return integer|nil index
function ui.select(t) end
---@async
---@param t {title?: string, placeholder?: string, secret?: boolean}
---@return string|nil
function ui.input(t) end
---@param title string
---@param node mare.Node
function ui.overlay(title, node) end
---@param text string
function ui.set_editor(text) end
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
function ui.exit() end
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

---@class mare.Process
local Process = {}
---@return integer|nil
function Process:pid() end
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
---@field edit_tool? "apply_patch"|"hashline"|"replace"

---@class mare.Message
---@field role "user"|"assistant"|"tool_result"
---@field content table[]
---@field usage? {input?: integer, output?: integer, cache_read?: integer, cache_write?: integer}
---@field stop_reason? "stop"|"tool_use"|"length"|"error"|"aborted"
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
---@param req {model?: mare.Model, system?: string, messages: mare.Message[], tools?: table[], effort?: string, cancel?: mare.Token, cache?: boolean}
---@param sink? fun(ev: table)
---@return mare.Message
function LlmService:stream(req, sink) end
---@async
---@return mare.Message
function LlmService:complete(req) end
---@param msg mare.Message
---@return string
function LlmService:text_of(msg) end
---@param key string
---@return any
function LlmService:auth_get(key) end
---@param key string
---@param value any
function LlmService:auth_set(key, value) end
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
---@param opts? {cancel?: mare.Token, on_update?: fun(partial: table)}
---@return mare.ToolResult
function ToolsService:execute(call, opts) end
---@param model? mare.Model
---@return "apply_patch"|"hashline"|"replace"
function ToolsService:edit_mode(model) end
---@param name string
---@return boolean
function ToolsService:readonly(name) end
---@param name string
function ToolsService:disable(name) end
---@param name string
function ToolsService:enable(name) end
---@param cmd string
---@return string shell, string[] args
function ToolsService:shell_command(cmd) end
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
---@param msg mare.Message
function AgentService:append(msg) end
---@return table
function AgentService:state() end

---@class mare.SessionService
local SessionService = {}
---@return {id: string, path?: string, name?: string, leaf?: string, count: integer}
function SessionService:info() end
---@return table[]
function SessionService:entries() end
---@param leaf? string
---@return table[]
function SessionService:path_to(leaf) end
---@async
---@param path string
function SessionService:load(path) end
function SessionService:new() end
---@param id string
function SessionService:set_leaf(id) end
---@param name string
function SessionService:set_name(name) end
---@param before_id? string
---@param keep_all? boolean
function SessionService:fork(before_id, keep_all) end
---@param all? boolean
---@return table[]
function SessionService:list(all) end

---@class mare.ContextService
local ContextService = {}
---@param def mare.PromptSection
function ContextService:section(def) end
---@param model? mare.Model
---@param agent? string
---@return string
function ContextService:system_prompt(model, agent) end
---@return {path: string, content: string}[]
function ContextService:files() end
---@return {name: string, description: string, path: string}[]
function ContextService:skills() end
function ContextService:invalidate() end

---@class mare.CommandsService
local CommandsService = {}
---@param name string
---@param def {description?: string, run: fun(args: string), complete?: fun(prefix: string): table[]}
function CommandsService:register(name, def) end
---@param line string "/name args"
---@return boolean handled
function CommandsService:run(line) end
---@return table[]
function CommandsService:list() end

---@class mare.CompactService
local CompactService = {}
---@async
---@param instructions? string
---@return boolean|nil ok, string|nil reason
function CompactService:run(instructions) end

---@class mare.UsageService
local UsageService = {}
---@return {input: integer, output: integer, cache_read: integer, cache_write: integer, cost: number, requests: integer}
function UsageService:totals() end
---@return integer
function UsageService:context_tokens() end

---@class mare.UiService
local UiService = {}
---@param id string
---@param def {slot?: "above-editor"|"below-editor", order?: integer, render: fun(width: integer): mare.Node}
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
---@field context mare.ContextService
---@field commands mare.CommandsService
---@field compact mare.CompactService
---@field usage mare.UsageService
---@field ui mare.UiService
---@field [string] any other injected services
local Ctx = {}
---@param event string
---@param fn fun(...): any
---@param opts? {priority?: integer}
---@return fun() unsubscribe
function Ctx:on(event, fn, opts) end
---@async
---@param event string
function Ctx:emit(event, ...) end
---@async
---@param event string
---@return any first non-nil listener result
function Ctx:bail(event, ...) end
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
---@field execute async fun(args: table, tctx: {cancel: mare.Token, update?: fun(partial: table), cwd: string}): table|string
---@field readonly? boolean no side effects: consecutive read-only calls run in parallel
---@field snippet? string one line for the system prompt's tool list
---@field guidelines? string[] rules added to the system prompt
---@field summary? fun(args: table): string e.g. "Read(src/main.rs)"
---@field render? fun(args: table, result: table, expanded: boolean): mare.Node
---@field enabled? fun(model: table, edit_mode: string): boolean
---@field timeout_ms? number

---@class mare.PluginDef
---@field name string
---@field inject? string[] required services
---@field optional? string[] optional services (applied after their providers)
---@field provide? string[]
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
---@type string
mare.os = ""
---@type string
mare.arch = ""
---@type table
mare.config = {}
---@type table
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

mare.proc = {}
---@param opts {cmd: string, args?: string[], cwd?: string, env?: table<string,string>, clear_env?: boolean, stdin?: boolean, stderr?: "pipe"|"merge", sandbox?: {write?: string[], network?: boolean, profile?: string}}
---@return mare.Process
function mare.proc.spawn(opts) end
---@async
---@param opts {cmd: string, args?: string[], cwd?: string, env?: table<string,string>, input?: string, timeout_ms?: number, cancel?: mare.Token, on_output?: fun(chunk: string), max_output?: integer, stderr?: "pipe"|"merge", sandbox?: table}
---@return {code: integer|nil, signal: integer|nil, success: boolean, stdout: string, stderr: string, timed_out: boolean, cancelled: boolean, dropped: integer}
function mare.proc.run(opts) end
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
---@param opts? {mode?: integer, append?: boolean}
---@return boolean|nil ok, string|nil err
function mare.fs.write(p, data, opts) end
---@param p string
---@return boolean
function mare.fs.exists(p) end
---@param p string
---@return {kind: "file"|"dir"|"other", size: integer, mtime: number}|nil
function mare.fs.stat(p) end
---@param p string
function mare.fs.mkdir(p) end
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

mare.http = {}
---@async
---@param opts {url: string, method?: string, headers?: table<string,string>, body?: string, json?: any, form?: table<string,string>, timeout_ms?: number, cancel?: mare.Token}
---@return mare.Response
function mare.http.request(opts) end
---@async
---@param opts {port: integer, path?: string, host?: string, timeout_ms?: number, cancel?: mare.Token}
---@return {path: string, query: table<string,string>}|nil, string|nil err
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
---@param s string
---@return integer
function mare.text.tokens(s) end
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
---@param start? integer
---@param limit? integer
---@return string
function mare.text.hashline_render(content, start, limit) end
---@param content string
---@param edits table[]
---@return string|nil, string|nil
function mare.text.hashline_apply(content, edits) end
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
---@param path string
---@param line integer
---@return string|nil anchor "LINE:HASH"
function mare.text.hashline_anchor(path, line) end
---@param line string
---@return string
function mare.text.hashline_hash(line) end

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
---@param path string
---@return {append: fun(self, entry: table), path: fun(self): string}
function mare.store.open(path) end
---@param path string
---@return table[]
function mare.store.read(path) end
---@param dir string
---@return {path: string, header?: table, mtime: number, size: integer}[]
function mare.store.list(dir) end
---@param cwd string
---@return string
function mare.store.dir(cwd) end

mare.agent = {}
--- Run an independent agent loop in a new VM + thread.
---@param opts {prompt: string, model?: string, effort?: string, system?: string, cwd?: string, tools?: string[], messages?: table[], config?: table}
---@return {next_event: async fun(self): {name: string, payload: any}|nil, wait: async fun(self): {text: string, messages: table[], usage: table, error?: string}, cancel: fun(self), steer: fun(self, text: string): boolean}
function mare.agent.spawn(opts) end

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
---@field effort? "off"|"minimal"|"low"|"medium"|"high"|"xhigh"
---@field theme? table<mare.StyleName, string|mare.Style>
---@field keys? table<string, string|false> key → action shorthand
---@field models? table<string, table> per-model overrides, e.g. ["openai/gpt-6.1-terra"] = { context_window = 921000 }

---@param opts mare.SetupOpts
function mare.setup(opts) end
--- Override a plugin's default config.
---@param name string
---@param overrides table
function mare.plugin(name, overrides) end
---@class mare.PackageSpec
---@field [1] string "owner/repo" or a git URL
---@field only? string[] plugin names to load from the package
---@field rev? string tag / branch / commit
---@field subdir? string
---@field url? string
---@param list (mare.PackageSpec|string)[]
function mare.packages(list) end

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
---@field anchors? boolean turn `path:line:text` results into `path:LINE:HASH|text`
---@field timeout_ms? number
--- Register a tool that runs a command template (SPEC §5.6).
---@param def mare.CommandTool
function mare.tool.command(def) end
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
---@field edit_tool? "apply_patch"|"hashline"|"replace"
--- Add a model or override fields of a built-in one.
---@param def mare.ModelDef
function mare.model(def) end

---@class mare.ProviderOpts
---@field base_url? string e.g. a proxy
---@field api_key? string|{cmd: string[]} "ENV_NAME", a literal key, or a command whose stdout is the key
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

---@class mare.Renderer
---@field compact? function (call, result) or (text) → mare.Node
---@field expanded? function same arguments, for Ctrl+T

---@class mare.ui.UserMessage
ui.UserMessage = {}
---@param text string
---@return mare.Node
function ui.UserMessage:render(text) end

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
ui.ToolCall = {}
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

---@class mare.ui.Editor
---@field prompt string
---@field placeholder string
---@field busy_placeholder string
---@field border mare.StyleName
ui.Editor = {}
function ui.Editor:apply() end

---@alias mare.KeyAction "interrupt"|"transcript"|"clear-or-quit"|"quit-if-empty"|"quit"|"redraw"|"follow-up"|"complete"|"newline"|string|fun()
mare.keymap = {}
--- Bind a key. mode: "editor". key: "<C-t>", "<M-CR>", "ctrl+t", ...
---@param mode string
---@param key string
---@param action mare.KeyAction
---@param opts? {desc?: string}
function mare.keymap.set(mode, key, action, opts) end
---@param mode string
---@param key string
function mare.keymap.del(mode, key) end
---@return {key: string, mode: string, desc: string}[]
function mare.keymap.list() end

-- Events (ctx:on): app/ready, app/shutdown, session/start, session/new, session/loaded,
-- session/changed, agent/start, agent/turn-start, agent/turn-end, agent/stream (chunked),
-- agent/message, agent/tool-start, agent/tool-update, agent/tool-end, agent/end, agent/error,
-- agent/turn-stopping (bail: return a message to keep the loop going),
-- tool/before (bail), tool/after (waterfall), workspace/changed, input/submit, input/follow-up, input/complete (bail),
-- input/transform / context/transform / request/build / context/system (waterfall),
-- llm/model-changed, llm/retry, usage/changed, compact/start, compact/end, ui/resize,
-- key/<action>, key/press, kernel/reloaded, kernel/error.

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

mare.pty = {}
--- Run a program in a pseudo-terminal (interactive tools).
---@param opts {cmd: string, args?: string[], cwd?: string, env?: table<string,string>, cols?: integer, rows?: integer}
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

--- Desktop notification (OSC 9, BEL fallback); returns false when suppressed.
---@param text string
---@param opts? {only_unfocused?: boolean}
---@return boolean
function ui.notify_os(text, opts) end
---@return boolean
function ui.focused() end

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
