---@meta _
-- LuaLS definitions: the MCP client (entry: types/mare.lua)

--- MCP client (SPEC §2, official Rust SDK rmcp): stdio and streamable HTTP, OAuth via `oauth_begin`.
---@class mare.McpClient
local McpClient = {}
--- Server info from `initialize` (wire form: `serverInfo`, `capabilities`, `protocolVersion`).
---@return table
function McpClient:info() end
--- Every tool, all pages, in MCP wire form ({name, description?, inputSchema, annotations?}).
---@async
---@return table[], integer generation
function McpClient:tools() end
--- Generation incremented immediately on a tools/list_changed notification or reconnect.
---@return integer
function McpClient:tools_generation() end
--- `tools/call`; the `CallToolResult` in wire form ({content, structuredContent?, isError?}).
---@async
---@param name string
---@param args? table
---@param opts? {timeout_ms?: number, tools_generation?: integer}
---@return table
function McpClient:call(name, args, opts) end
---@async
function McpClient:close() end
--- Elicitation carries its request cancellation token; stop the UI coroutine when it fires.
---@async
---@return {type: string, id?: integer, params?: table, cancel?: mare.Token}|nil
function McpClient:next_event() end
--- Resolve a pending elicitation once. Late answers return false.
---@param id integer
---@param result {action: "accept"|"decline"|"cancel", content?: table}
---@return boolean pending
function McpClient:respond(id, result) end
---@class mare.McpOAuthLogin
---@field url string open this in a browser
local McpOAuthLogin = {}
--- Wait for the loopback redirect and store the tokens (0600, `<state>/mcp-oauth/<key>.json`).
---@async
---@param timeout_ms? number default 300000
function McpOAuthLogin:finish(timeout_ms) end

---@class mare.mcp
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
