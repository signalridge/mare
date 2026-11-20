# RPC 参考

`mare --rpc` 的全部方法、通知和回调，取自 `mare rpc schema`。字段名使用 camelCase。会话如何经 RPC 运行以及示例见 [JSON-RPC](../integrate/rpc.md)。

> 本页由 `scripts/gen_docs.py` 从代码生成，请勿手工修改。说明文字来自代码，保持英文。

协议版本: **2.3**

## 方法（客户端 → mare）

### `abort`

Interrupt the active turn and cancel any pending `tool.call`.

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `requestId` | `string \| null` |  | Idempotency key: a repeated `abort` with the same `requestId` in the same session returns the original cancelled inputs without cancelling a newer turn or clearing newer queue entries; the same id with different content is `REQUEST_ID_CONFLICT`. |

结果: `AbortResult`

### agent

#### `agent.list_messages`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `object[]` | 是 |  |

#### `agent.queue_clear`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `cancelled` | `{ content?: object[], delivery: "steer" \| "follow_up", id: string, images: { mime: string, path?: string, size?: integer }[], text: string }[]` | 是 |  |

#### `agent.queue_list`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `{ content?: object[], delivery: "steer" \| "follow_up", id: string, images: { mime: string, path?: string, size?: integer }[], text: string }[]` | 是 |  |

#### `agent.queue_remove`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | `string` | 是 |  |
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `content` | `object[]` |  | Optional ordered content blocks with image bytes stripped. |
| `delivery` | `"steer" \| "follow_up"` | 是 | Delivery lane (`steer` or `follow_up`). |
| `id` | `string` | 是 | Stable queued input id. |
| `images` | `{ mime: string, path?: string, size?: integer }[]` | 是 | Queued image attachment metadata. |
| `text` | `string` | 是 | Queued input text. |

### baseline

#### `baseline.read`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `baseline_id` | `string` | 是 |  |
| `cursor` | `string` |  |  |
| `part` | `string` | 是 |  |

结果: `{ data: any[], next_cursor?: string } \| { status: "stale" }`

### cells

#### `cells.cancel`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `cell_id` | `string` | 是 |  |
| `session_id` | `string` | 是 |  |

结果: `object`

#### `cells.catalog`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `cursor` | `string` |  |  |
| `limit` | `integer` |  |  |
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `{ declaration: string, description: string, name: string, output_schema: object, parameters: object }[]` | 是 |  |
| `next_cursor` | `string` |  |  |

#### `cells.list`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `cursor` | `string` |  |  |
| `limit` | `integer` |  |  |
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `{ cell_id: string, status: "running" \| "completed" \| "failed" \| "cancelled" }[]` | 是 |  |
| `next_cursor` | `string` |  |  |

#### `cells.reset`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `session_id` | `string` | 是 |  |

结果: `object`

#### `cells.start`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `capabilities` | `string[]` |  |  |
| `cell_id` | `string` |  |  |
| `code` | `string` | 是 |  |
| `max_output_tokens` | `integer` |  |  |
| `state_owner` | `string` |  |  |
| `timeout_ms` | `integer \| false` |  |  |
| `yield_time_ms` | `integer` |  |  |
| `session_id` | `string` | 是 |  |

结果: `mare.CellResult`

#### `cells.status`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `retains_state` | `boolean` | 是 |  |
| `running` | `integer` | 是 |  |
| `store_durable` | `boolean` | 是 |  |
| `stored_keys` | `integer` | 是 |  |

#### `cells.wait`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `cell_id` | `string` | 是 |  |
| `max_output_tokens` | `integer` |  |  |
| `terminate` | `boolean` |  |  |
| `yield_time_ms` | `integer` |  |  |
| `session_id` | `string` | 是 |  |

结果: `mare.CellResult`

### commands

#### `commands.get`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `name` | `string` | 是 |  |

结果: `object \| null`

#### `commands.list`

无参数。

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `object[]` | 是 |  |

#### `commands.register`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `alias_of` | `string` |  |  |
| `args` | `string` |  |  |
| `auto_execute` | `boolean` |  |  |
| `availability` | `"always" \| "idle" \| "session" \| "main" \| "running" \| "tui" \| "always" \| "idle" \| "session" \| "main" \| "running" \| "tui"[]` |  |  |
| `description` | `string` |  |  |
| `local_only` | `boolean` |  |  |
| `name` | `string` | 是 |  |
| `replace` | `boolean` |  |  |
| `callbacks` | `"complete" \| "run"[]` |  |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `registration_id` | `string` | 是 |  |

#### `commands.run`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `input` | `{ content?: object[] }` |  |  |
| `line` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `result` | `any` |  |  |

### `compact`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `instructions` | `string \| null` |  |  |

结果: `OkResult`

### config

#### `config.describe`

Return redacted config metadata, provenance, and redacted warnings.

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `keys` | `string[] \| null` |  | option names or dotted paths (default: all) |

结果: `ConfigDescribeResult`

### events

#### `events.list`

无参数。

结果: `EventsListResult`

#### `events.subscribe`

`events.subscribe`: subscribe to (or filter) a session's event stream (`SPEC §5.8.3`).

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `session_id` | `string \| null` |  | session id to subscribe to (when omitted, updates the filter on the connection's current session) |
| `session_epoch` | `string \| null` |  | last observed `session_epoch`; mismatches fall back to `mode = "baseline"` |
| `last_seq` | `integer \| null` |  | last delivered `seq` within `session_epoch` for resumptive replay |
| `include` | `string[] \| null` |  |  |
| `exclude` | `string[] \| null` |  |  |

结果: `EventsSubscribeResult`

### flags

#### `flags.get`

`flags.get` params.

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `name` | `string` | 是 |  |

结果: `FlagsGetResult`

#### `flags.list`

无参数。

结果: `FlagsListResult`

### `follow_up`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `text` | `string` | 是 |  |
| `attachments` | `Attachment[]` |  | (default `[]`) |
| `content` | `ContentPart[]` |  | Optional structured content parts (text, image, video, audio, file) alongside `attachments`. |

结果: `OkResult`

### fs

#### `fs.list`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `path` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `{ file_name: string, is_directory: boolean, is_file: boolean }[]` | 是 |  |

#### `fs.read`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `max_bytes` | `integer` |  |  |
| `path` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data_base64` | `string` | 是 |  |

#### `fs.stat`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `path` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `created_at_ms` | `integer` | 是 |  |
| `is_directory` | `boolean` | 是 |  |
| `is_file` | `boolean` | 是 |  |
| `mode` | `integer` |  |  |
| `modified_at_ms` | `integer` | 是 |  |
| `nlink` | `integer` |  |  |
| `size` | `integer` | 是 |  |

#### `fs.unwatch`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `watchId` | `string` | 是 |  |

结果: `FsUnwatchResult`

#### `fs.watch`

Connection-scoped policy-filtered file/tree watch (emits `fs/changed` notifications; cleaned up on disconnect).
Snapshot sets `truncated: true` if >8192 readable entries; includes `.git` unless denied by `can_read`.

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `path` | `string` | 是 |  |

结果: `FsWatchResult`

#### `fs.write`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `atomic` | `boolean` |  |  |
| `create_new` | `boolean` |  |  |
| `data_base64` | `string` | 是 |  |
| `path` | `string` | 是 |  |

结果: `object`

### hooks

#### `hooks.subscribe`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `event` | `string` | 是 |  |
| `prepend` | `boolean` |  |  |
| `priority` | `integer` |  |  |
| `timeout_ms` | `integer` |  |  |
| `callbacks` | `"handle"[]` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `registration_id` | `string` | 是 |  |

### `initialize`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `protocolVersion` | `string \| null` |  | Protocol version the host speaks (`major.minor`); the major version must match. |
| `client` | `ClientInfo \| null` |  |  |
| `capabilities` | `ClientCapabilities` |  | Callbacks the host can answer. Undeclared callbacks are never sent (defaults apply). (default `{"services": false, "callbacks": false, "providers": false, "tools": false, "ui": false, "approvals": false, "elicitation": false}`) |
| `callbackTimeoutMs` | `integer \| null` |  | Timeout for callbacks into the host in milliseconds (default 30000, clamped to 1..=3600000). |
| `approvalTimeoutMs` | `integer \| null` |  | Optional human approval timeout in milliseconds; absent means wait without a deadline. |

结果: `InitializeResult`

### jobs

#### `jobs.background`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `job_id` | `string` | 是 |  |
| `session_id` | `string` | 是 |  |

结果: `object`

#### `jobs.cancel`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `job_id` | `string` | 是 |  |
| `reason` | `string` |  |  |
| `silent` | `boolean` |  |  |
| `session_id` | `string` | 是 |  |

结果: `object`

#### `jobs.list`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `cursor` | `string` |  |  |
| `limit` | `integer` |  |  |
| `owner` | `string` |  |  |
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `object[]` | 是 |  |
| `next_cursor` | `string` |  |  |

#### `jobs.read`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `job_id` | `string` | 是 |  |
| `max_bytes` | `integer` |  |  |
| `offset` | `integer` |  |  |
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `done` | `boolean` |  |  |
| `dropped` | `integer` |  |  |
| `next_offset` | `integer` |  |  |
| `text` | `string` | 是 |  |

### llm

#### `llm.get_model`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `ref` | `string` |  | describe this model instead (hidden or unlisted ones too); the selection is unchanged |
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `available` | `boolean` | 是 |  |
| `context_window` | `integer` |  |  |
| `cost` | `{ cache_read?: number, cache_write?: number, input?: number, output?: number }` |  |  |
| `default_effort` | `string` |  |  |
| `defer_loading` | `boolean` | 是 |  |
| `edit_tool` | `"apply_patch" \| "replace"` |  |  |
| `efforts` | `string[]` | 是 |  |
| `id` | `string` | 是 |  |
| `images` | `boolean` | 是 |  |
| `max_output` | `integer` |  |  |
| `name` | `string` |  |  |
| `parameters` | `object[]` | 是 |  |
| `provider` | `string` | 是 |  |
| `ready` | `boolean` | 是 |  |
| `ready_reason` | `string` |  |  |
| `reasoning` | `boolean` | 是 |  |
| `ref` | `string` | 是 |  |
| `route` | `string` |  |  |
| `route_error` | `string` |  |  |
| `unavailable_reason` | `string` |  |  |
| `wire_route` | `string` |  |  |

#### `llm.list_models`

无参数。

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `object[]` | 是 |  |

#### `llm.list_providers`

无参数。

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `object[]` | 是 |  |

#### `llm.login`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `key` | `string` |  |  |
| `method` | `"chatgpt" \| "device" \| "api_key" \| "auto"` |  |  |
| `provider` | `string` | 是 |  |

结果: `object`

#### `llm.logout`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `provider` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `kept` | `string[]` | 是 |  |
| `removed` | `string[]` | 是 |  |
| `warnings` | `string[]` | 是 |  |

#### `llm.set_effort`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `also_global` | `boolean` |  |  |
| `effort` | `string` | 是 |  |
| `persistence` | `"session" \| "global"` |  |  |
| `save` | `boolean` |  |  |
| `scope` | `string` |  |  |
| `session_id` | `string` | 是 |  |

结果: `object`

#### `llm.set_model`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `ref` | `string` | 是 |  |
| `save` | `boolean` |  |  |
| `scope` | `"session" \| "global"` |  |  |
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `available` | `boolean` | 是 |  |
| `context_window` | `integer` |  |  |
| `cost` | `{ cache_read?: number, cache_write?: number, input?: number, output?: number }` |  |  |
| `default_effort` | `string` |  |  |
| `defer_loading` | `boolean` | 是 |  |
| `edit_tool` | `"apply_patch" \| "replace"` |  |  |
| `efforts` | `string[]` | 是 |  |
| `id` | `string` | 是 |  |
| `images` | `boolean` | 是 |  |
| `max_output` | `integer` |  |  |
| `name` | `string` |  |  |
| `parameters` | `object[]` | 是 |  |
| `provider` | `string` | 是 |  |
| `ready` | `boolean` | 是 |  |
| `ready_reason` | `string` |  |  |
| `reasoning` | `boolean` | 是 |  |
| `ref` | `string` | 是 |  |
| `route` | `string` |  |  |
| `route_error` | `string` |  |  |
| `unavailable_reason` | `string` |  |  |
| `wire_route` | `string` |  |  |

### mcp

#### `mcp.connect`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `server` | `string` | 是 |  |

结果: `mare.McpServerStatus`

#### `mcp.get_prompt`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `arguments` | `map&lt;string, string&gt;` |  |  |
| `name` | `string` | 是 |  |
| `server` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `description` | `string` |  |  |
| `messages` | `object[]` | 是 |  |

#### `mcp.list_prompts`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `connect` | `boolean` |  |  |
| `server` | `string` |  |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `object[]` | 是 |  |

#### `mcp.list_resources`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `connect` | `boolean` |  |  |
| `server` | `string` |  |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `object[]` | 是 |  |
| `next_cursor` | `string` |  |  |
| `resource_templates` | `object[]` | 是 |  |

#### `mcp.list_servers`

无参数。

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `mare.McpServerStatus[]` | 是 |  |
| `errors` | `string[]` | 是 |  |
| `next_cursor` | `string` |  |  |

#### `mcp.list_tools`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `connect` | `boolean` |  |  |
| `server` | `string` |  |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `object[]` | 是 |  |

#### `mcp.read_resource`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `server` | `string` | 是 |  |
| `uri` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `contents` | `object[]` | 是 |  |

#### `mcp.reconnect`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `server` | `string` | 是 |  |

结果: `mare.McpServerStatus`

### message

#### `message.append`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `content` | `string \| any[]` | 是 |  |
| `delivery` | `{ deliver_as?: "steer" \| "follow_up" \| "next_turn", trigger_turn?: boolean, wait?: boolean }` |  |  |
| `details` | `any` |  |  |
| `display` | `boolean` |  |  |
| `request_id` | `string` |  |  |
| `timestamp` | `number` |  |  |
| `type` | `string` | 是 |  |
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `duplicate` | `boolean` |  |  |
| `message` | `object` | 是 |  |
| `ok` | `boolean` | 是 |  |
| `result` | `object` |  |  |
| `status` | `"appended" \| "queued" \| "deferred" \| "triggered"` | 是 |  |

#### `message.list_types`

无参数。

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `{ type: string }[]` | 是 |  |

#### `message.register_type`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `type` | `string` | 是 |  |
| `callbacks` | `"render" \| "validate"[]` |  |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `registration_id` | `string` | 是 |  |

### models

#### `models.list`

无参数。

结果: `ModelsListResult`

### options

#### `options.get`

Read effective option values (matching `mare.o.<name>`). Sensitive fields (`config_sensitive`, `providers` keys/headers/query, credentials) are always redacted like `/config`.

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `keys` | `string[] \| null` |  | option names or dotted paths (default: all) |
| `describe` | `boolean` |  | return per-key metadata (`effective`, `default`, `source`, `description`, `redacted`, …) instead of bare values (default `false`) |

结果: `object`

#### `options.set`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `values` | `object` | 是 | name → value (e.g. `{"model": "openai/gpt-6.1-terra", "effort": "high"}`) |

结果: `OkResult`

### peer

#### `peer.client_close`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `handle` | `string` | 是 |  |
| `timeoutMs` | `PeerTimeout \| null` |  |  |

结果: `PeerClientOutcome`

#### `peer.client_connect`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `target` | `PeerTarget` | 是 |  |
| `timeoutMs` | `PeerTimeout \| null` |  |  |

结果: `PeerClientOutcome`

#### `peer.client_info`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `handle` | `string` | 是 |  |
| `timeoutMs` | `PeerTimeout \| null` |  |  |

结果: `PeerClientOutcome`

#### `peer.client_list`

无参数。

结果: `PeerClientOutcome`

#### `peer.client_send`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `handle` | `string` | 是 |  |
| `text` | `string` | 是 |  |
| `notifyWhenIdle` | `boolean` |  | (default `false`) |
| `queueOnly` | `boolean` |  | (default `false`) |
| `timeoutMs` | `PeerTimeout \| null` |  |  |

结果: `PeerClientOutcome`

#### `peer.client_status`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `handle` | `string` | 是 |  |
| `timeoutMs` | `PeerTimeout \| null` |  |  |

结果: `PeerClientOutcome`

#### `peer.client_wait_idle`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `handle` | `string` | 是 |  |
| `currentOrNext` | `boolean` |  | (default `false`) |
| `timeoutMs` | `PeerTimeout \| null` |  |  |

结果: `PeerClientOutcome`

#### `peer.client_wait_message`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `handle` | `string` | 是 |  |
| `id` | `string` | 是 |  |
| `timeoutMs` | `PeerTimeout \| null` |  |  |

结果: `PeerClientOutcome`

#### `peer.idle_subscribe`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `subscriptionId` | `string` | 是 |  |
| `currentOrNext` | `boolean` |  | (default `false`) |

结果: `PeerIdleSubscribeResult`

#### `peer.idle_unsubscribe`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `subscriptionId` | `string` | 是 |  |

结果: `PeerIdleUnsubscribeResult`

#### `peer.info`

无参数。

结果: `PeerInfo`

#### `peer.message`

`peer.message` params: a message from another session. Where the socket reports the
connecting process (Unix credentials), a `from` that disagrees with it is refused: a `pid`
other than the connecting process's, or the `name` of a registered session that isn't it.
Everything else in `from`, and `policy`, is self-reported: shown only, never grounds for
allowing anything. Always held until the receiving user confirms (SPEC §5.11); a plugin can
take it over via the `peer/inbound` event. Never an approval.

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `from` | `PeerRef` |  | (default `{"name": null, "pid": null, "cwd": null, "sessionId": null}`) |
| `text` | `string` | 是 |  |
| `notifyWhenIdle` | `boolean` |  | also send one `peer.idle` notification on this connection the next time the receiver goes idle (default `false`) |
| `queueOnly` | `boolean` |  | enqueue the message without waking an idle receiver (default `false`) |
| `policy` | `any` |  | the sender's policy as it reports it (display only until identities can be verified) |

结果: `PeerMessageResult`

#### `peer.notify_when_idle`

无参数。

结果: `OkResult`

### pkg

#### `pkg.install`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `name` | `string` |  | Optional package name; omitted operates on all eligible packages. |
| `reload` | `boolean` |  | When true and the package operation succeeds, run a full host reload. |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `log` | `string[]` | 是 |  |
| `reload` | `{ added: string[], notices: string[], reloaded: string[], removed: string[], replaced: string[] }` |  |  |

#### `pkg.list`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `kind` | `"skills" \| "extensions" \| "prompts" \| "themes" \| "types"` |  | Optional content kind (`skills \| extensions \| prompts \| themes \| types`) for `dirs`; omitted returns package roots. |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `dirs` | `{ dir: string, name: string }[]` | 是 |  |
| `packages` | `object[]` | 是 |  |

#### `pkg.remove`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `name` | `string` |  | Optional package name; omitted operates on all eligible packages. |
| `reload` | `boolean` |  | When true and the package operation succeeds, run a full host reload. |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `log` | `string[]` | 是 |  |
| `reload` | `{ added: string[], notices: string[], reloaded: string[], removed: string[], replaced: string[] }` |  |  |

#### `pkg.update`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `name` | `string` |  | Optional package name; omitted operates on all eligible packages. |
| `reload` | `boolean` |  | When true and the package operation succeeds, run a full host reload. |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `log` | `string[]` | 是 |  |
| `reload` | `{ added: string[], notices: string[], reloaded: string[], removed: string[], replaced: string[] }` |  |  |

### prompt

#### `prompt`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `text` | `string` | 是 |  |
| `attachments` | `Attachment[]` |  | (default `[]`) |
| `content` | `ContentPart[]` |  | Optional structured content parts (text, image, video, audio, file) alongside `attachments`. |
| `wait` | `boolean` |  | respond only when the run finished (result in `PromptResult.result`); otherwise respond immediately and follow progress through `event` notifications (default `false`) |
| `requestId` | `string \| null` |  | Idempotency key: a repeated `prompt` with the same `requestId` in the same session returns the original `turnId` instead of starting another turn; the same id with different content is an error (`REQUEST_ID_CONFLICT`). Non-empty and at most `PROMPT_REQUEST_ID_MAX_BYTES` (1024) UTF-8 bytes; an empty or longer id is rejected with `INVALID_PARAMS` before anything runs |
| `outputSchema` | `any` |  | Optional JSON Schema that the final assistant output must conform to (`-32602` if malformed or agent is busy; final answer is validated into `result.structured` or fails with `error_kind = "invalid_output"`). |

结果: `PromptResult`

#### `prompt.try`

Conditional whole-run idle admission. Never queues when the agent is busy.

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `text` | `string` | 是 |  |
| `sessionId` | `string` | 是 |  |
| `generation` | `string` | 是 |  |
| `attachments` | `Attachment[]` |  | (default `[]`) |
| `options` | `TryPromptOptions` |  | (default `{}`) |

结果: `TryPromptResult`

### providers

#### `providers.register`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `name` | `string` | 是 |  |
| `defaultModel` | `string \| null` |  |  |
| `models` | `ProviderModelSpec[]` | 是 |  |
| `replace` | `boolean` |  | (default `false`) |

结果: `ProviderRegistration`

#### `providers.unregister`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | `string` | 是 |  |

结果: `ProviderUnregisterResult`

### query

#### `query.call`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `arguments` | `object` | 是 |  |
| `operation` | `string` | 是 |  |
| `provider` | `string` |  |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `cursor` | `string` |  |  |
| `provider` | `string` |  |  |

#### `query.providers`

无参数。

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `{ generation: string, name: string, operations: string[], priority: integer, source: { capability: "in-process" \| "opaque" } }[]` | 是 |  |

### registrations

#### `registrations.release`

Release one registration this connection holds; answered once it is withdrawn.

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `registration_id` | `string` | 是 |  |

结果: `ReleaseResult`

### services

#### `services.call`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `service` | `string` | 是 |  |
| `method` | `string` | 是 |  |
| `arguments` | `any` |  | (default `{}`) |

结果: `any`

#### `services.list`

无参数。

结果: `Array_of_ServiceInfo`

#### `services.register`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `name` | `string` | 是 |  |
| `methods` | `map&lt;string, MethodSpec&gt;` | 是 |  |
| `replace` | `boolean` |  | (default `false`) |

结果: `Registration`

#### `services.unregister`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | `string` | 是 |  |

结果: `UnregisterResult`

### session

#### `session.add_record`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `any` |  |  |
| `kind` | `string` | 是 |  |
| `persist` | `boolean` |  |  |
| `sync` | `boolean` |  |  |
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `durable` | `boolean` | 是 |  |
| `item_id` | `string` | 是 |  |

#### `session.archive`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `session_id` | `string` | 是 |  |

结果: `object`

#### `session.close`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `session_id` | `string` | 是 |  |

结果: `object`

#### `session.create`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `cwd` | `string` |  |  |
| `name` | `string` |  |  |
| `request_id` | `string` |  |  |
| `subscribe` | `boolean` |  |  |

结果: `mare.Session`

#### `session.delete`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `session_id` | `string` | 是 |  |

结果: `object`

#### `session.fork`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `before_item_id` | `string` |  |  |
| `effort` | `string` |  |  |
| `model` | `string` |  |  |
| `name` | `string` |  |  |
| `request_id` | `string` |  |  |
| `session_id` | `string` | 是 |  |
| `subscribe` | `boolean` |  |  |
| `switch` | `boolean` |  |  |

结果: `mare.Session`

#### `session.get`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `session_id` | `string` | 是 |  |

结果: `mare.Session`

#### `session.get_item`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `after` | `integer` |  |  |
| `before` | `integer` |  |  |
| `item_id` | `string` | 是 |  |
| `max_bytes` | `integer` |  |  |
| `offset` | `integer` |  |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `chunk` | `string` |  |  |
| `chunk_offset` | `integer` |  |  |
| `event` | `any` |  |  |
| `generation` | `string` | 是 |  |
| `neighbors` | `{ event_id: string, seq: integer, summary: string, type: string }[]` | 是 |  |
| `next_offset` | `integer` |  |  |
| `seq` | `integer` | 是 |  |
| `session_id` | `string` | 是 |  |
| `total_bytes` | `integer` |  |  |
| `truncated` | `boolean` |  |  |

#### `session.label_item`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `item_id` | `string` |  |  |
| `label` | `string` | 是 |  |
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `item_id` | `string` | 是 |  |
| `label` | `string` |  |  |

#### `session.list`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `all` | `boolean` |  |  |
| `archived` | `boolean` |  |  |
| `cwd` | `string` |  |  |
| `limit` | `integer` |  |  |
| `loaded` | `boolean` |  |  |
| `parent_session_id` | `string` |  |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `mare.Session[]` | 是 |  |

#### `session.list_items`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `branch` | `"current" \| "all"` |  |  |
| `direction` | `"asc" \| "desc"` |  |  |
| `limit` | `integer` |  |  |
| `types` | `string[]` |  |  |
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `object[]` | 是 |  |
| `leaf_id` | `string` |  |  |

#### `session.list_records`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `branch` | `"current" \| "all"` |  |  |
| `kind` | `string` | 是 |  |
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `any[]` | 是 |  |

#### `session.load`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `path` | `string` |  |  |
| `session_id` | `string` |  |  |
| `subscribe` | `boolean` |  |  |

结果: `mare.Session`

#### `session.rewind`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `before_item_id` | `string` |  |  |
| `restore_files` | `boolean` |  |  |
| `session_id` | `string` |  |  |
| `summarize` | `boolean` |  |  |

结果: `mare.Session`

#### `session.search`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `cursor` | `string` |  |  |
| `event_filters` | `{ event_types?: string[], seq_from?: integer, seq_to?: integer, surfaces?: "current" \| "shadowed" \| "log-only"[], time_from?: string, time_to?: string }` |  |  |
| `filters` | `object` |  |  |
| `query` | `string` |  |  |
| `sort_direction` | `"asc" \| "desc"` |  |  |
| `sort_key` | `"relevance" \| "created_at" \| "updated_at"` |  |  |
| `step_bound` | `boolean` |  |  |
| `title_query` | `string` |  |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `cursor` | `string` |  |  |
| `generation` | `string` | 是 |  |
| `hits` | `object[]` | 是 |  |
| `incomplete` | `boolean` | 是 |  |

#### `session.search_items`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `cursor` | `string` |  |  |
| `event_filters` | `{ event_types?: string[], seq_from?: integer, seq_to?: integer, surfaces?: "current" \| "shadowed" \| "log-only"[], time_from?: string, time_to?: string }` |  |  |
| `filters` | `object` |  |  |
| `query` | `string` |  |  |
| `session_id` | `string` | 是 |  |
| `sort_direction` | `"asc" \| "desc"` |  |  |
| `sort_key` | `"relevance" \| "created_at" \| "updated_at"` |  |  |
| `step_bound` | `boolean` |  |  |
| `title_query` | `string` |  |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `cursor` | `string` |  |  |
| `generation` | `string` | 是 |  |
| `hits` | `object[]` | 是 |  |
| `incomplete` | `boolean` | 是 |  |

#### `session.snapshot`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `before_item_id` | `string` |  |  |
| `effort` | `string` |  |  |
| `model` | `string` |  |  |
| `name` | `string` |  |  |
| `request_id` | `string` |  |  |
| `session_id` | `string` | 是 |  |

结果: `mare.Session`

#### `session.trace`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `ancestors` | `{ created?: any, session_id: string, title_available: boolean }[]` | 是 |  |
| `complete` | `boolean` | 是 |  |
| `descendants` | `object[]` | 是 |  |
| `incomplete` | `boolean` | 是 |  |
| `metadata_only` | `boolean` | 是 |  |
| `parent_boundary` | `boolean` | 是 |  |
| `root` | `{ created?: any, session_id: string, title_available: boolean }` |  |  |
| `scope` | `string` | 是 |  |
| `target` | `{ created?: any, session_id: string, title_available: boolean }` | 是 |  |

#### `session.trace_item`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `event_id` | `string` |  |  |
| `seq` | `integer` |  |  |
| `session_id` | `string` |  |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `availability` | `string` | 是 |  |
| `derived_event_seqs` | `integer[]` | 是 |  |
| `entry_id` | `string` |  |  |
| `event_id` | `string` | 是 |  |
| `incomplete` | `boolean` | 是 |  |
| `replaced_by` | `integer` |  |  |
| `replaced_event_seqs` | `integer[]` | 是 |  |
| `replacement_chain` | `integer[]` | 是 |  |
| `role` | `string` |  |  |
| `seq` | `integer` | 是 |  |
| `session_id` | `string` | 是 |  |
| `source_event_seqs` | `integer[]` | 是 |  |
| `summary` | `string` | 是 |  |
| `surface` | `string` | 是 |  |
| `timestamp` | `any` |  |  |
| `type` | `string` | 是 |  |

#### `session.unarchive`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `session_id` | `string` | 是 |  |

结果: `object`

#### `session.update`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `expected_revision` | `integer` |  |  |
| `name` | `string` | 是 |  |
| `session_id` | `string` | 是 |  |

结果: `mare.Session`

### `shutdown`

无参数。

结果: `OkResult`

### spill

#### `spill.delete`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `spill_id` | `string` | 是 |  |
| `session_id` | `string` | 是 |  |

结果: `object`

#### `spill.list_backends`

无参数。

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `{ name: string, selected: boolean }[]` | 是 |  |

#### `spill.read`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `encoding` | `"text" \| "base64"` |  |  |
| `limit` | `integer` |  |  |
| `offset` | `integer` |  |  |
| `spill_id` | `string` | 是 |  |
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `content` | `string` |  |  |
| `data_base64` | `string` |  |  |
| `next_offset` | `integer` |  |  |
| `size` | `integer` |  |  |

#### `spill.save`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `backend` | `string` |  |  |
| `content` | `string` |  |  |
| `data_base64` | `string` |  |  |
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `size` | `integer` | 是 |  |
| `spill_id` | `string` | 是 |  |

### state

#### `state.compare_exchange`

Atomically replace durable namespace state at `expected_revision` (`ok`, `conflict` with the current snapshot, or `rejected`).
Strict JSON preserves null and empty containers; deletion requires `null` and retains a monotonic revision. Cancellation before publication prevents writes; after publication admission rollback is not guaranteed, and `unknown_state` requires reread/reconciliation.

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `namespace` | `string` | 是 |  |
| `expected_revision` | `integer ≥ 0` | 是 |  |
| `value` | `any` | 是 |  |
| `delete` | `boolean` |  | (default `false`) |

结果: `StateCompareExchangeResult`

#### `state.get`

无参数。

结果: `object`

#### `state.snapshot`

Read isolated durable application state (distinct from agent `state.get`).
Absent or deleted namespaces report `exists: false` and `null` value with tombstone revision retained.

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `namespace` | `string` | 是 |  |

结果: `StateSnapshotResult`

### status

#### `status.get`

无参数。

结果: `mare.Status`

### `steer`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `text` | `string` | 是 |  |
| `attachments` | `Attachment[]` |  | (default `[]`) |
| `content` | `ContentPart[]` |  | Optional structured content parts (text, image, video, audio, file) alongside `attachments`. |

结果: `OkResult`

### subagent

#### `subagent.cancel`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `subagent_id` | `string` | 是 |  |
| `session_id` | `string` | 是 |  |

结果: `object`

#### `subagent.get`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `subagent_id` | `string` | 是 |  |
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `ended_at_ms` | `integer` |  |  |
| `error` | `string` |  |  |
| `label` | `string` |  |  |
| `name` | `string` |  |  |
| `parent_session_id` | `string` |  |  |
| `run_id` | `string` |  |  |
| `seq` | `integer` |  |  |
| `started_at_ms` | `integer` | 是 |  |
| `status` | `"running" \| "completed" \| "failed" \| "cancelled"` | 是 |  |
| `subagent_id` | `string` | 是 | Unique identifier (child session id) of the subagent. |
| `task` | `string` |  |  |

#### `subagent.list`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `cursor` | `string` |  |  |
| `limit` | `integer` |  |  |
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `object[]` | 是 |  |
| `next_cursor` | `string` |  |  |

#### `subagent.start`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `config` | `object` |  |  |
| `cwd` | `string` |  |  |
| `effort` | `string` |  |  |
| `label` | `string` |  |  |
| `messages` | `object[]` |  |  |
| `model` | `string` |  |  |
| `name` | `string` |  |  |
| `output_schema` | `object` |  |  |
| `params` | `object` |  |  |
| `persona` | `string` |  |  |
| `phase` | `string` |  |  |
| `prompt` | `string` | 是 |  |
| `run_id` | `string` |  |  |
| `sections` | `object[]` |  |  |
| `seq` | `integer` |  |  |
| `system` | `string` |  |  |
| `task` | `string` |  |  |
| `tools` | `string[]` |  |  |
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `ended_at_ms` | `integer` |  |  |
| `error` | `string` |  |  |
| `label` | `string` |  |  |
| `name` | `string` |  |  |
| `parent_session_id` | `string` |  |  |
| `run_id` | `string` |  |  |
| `seq` | `integer` |  |  |
| `started_at_ms` | `integer` | 是 |  |
| `status` | `"running" \| "completed" \| "failed" \| "cancelled"` | 是 |  |
| `subagent_id` | `string` | 是 | Unique identifier (child session id) of the subagent. |
| `task` | `string` |  |  |

#### `subagent.steer`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `subagent_id` | `string` | 是 |  |
| `text` | `string` | 是 |  |
| `session_id` | `string` | 是 |  |

结果: `object`

#### `subagent.wait`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `subagent_id` | `string` | 是 |  |
| `timeout_ms` | `integer` |  |  |
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `error` | `string` |  |  |
| `messages` | `object[]` |  |  |
| `status` | `"running" \| "completed" \| "failed" \| "cancelled"` | 是 |  |
| `subagent_id` | `string` | 是 | Unique identifier (child session id) of the subagent. |
| `text` | `string` |  |  |
| `timed_out` | `boolean` | 是 |  |
| `usage` | `object` |  |  |

### terminal

#### `terminal.close`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `grace_ms` | `integer` |  | Optional SIGTERM grace period in milliseconds (0..30000, default 3000). |
| `terminal_id` | `string` | 是 | Owned terminal identifier returned by `terminal.create`. |
| `session_id` | `string` | 是 |  |

结果: `mare.TerminalSessionSnapshot`

#### `terminal.create`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `args` | `string[]` |  |  |
| `buffer_bytes` | `integer` |  |  |
| `cmd` | `string` |  |  |
| `cols` | `integer` |  | Terminal columns (1..500, default 80). |
| `cwd` | `string` |  |  |
| `emulate` | `boolean` |  |  |
| `env` | `map&lt;string, string&gt;` |  |  |
| `name` | `string` |  | Optional unique name within this owner (1..128 bytes). |
| `rows` | `integer` |  | Terminal rows (1..200, default 24). |
| `scrollback_lines` | `integer` |  |  |
| `session_id` | `string` | 是 |  |

结果: `mare.TerminalSessionSnapshot`

#### `terminal.list`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `mare.TerminalSessionSnapshot[]` | 是 |  |

#### `terminal.read`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `count` | `integer` |  |  |
| `max_bytes` | `integer` |  | Maximum output bytes to return (1..4194304, default 262144). Applies to both incremental `output_offset` slicing (UTF-8 safe, floor one char) and VT page mode as well as `screen`; sets `truncated` true when capped. |
| `offset` | `integer` |  |  |
| `output_offset` | `integer` |  |  |
| `screen` | `boolean` |  |  |
| `terminal_id` | `string` | 是 | Owned terminal identifier returned by `terminal.create`. |
| `wait_ms` | `integer` |  | Optional bounded wait in milliseconds (0..60000). |
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `alternate_screen` | `boolean` |  |  |
| `cols` | `integer` | 是 |  |
| `command_exit_code` | `integer` |  |  |
| `exit_code` | `integer` |  |  |
| `exit_signal` | `integer` |  |  |
| `line_begin` | `integer` | 是 |  |
| `line_end` | `integer` | 是 |  |
| `name` | `string` |  |  |
| `next_output_offset` | `integer` | 是 |  |
| `output_offset` | `integer` | 是 |  |
| `pid` | `integer` |  |  |
| `prompt_generation` | `integer` |  |  |
| `rows` | `integer` | 是 |  |
| `screen` | `string` |  |  |
| `status` | `"running" \| "completed" \| "failed" \| "cancelled"` | 是 |  |
| `terminal_id` | `string` | 是 |  |
| `text` | `string` | 是 |  |
| `total_lines` | `integer` | 是 |  |
| `truncated` | `boolean` | 是 |  |
| `view_truncated` | `boolean` |  |  |

#### `terminal.resize`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `cols` | `integer` | 是 | Terminal columns (1..500, default 80). |
| `rows` | `integer` | 是 | Terminal rows (1..200, default 24). |
| `terminal_id` | `string` | 是 | Owned terminal identifier returned by `terminal.create`. |
| `session_id` | `string` | 是 |  |

结果: `object`

#### `terminal.send`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `max_bytes` | `integer` |  | Maximum output bytes to return (1..4194304, default 262144). Output is truncated at a UTF-8 boundary (always returning at least one character if non-empty) and sets `truncated` true; when `screen` is true, rendered screen is head-trimmed to fit and sets `view_truncated`. |
| `screen` | `boolean` |  |  |
| `submit` | `boolean` |  |  |
| `terminal_id` | `string` | 是 | Owned terminal identifier returned by `terminal.create`. |
| `text` | `string` |  |  |
| `wait_ms` | `integer` |  | Optional bounded wait in milliseconds (0..60000). |
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `alternate_screen` | `boolean` |  |  |
| `cols` | `integer` | 是 |  |
| `command_exit_code` | `integer` |  |  |
| `exit_code` | `integer` |  |  |
| `exit_signal` | `integer` |  |  |
| `name` | `string` |  |  |
| `next_output_offset` | `integer` | 是 |  |
| `output` | `string` | 是 |  |
| `output_offset` | `integer` | 是 |  |
| `pid` | `integer` |  |  |
| `prompt_generation` | `integer` |  |  |
| `rows` | `integer` | 是 |  |
| `screen` | `string` |  |  |
| `status` | `"running" \| "completed" \| "failed" \| "cancelled"` | 是 |  |
| `terminal_id` | `string` | 是 |  |
| `timed_out` | `boolean` | 是 |  |
| `truncated` | `boolean` | 是 |  |
| `view_truncated` | `boolean` |  |  |

#### `terminal.signal`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `signal` | `"SIGINT" \| "SIGTERM" \| "SIGKILL" \| "SIGTSTP" \| "SIGHUP"` | 是 |  |
| `terminal_id` | `string` | 是 | Owned terminal identifier returned by `terminal.create`. |
| `session_id` | `string` | 是 |  |

结果: `object`

### theme

#### `theme.cancel_preview`

无参数。

结果: `mare.ThemeSnapshot`

#### `theme.get`

无参数。

结果: `mare.ThemeSnapshot`

#### `theme.list`

无参数。

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `{ label: string, name: string, origin: string, variants: "dark" \| "light"[] }[]` | 是 |  |

#### `theme.override`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | `string` | 是 |  |
| `styles` | `map&lt;string, object&gt;` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `registration_id` | `string` | 是 |  |

#### `theme.preview`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `name` | `string` | 是 |  |

结果: `mare.ThemeSnapshot`

#### `theme.register`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `definition` | `object` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `registration_id` | `string` | 是 |  |

#### `theme.select`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `name` | `string` | 是 |  |
| `save` | `boolean` |  |  |

结果: `mare.ThemeSnapshot`

### tools

#### `tools.register`

Atomically register a batch of host tools alongside built-ins (removed on disconnect).

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `tools` | `ToolSpec[]` | 是 |  |

结果: `ToolsRegisterResult`

#### `tools.unregister`

`tools.unregister` (host → mare)

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `ids` | `string[]` | 是 |  |

结果: `ToolsUnregisterResult`

### ui

#### `ui.list_markdown_presenters`

无参数。

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `{ language: string, preview: boolean, requires_artifact_images: boolean, timeout_ms: integer }[]` | 是 |  |

#### `ui.markdown_cancel`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | `string` | 是 |  |
| `session_id` | `string` | 是 |  |

结果: `object`

#### `ui.markdown_document`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `base_node` | `mare.Node` |  |  |
| `id` | `string` | 是 |  |
| `replay` | `boolean` |  |  |
| `source` | `string` | 是 |  |
| `viewport` | `{ height?: integer, supports_artifact_images?: boolean, supports_images?: boolean, width?: integer }` |  |  |
| `session_id` | `string` | 是 |  |

结果: `mare.MarkdownSnapshot`

#### `ui.markdown_forget`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | `string` | 是 |  |
| `session_id` | `string` | 是 |  |

结果: `object`

#### `ui.markdown_snapshot`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | `string` | 是 |  |
| `session_id` | `string` | 是 |  |

结果: `mare.MarkdownSnapshot`

#### `ui.register_entry_renderer`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `kind` | `string` | 是 |  |
| `callbacks` | `"render"[]` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `registration_id` | `string` | 是 |  |

#### `ui.register_markdown_transform`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `message_types` | `"user" \| "assistant" \| "assistant-thinking" \| "custom" \| "summary" \| "changelog"[]` |  |  |
| `callbacks` | `"transform"[]` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `registration_id` | `string` | 是 |  |

#### `ui.select.highlight`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `selectId` | `string` | 是 |  |
| `index` | `integer ≥ 0` | 是 | 0-based item index |
| `tab` | `integer ≥ 0` |  | 0-based tab index (default `0`) |

结果: `UiSelectHighlightResult`

#### `ui.transform_markdown`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `available_width` | `integer` |  |  |
| `is_streaming` | `boolean` |  |  |
| `message_id` | `string` |  |  |
| `message_type` | `"user" \| "assistant" \| "assistant-thinking" \| "custom" \| "summary" \| "changelog"` |  |  |
| `text` | `string` | 是 |  |
| `timestamp` | `integer` |  |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `text` | `string` | 是 |  |

### usage

#### `usage.get`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `session_id` | `string` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `context_tokens` | `integer` | 是 |  |
| `rate_limits` | `map&lt;string, { at: number, credits?: string, limit_name?: string, primary?: object, reached?: string, secondary?: object }&gt;` | 是 |  |
| `totals` | `object` | 是 |  |

### web

#### `web.fetch`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `timeout_ms` | `integer` |  |  |
| `url` | `string` | 是 |  |

结果: `mare.WebFetchResult`

#### `web.list_providers`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `kind` | `"search" \| "fetch"` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `data` | `{ available: boolean, id: string, selected: boolean, unconfined: boolean }[]` | 是 |  |
| `next_cursor` | `string` |  |  |
| `reason` | `string` |  |  |

#### `web.register_fetch`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | `string` | 是 |  |
| `unconfined` | `boolean` |  |  |
| `callbacks` | `"fetch"[]` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `registration_id` | `string` | 是 |  |

#### `web.register_search`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | `string` | 是 |  |
| `unconfined` | `boolean` |  |  |
| `callbacks` | `"search"[]` | 是 |  |

结果:

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `registration_id` | `string` | 是 |  |

#### `web.search`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `queries` | `string[]` | 是 |  |
| `timeout_ms` | `integer` |  |  |

结果: `mare.WebSearchResult`

## 通知（mare → 客户端）

### `$/cancelRequest`

Cancels an outstanding mare-to-host request. Late replies to this ID are ignored.

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | `RequestId` | 是 |  |

### `dropped`

Drop count for unretained `lossy` or refused events omitted from external stream consumers.

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `count` | `integer ≥ 0` | 是 |  |

### `event`

Envelope of an `event` notification (`SPEC §5.8.3`): unified across RPC and headless streams.

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `type` | `string` | 是 | kernel event name, e.g. `agent/start`, `agent/stream`, `agent/tool-end`, `agent/end` |
| `session_id` | `string \| null` |  | session the event belongs to |
| `session_epoch` | `string \| null` |  | opaque in-memory epoch identifier that rotates on every session create, load, or switch |
| `seq` | `integer ≥ 0` |  | per-session, per-epoch sequence number (1-based, contiguous) (default `0`) |
| `turn_id` | `string \| null` |  | run (prompt) the event belongs to — matches `PromptResult.turnId` |
| `ignorable` | `boolean \| null` |  | whether a client that does not recognize this event type may skip it |
| `data` | `any` |  |  |

### `fs/changed`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `watchId` | `string` | 是 |  |
| `changedPaths` | `string[]` | 是 |  |
| `truncated` | `boolean` |  |  |

### `lagged`

Sequence range omitted when an ordinary consumer cursor fell behind the bounded event log.

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `from_seq` | `integer ≥ 0` | 是 |  |
| `to_seq` | `integer ≥ 0` | 是 |  |

### `peer.idle`

`peer.idle` notification (mare → peer).

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `subscriptionId` | `string \| null` |  |  |
| `pid` | `integer ≥ 0` | 是 |  |
| `name` | `string \| null` |  |  |
| `state` | `string` | 是 | "idle" \| "exited" |

### `peer.message_status`

`peer.message_status` notification (mare → peer): the receiving user's decision on a held
message.

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | `string` | 是 |  |
| `status` | `string` | 是 | "delivered" \| "rejected" |
| `reason` | `string \| null` |  |  |

### `snapshot`

`snapshot` notification (mare → host): emitted immediately after an `events.subscribe` reply
with `mode = "baseline"`, and immediately after `lagged` when a live cursor is evicted (`SPEC §5.8.3`).

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `session_id` | `string \| null` |  |  |
| `session_epoch` | `string` | 是 |  |
| `seq` | `integer ≥ 0` | 是 | Ring tail sequence number `S` at the moment of the non-yielding cut; following events start at `S + 1`. |
| `baseline_id` | `string` | 是 | Opaque handle for paging `parts` via `baseline.read`. |
| `retained` | `object` |  | Retained state (`events`, `status`, `queue`, `active_turn`, `active_items` skeletons, pending approvals/interactions). (default `{}`) |
| `parts` | `string[]` |  | Baseline parts available to page via `baseline.read` (e.g. `["entries", "active_items"]`). (default `[]`) |

### `status/changed`

`status/changed` (mare → host): the unified agent state of SPEC §5.10.

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `state` | `string` | 是 | idle \| working \| blocked |
| `message` | `string` |  | what it is doing or waiting for ("bash: cargo test", "waiting: Allow git push?") (default `""`) |
| `session` | `StatusSession` |  | (default `{"id": null, "path": null, "resume": null}`) |
| `cwd` | `string \| null` |  |  |
| `model` | `string \| null` |  |  |
| `pid` | `integer \| null` |  |  |
| `seq` | `integer ≥ 0` | 是 | strictly increasing; drop updates with a lower seq than the last one seen |

### `stream.failed`

`event` notification params — exactly one `mare -p --json` line.
An event stream is incomplete and this connection will close.

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `error` | `string` | 是 |  |

### `ui.editor_config`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `prompt` | `string \| null` |  |  |
| `placeholder` | `string \| null` |  |  |
| `busyPlaceholder` | `string \| null` |  |  |
| `border` | `string \| null` |  |  |

### `ui.editor_hint`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `text` | `string` | 是 |  |

### `ui.markdown_changed`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | `string` | 是 |  |
| `source` | `string` | 是 |  |
| `revision` | `integer ≥ 0` | 是 |  |
| `generation` | `integer ≥ 0` | 是 |  |
| `session_id` | `string \| null` |  |  |
| `session_generation` | `string \| null` |  |  |
| `pending` | `integer ≥ 0` | 是 |  |
| `enhanced` | `boolean` | 是 |  |
| `supports_artifact_images` | `boolean` | 是 |  |
| `diagnostic` | `string \| null` |  |  |
| `node` | `any` | 是 | Existing Node description. Image bytes become bounded canonical base64 `data`; no paths, callbacks, tokens, or userdata. Deserialize via mare.ui.node_from_wire in a Lua frontend. |
| `expanded_node` | `any` | 是 | Same Markdown document with each enhanced fence followed by its complete source. |

### `ui.notify`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `text` | `string` | 是 |  |
| `level` | `string \| null` |  | info \| success \| warning \| error |

### `ui.select.close`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `selectId` | `string` | 是 |  |

### `ui.select.update`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `selectId` | `string` | 是 |  |
| `items` | `UiSelectItem[]` |  |  |
| `tabs` | `UiSelectTab[]` |  |  |

### `ui.set_editor`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `text` | `string` | 是 |  |
| `keepDraft` | `boolean` |  | (default `false`) |
| `prepend` | `boolean` |  | (default `false`) |

### `ui.status`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | `string` | 是 |  |
| `align` | `string` | 是 |  |
| `order` | `integer` |  | (default `0`) |
| `keep` | `boolean` |  | (default `false`) |
| `text` | `string \| null` |  |  |

### `ui.widget`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | `string` | 是 |  |
| `slot` | `string` | 是 |  |
| `order` | `integer` |  | (default `0`) |
| `text` | `string \| null` |  |  |

## 通知（客户端 → mare）

### `provider.stream_delta`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `streamId` | `string` | 是 |  |
| `event` | `any` | 是 |  |

### `tool.update`

`tool.update` notification (host → mare): incremental progress for an in-flight `tool.call`.

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `callId` | `string` | 是 | Active `tool.call` identifier from [`ToolCallParams::call_id`]. |
| `partial` | `ToolUpdatePartial` | 是 | Incremental update payload matching `tctx.update(partial)` / `agent/tool-update` (for example `{"output": "..."}`). |

## 回调（mare → 客户端的请求）

### `approval.request`

`approval.request` (mare → host): a tool call or a network host needs approval.
No answer (timeout, disconnect, error, invalid result) counts as `deny`.

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `kind` | `string` | 是 | "tool" or "network" |
| `approvalId` | `string \| null` |  | unique approval lifecycle id (pairs with `approval/requested` and `approval/resolved`) |
| `callId` | `string \| null` |  | tool call id (kind = tool) |
| `tool` | `string \| null` |  | tool name (kind = tool) |
| `arguments` | `any` |  | the call's arguments (kind = tool) |
| `command` | `string \| null` |  | shell command, when the tool runs one |
| `diff` | `string \| null` |  | proposed change (patch / edit), when the tool writes files |
| `host` | `string \| null` |  | host:port (kind = network) |
| `cwd` | `string` | 是 |  |
| `reason` | `string \| null` |  | why approval is needed (from the policy vote) |
| `sideEffect` | `string \| null` |  | "read" \| "write" \| "external" |
| `unconfined` | `boolean` |  | runs outside the local sandbox (MCP / RPC-host tools) (default `false`) |
| `proposedAmendment` | `any` |  | a rule the policy proposes for `allowAmend` (opaque to core) |
| `requestedPermissions` | `PermissionProfile \| null` |  | Explicit permission increment requested by this tool call (read/write paths, network hosts). |
| `scope` | `PermissionGrantScope \| null` |  | Requested maximum lifetime, when this is a structured permission request. |

结果: `ApprovalRequestResult`

### `callback.call`

`callback.call`: server → client request invoking one contract callback on a registration the
client holds (D11, SPEC §5.8.1 "回调"). Arguments match the callback's params schema; result is
checked against its result schema.

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `registration_id` | `string` | 是 |  |
| `callback` | `string` | 是 |  |
| `session_id` | `string \| null` |  |  |
| `turn_id` | `string \| null` |  |  |
| `call_id` | `string \| null` |  |  |
| `arguments` | `any` | 是 |  |

结果: `any`

### `mcp.elicitation`

`mcp.elicitation` (mare → host): an MCP server requested user input or URL confirmation.

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `server` | `string` | 是 |  |
| `requestId` | `any` |  |  |
| `mode` | `string \| null` |  |  |
| `message` | `string` |  | (default `""`) |
| `requestedSchema` | `any` |  |  |
| `url` | `string \| null` |  |  |
| `elicitationId` | `string \| null` |  |  |
| `_meta` | `any` |  |  |

结果: `McpElicitationResult`

### `provider.stream`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `registrationId` | `string` | 是 |  |
| `provider` | `string` | 是 |  |
| `streamId` | `string` | 是 |  |
| `request` | `any` | 是 |  |

结果: `object`

### `service.call`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `registration_id` | `string` | 是 |  |
| `service` | `string` | 是 |  |
| `method` | `string` | 是 |  |
| `arguments` | `any` | 是 |  |
| `caller_id` | `string \| null` |  | Server-derived correlation only; not a permission grant or a client-supplied id. |
| `session_id` | `string \| null` |  | The session a session-scoped call is bound to. |

结果: `any`

### `tool.call`

`tool.call` (mare → host)

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `name` | `string` | 是 |  |
| `callId` | `string` | 是 |  |
| `arguments` | `any` |  |  |
| `idempotencyKey` | `string \| null` |  |  |
| `cwd` | `string \| null` |  |  |

结果: `ToolCallResult`

### `ui.confirm`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `prompt` | `string` | 是 |  |
| `default` | `boolean \| null` |  |  |

结果: `UiConfirmResult`

### `ui.editor`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `title` | `string` |  | (default `""`) |
| `prefill` | `string` |  | (default `""`) |

结果: `UiEditorResult`

### `ui.input`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `title` | `string` |  | (default `""`) |
| `placeholder` | `string` |  | (default `""`) |
| `default` | `string \| null` |  |  |
| `secret` | `boolean` |  | (default `false`) |

结果: `UiInputResult`

### `ui.questions`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `title` | `string \| null` |  |  |
| `questions` | `UiQuestionItem[]` | 是 |  |

结果: `UiQuestionsResult`

### `ui.select`

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `selectId` | `string \| null` |  |  |
| `title` | `string` |  | (default `""`) |
| `titleRight` | `string \| null` |  |  |
| `body` | `string[]` |  | Explanatory lines shown above the options. |
| `items` | `UiSelectItem[]` | 是 |  |
| `selected` | `integer ≥ 0` |  | 0-based preselected index (default `0`) |
| `filter` | `string \| null` |  |  |
| `tabs` | `UiSelectTab[]` |  |  |
| `tab` | `integer ≥ 0` |  | 0-based initial tab index (default `0`) |
| `kind` | `string \| null` |  | "list" \| "confirm" |
| `keys` | `UiSelectKey[]` |  |  |
| `vim` | `boolean \| null` |  |  |
| `hasHighlight` | `boolean \| null` |  |  |

结果: `UiSelectResult`

## 错误码

错误的 `data.code` 说明出了什么错，`data.data` 是附加数据。服务自己的错误码写作 `<服务>.<名字>`，由服务契约声明（`services.list` 会列出）；其余一律为 `internal`。

| `data.code` | number | meaning |
|---|---|---|
| `parse_error` | `-32700` | the message is not valid JSON |
| `invalid_request` | `-32600` | the message is not a valid request |
| `method_not_found` | `-32601` | no such method, or it is not exported to this caller |
| `invalid_arguments` | `-32602` | the arguments do not match the method's schema |
| `invalid_result` | `-32000` | the provider's result does not match the method's schema |
| `internal` | `-32603` | an unexpected failure; the message is bounded and carries no raw error value |
| `cancelled` | `-32800` | cancelled by the caller, an owner release or a shutdown |
| `inactive_ctx` | `-32000` | the caller's context was disposed; it can no longer register anything |
| `timed_out` | `-32000` | a deadline passed before the work finished |
| `disconnected` | `-32000` | the connection that implements or awaits the call went away |
| `denied` | `-32000` | not allowed for the connection this work runs for |
| `unavailable` | `-32000` | the service or its provider is not available |
| `unknown_session` | `-32000` | no session with that id |
| `stale_session` | `-32000` | the session changed since the id was obtained |
| `overloaded` | `-32000` | admission refused before the work started; try again later |
| `busy` | `-32000` | the target cannot take the request now and it cannot be queued |
| `unsupported` | `-32000` | no backend or model supports the requested capability |
| `unsupported_version` | `-32000` | the protocol major version is not supported |
| `request_id_conflict` | `-32000` | a request id was reused with different content |
| `persist_failed` | `-32000` | durable session persistence failed |
| `invalid_namespace` | `-32000` | the state namespace name is not valid |
| `invalid_value` | `-32000` | the state value is not valid |
| `read_only` | `-32000` | the state namespace is read-only here |
| `lock_timeout` | `-32000` | the state lock was not acquired in time |
| `corrupt` | `-32000` | the stored state cannot be read |
| `revision_exhausted` | `-32000` | the state revision counter is exhausted |
| `io` | `-32000` | the state could not be read or written |
| `unknown_state` | `-32000` | the state outcome is unknown |
