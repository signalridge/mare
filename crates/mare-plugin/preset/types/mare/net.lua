---@meta _
-- LuaLS definitions: HTTP, Unix sockets and peer sessions (entry: types/mare.lua)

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
---@class mare.net
mare.net = {}
---@class mare.net.unix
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
--- what that process's plugins published (`mare.peers.publish`), by namespace — e.g.
--- `plugins.session = {id, name?}`, `plugins.status = {held}`; absent in older entries and opaque
--- to core: validate before use
---@field plugins table<string, table>|nil
---@class mare.peers
mare.peers = {}
--- Put `fields` (JSON-serialisable, named) into this process's registry entry as
--- `plugins.<namespace>`, replacing what that namespace held; `nil` removes it. Other namespaces
--- and the core fields are never touched. `namespace`: lowercase letters, digits, `.`, `_`, `-` —
--- by convention the publishing plugin's name (one owner per namespace). Written with the next
--- registry rewrite (at most every 200 ms); kept, unwritten, while the session isn't registered.
---@param namespace string
---@param fields table|nil
function mare.peers.publish(namespace, fields) end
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

---@class mare.http
mare.http = {}
---@async
--- Failures read `transport: …` (retryable), `malformed_response: …` (an unparseable stream,
--- including invalid UTF-8) or `aborted` (cancelled). `idle_timeout_ms`: no bytes at all for this
--- long fails the read (heartbeat comments count as activity); `header_timeout_ms`: wait for the
--- response headers; `fresh`: a new connection instead of a pooled one. Proxies come from
--- HTTP(S)_PROXY / ALL_PROXY / NO_PROXY (SOCKS and PAC are a clear error); custom CAs from
--- MARE_CA_CERTIFICATE, else SSL_CERT_FILE plus SSL_CERT_DIR (a directory of PEM / .crt files). `proxy`: this request's own HTTP(S) proxy (NO_PROXY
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
