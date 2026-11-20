# RPC リファレンス

`mare --rpc` のすべてのメソッド、通知、コールバック。`mare rpc schema` から抽出しています。フィールド名は camelCase です。RPC でのセッションの流れと例は [JSON-RPC](../integrate/rpc.md) を参照してください。

> このページは `scripts/gen_docs.py` がコードから生成します。手で編集しないでください。説明文はコード由来のため英語のままです。

プロトコルバージョン: **2.3**

## メソッド（クライアント → mare）

### `abort`

Interrupt the active turn and cancel any pending `tool.call`.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string \| null` |  |  |
| `requestId` | `string \| null` |  | Idempotency key: a repeated `abort` with the same `requestId` in the same session returns the original cancelled inputs without cancelling a newer turn or clearing newer queue entries; the same id with different content is `REQUEST_ID_CONFLICT`. |

結果: `AbortResult`

### agent

#### `agent.queue_clear`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `cancelled` | `{ content?: object[], delivery: "steer" \| "follow_up", id: string, images: { mime: string, path?: string, size?: integer }[], text: string }[]` | はい |  |

#### `agent.queue_list`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `data` | `{ content?: object[], delivery: "steer" \| "follow_up", id: string, images: { mime: string, path?: string, size?: integer }[], text: string }[]` | はい |  |
| `next_cursor` | `string` |  |  |

#### `agent.queue_remove`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | `string` | はい |  |
| `session_id` | `string` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `content` | `object[]` |  | Optional ordered content blocks with image bytes stripped. |
| `delivery` | `"steer" \| "follow_up"` | はい | Delivery lane (`steer` or `follow_up`). |
| `id` | `string` | はい | Stable queued input id. |
| `images` | `{ mime: string, path?: string, size?: integer }[]` | はい | Queued image attachment metadata. |
| `text` | `string` | はい | Queued input text. |

### baseline

#### `baseline.read`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `baseline_id` | `string` | はい |  |
| `cursor` | `string` |  |  |
| `part` | `string` | はい |  |

結果: `{ data: any[], next_cursor?: string } \| { status: "stale" }`

### cells

#### `cells.cancel`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `cell_id` | `string` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `cancelled` | `boolean` | はい |  |

#### `cells.catalog`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `cursor` | `string` |  |  |
| `limit` | `integer` |  |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `data` | `{ declaration: string, description: string, name: string, output_schema: object, parameters: object }[]` | はい |  |
| `next_cursor` | `string` |  |  |

#### `cells.list`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `cursor` | `string` |  |  |
| `limit` | `integer` |  |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `data` | `{ cell_id: string, status: "running" \| "completed" }[]` | はい |  |
| `next_cursor` | `string` |  |  |

#### `cells.reset`

パラメーターなし。

結果: `object`

#### `cells.start`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `capabilities` | `string[]` |  |  |
| `cell_id` | `string` |  |  |
| `code` | `string` | はい |  |
| `max_output_tokens` | `integer` |  |  |
| `state_owner` | `string` |  |  |
| `timeout_ms` | `integer \| false` |  |  |
| `yield_time_ms` | `integer` |  |  |

結果: `mare.CellResult`

#### `cells.status`

パラメーターなし。

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `retains_state` | `boolean` | はい |  |
| `running` | `integer` | はい |  |
| `store_durable` | `boolean` | はい |  |
| `stored_keys` | `integer` | はい |  |

#### `cells.wait`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `cell_id` | `string` | はい |  |
| `max_output_tokens` | `integer` |  |  |
| `terminate` | `boolean` |  |  |
| `yield_time_ms` | `integer` |  |  |

結果: `mare.CellResult`

### commands

#### `commands.get`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `name` | `string` | はい |  |

結果: `object \| null`

#### `commands.list`

パラメーターなし。

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `data` | `object[]` | はい |  |
| `next_cursor` | `string` |  |  |

#### `commands.register`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `alias_of` | `string` |  |  |
| `args` | `string` |  |  |
| `auto_execute` | `boolean` |  |  |
| `availability` | `"always" \| "idle" \| "session" \| "main" \| "running" \| "tui" \| "always" \| "idle" \| "session" \| "main" \| "running" \| "tui"[]` |  |  |
| `description` | `string` |  |  |
| `local_only` | `boolean` |  |  |
| `name` | `string` | はい |  |
| `replace` | `boolean` |  |  |
| `callbacks` | `"complete" \| "run"[]` |  |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `registration_id` | `string` | はい |  |

#### `commands.run`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `input` | `{ content?: object[] }` |  |  |
| `line` | `string` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `result` | `any` |  |  |

### `compact`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string \| null` |  |  |
| `instructions` | `string \| null` |  |  |

結果: `OkResult`

### config

#### `config.describe`

Return redacted config metadata, provenance, and redacted warnings.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `keys` | `string[] \| null` |  | option names or dotted paths (default: all) |

結果: `ConfigDescribeResult`

### entry

#### `entry.renderer`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `kind` | `string` | はい |  |
| `scope` | `RegistrationScopeKind \| null` |  |  |
| `session_id` | `string \| null` |  |  |

結果: `OkResult`

### events

#### `events.list`

パラメーターなし。

結果: `EventsListResult`

#### `events.subscribe`

`events.subscribe`: subscribe to (or filter) a session's event stream (`SPEC §5.8.3`).

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string \| null` |  | session id to subscribe to (when omitted, updates the filter on the connection's current session) |
| `session_epoch` | `string \| null` |  | last observed `session_epoch`; mismatches fall back to `mode = "baseline"` |
| `last_seq` | `integer \| null` |  | last delivered `seq` within `session_epoch` for resumptive replay |
| `scope` | `RegistrationScopeKind \| null` |  |  |
| `include` | `string[] \| null` |  |  |
| `exclude` | `string[] \| null` |  |  |

結果: `EventsSubscribeResult`

### flags

#### `flags.get`

`flags.get` params.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `name` | `string` | はい |  |

結果: `FlagsGetResult`

#### `flags.list`

パラメーターなし。

結果: `FlagsListResult`

### `follow_up`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string \| null` |  |  |
| `text` | `string` | はい |  |
| `attachments` | `Attachment[]` |  | (default `[]`) |
| `content` | `ContentPart[]` |  | Optional structured content parts (text, image, video, audio, file) alongside `attachments`. |

結果: `OkResult`

### fs

#### `fs.list`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `path` | `string` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `data` | `{ file_name: string, is_directory: boolean, is_file: boolean }[]` | はい |  |
| `next_cursor` | `string` |  |  |

#### `fs.read`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `max_bytes` | `integer` |  |  |
| `path` | `string` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `data_base64` | `string` | はい |  |

#### `fs.stat`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `path` | `string` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `created_at_ms` | `integer` | はい |  |
| `is_directory` | `boolean` | はい |  |
| `is_file` | `boolean` | はい |  |
| `mode` | `integer` |  |  |
| `modified_at_ms` | `integer` | はい |  |
| `nlink` | `integer` |  |  |
| `size` | `integer` | はい |  |

#### `fs.unwatch`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `watchId` | `string` | はい |  |

結果: `FsUnwatchResult`

#### `fs.watch`

Connection-scoped policy-filtered file/tree watch (emits `fs/changed` notifications; cleaned up on disconnect).
Snapshot sets `truncated: true` if >8192 readable entries; includes `.git` unless denied by `can_read`.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `path` | `string` | はい |  |

結果: `FsWatchResult`

#### `fs.write`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `atomic` | `boolean` |  |  |
| `create_new` | `boolean` |  |  |
| `data_base64` | `string` | はい |  |
| `path` | `string` | はい |  |

結果: `object`

### hooks

#### `hooks.subscribe`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `event` | `string` | はい |  |
| `prepend` | `boolean` |  |  |
| `priority` | `integer` |  |  |
| `timeout_ms` | `integer` |  |  |
| `callbacks` | `"handle"[]` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `registration_id` | `string` | はい |  |

### `initialize`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `protocolVersion` | `string \| null` |  | Protocol version the host speaks (`major.minor`); the major version must match. |
| `client` | `ClientInfo \| null` |  |  |
| `capabilities` | `ClientCapabilities` |  | Callbacks the host can answer. Undeclared callbacks are never sent (defaults apply). (default `{"services": false, "callbacks": false, "providers": false, "tools": false, "ui": false, "approvals": false, "elicitation": false, "web": false, "renderers": false}`) |
| `callbackTimeoutMs` | `integer \| null` |  | Timeout for callbacks into the host in milliseconds (default 30000, clamped to 1..=3600000). |
| `approvalTimeoutMs` | `integer \| null` |  | Optional human approval timeout in milliseconds; absent means wait without a deadline. |

結果: `InitializeResult`

### jobs

#### `jobs.background`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | `string` | はい |  |

結果: `object`

#### `jobs.kill`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | `string` | はい |  |
| `reason` | `string` |  |  |
| `silent` | `boolean` |  |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `killed` | `boolean` | はい |  |

#### `jobs.list`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `owner` | `string` |  |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `data` | `object[]` | はい |  |
| `next_cursor` | `string` |  |  |

#### `jobs.read`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | `string` | はい |  |
| `max_bytes` | `integer` |  |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `done` | `boolean` |  |  |
| `dropped` | `integer` |  |  |
| `text` | `string` | はい |  |

### llm

#### `llm.get_model`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `ref` | `string` |  | describe this model instead (hidden or unlisted ones too); the selection is unchanged |
| `session_id` | `string` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `available` | `boolean` | はい |  |
| `context_window` | `integer` |  |  |
| `cost` | `{ cache_read?: number, cache_write?: number, input?: number, output?: number }` |  |  |
| `default_effort` | `string` |  |  |
| `defer_loading` | `boolean` | はい |  |
| `edit_tool` | `"apply_patch" \| "replace"` |  |  |
| `efforts` | `string[]` | はい |  |
| `id` | `string` | はい |  |
| `images` | `boolean` | はい |  |
| `max_output` | `integer` |  |  |
| `name` | `string` |  |  |
| `parameters` | `object[]` | はい |  |
| `provider` | `string` | はい |  |
| `ready` | `boolean` | はい |  |
| `ready_reason` | `string` |  |  |
| `reasoning` | `boolean` | はい |  |
| `ref` | `string` | はい |  |
| `route` | `string` |  |  |
| `route_error` | `string` |  |  |
| `unavailable_reason` | `string` |  |  |
| `wire_route` | `string` |  |  |

#### `llm.list_models`

パラメーターなし。

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `data` | `object[]` | はい |  |
| `next_cursor` | `string` |  |  |

#### `llm.list_providers`

パラメーターなし。

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `data` | `object[]` | はい |  |
| `next_cursor` | `string` |  |  |

#### `llm.login`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `key` | `string` |  |  |
| `method` | `"chatgpt" \| "device" \| "api_key" \| "auto"` |  |  |
| `provider` | `string` | はい |  |

結果: `object`

#### `llm.logout`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `provider` | `string` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `kept` | `string[]` | はい |  |
| `removed` | `string[]` | はい |  |
| `warnings` | `string[]` | はい |  |

#### `llm.set_effort`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `also_global` | `boolean` |  |  |
| `effort` | `string` | はい |  |
| `persistence` | `"session" \| "global"` |  |  |
| `save` | `boolean` |  |  |
| `scope` | `string` |  |  |
| `session_id` | `string` | はい |  |

結果: `object`

#### `llm.set_model`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `ref` | `string` | はい |  |
| `save` | `boolean` |  |  |
| `scope` | `"session" \| "global"` |  |  |
| `session_id` | `string` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `available` | `boolean` | はい |  |
| `context_window` | `integer` |  |  |
| `cost` | `{ cache_read?: number, cache_write?: number, input?: number, output?: number }` |  |  |
| `default_effort` | `string` |  |  |
| `defer_loading` | `boolean` | はい |  |
| `edit_tool` | `"apply_patch" \| "replace"` |  |  |
| `efforts` | `string[]` | はい |  |
| `id` | `string` | はい |  |
| `images` | `boolean` | はい |  |
| `max_output` | `integer` |  |  |
| `name` | `string` |  |  |
| `parameters` | `object[]` | はい |  |
| `provider` | `string` | はい |  |
| `ready` | `boolean` | はい |  |
| `ready_reason` | `string` |  |  |
| `reasoning` | `boolean` | はい |  |
| `ref` | `string` | はい |  |
| `route` | `string` |  |  |
| `route_error` | `string` |  |  |
| `unavailable_reason` | `string` |  |  |
| `wire_route` | `string` |  |  |

### markdown

#### `markdown.register_transform`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `messageTypes` | `MarkdownMessageType[] \| null` |  |  |
| `scope` | `RegistrationScopeKind \| null` |  |  |
| `session_id` | `string \| null` |  |  |

結果: `MarkdownRegisterTransformResult`

### mcp

#### `mcp.connect`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `server` | `string` | はい |  |

結果: `mare.McpServerStatus`

#### `mcp.get_prompt`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `arguments` | `map&lt;string, string&gt;` |  |  |
| `name` | `string` | はい |  |
| `server` | `string` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `description` | `string` |  |  |
| `messages` | `object[]` | はい |  |

#### `mcp.list_prompts`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `connect` | `boolean` |  |  |
| `server` | `string` |  |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `data` | `object[]` | はい |  |
| `next_cursor` | `string` |  |  |

#### `mcp.list_resources`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `connect` | `boolean` |  |  |
| `server` | `string` |  |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `data` | `object[]` | はい |  |
| `next_cursor` | `string` |  |  |
| `resource_templates` | `object[]` | はい |  |

#### `mcp.list_servers`

パラメーターなし。

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `data` | `mare.McpServerStatus[]` | はい |  |
| `errors` | `string[]` | はい |  |
| `next_cursor` | `string` |  |  |

#### `mcp.list_tools`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `connect` | `boolean` |  |  |
| `server` | `string` |  |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `data` | `object[]` | はい |  |
| `next_cursor` | `string` |  |  |

#### `mcp.read_resource`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `server` | `string` | はい |  |
| `uri` | `string` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `contents` | `object[]` | はい |  |

#### `mcp.reconnect`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `server` | `string` | はい |  |

結果: `mare.McpServerStatus`

### message

#### `message.append`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `content` | `string \| any[]` | はい |  |
| `delivery` | `{ deliver_as?: "steer" \| "follow_up" \| "next_turn", trigger_turn?: boolean, wait?: boolean }` |  |  |
| `details` | `any` |  |  |
| `display` | `boolean` |  |  |
| `request_id` | `string` |  |  |
| `timestamp` | `number` |  |  |
| `type` | `string` | はい |  |
| `session_id` | `string` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `duplicate` | `boolean` |  |  |
| `message` | `object` | はい |  |
| `ok` | `boolean` | はい |  |
| `result` | `object` |  |  |
| `status` | `"appended" \| "queued" \| "deferred" \| "triggered"` | はい |  |

#### `message.list_types`

パラメーターなし。

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `data` | `{ type: string }[]` | はい |  |
| `next_cursor` | `string` |  |  |

#### `message.register_type`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `type` | `string` | はい |  |
| `callbacks` | `"render" \| "validate"[]` |  |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `registration_id` | `string` | はい |  |

### models

#### `models.list`

パラメーターなし。

結果: `ModelsListResult`

### options

#### `options.get`

Read effective option values (matching `mare.o.<name>`). Sensitive fields (`config_sensitive`, `providers` keys/headers/query, credentials) are always redacted like `/config`.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string \| null` |  |  |
| `keys` | `string[] \| null` |  | option names or dotted paths (default: all) |
| `describe` | `boolean` |  | return per-key metadata (`effective`, `default`, `source`, `description`, `redacted`, …) instead of bare values (default `false`) |

結果: `object`

#### `options.set`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string \| null` |  |  |
| `values` | `object` | はい | name → value (e.g. `{"model": "openai/gpt-6.1-terra", "effort": "high"}`) |

結果: `OkResult`

### peer

#### `peer.client_close`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `handle` | `string` | はい |  |
| `timeoutMs` | `PeerTimeout \| null` |  |  |

結果: `PeerClientOutcome`

#### `peer.client_connect`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `target` | `PeerTarget` | はい |  |
| `timeoutMs` | `PeerTimeout \| null` |  |  |

結果: `PeerClientOutcome`

#### `peer.client_info`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `handle` | `string` | はい |  |
| `timeoutMs` | `PeerTimeout \| null` |  |  |

結果: `PeerClientOutcome`

#### `peer.client_list`

パラメーターなし。

結果: `PeerClientOutcome`

#### `peer.client_send`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `handle` | `string` | はい |  |
| `text` | `string` | はい |  |
| `notifyWhenIdle` | `boolean` |  | (default `false`) |
| `queueOnly` | `boolean` |  | (default `false`) |
| `timeoutMs` | `PeerTimeout \| null` |  |  |

結果: `PeerClientOutcome`

#### `peer.client_status`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `handle` | `string` | はい |  |
| `timeoutMs` | `PeerTimeout \| null` |  |  |

結果: `PeerClientOutcome`

#### `peer.client_wait_idle`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `handle` | `string` | はい |  |
| `currentOrNext` | `boolean` |  | (default `false`) |
| `timeoutMs` | `PeerTimeout \| null` |  |  |

結果: `PeerClientOutcome`

#### `peer.client_wait_message`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `handle` | `string` | はい |  |
| `id` | `string` | はい |  |
| `timeoutMs` | `PeerTimeout \| null` |  |  |

結果: `PeerClientOutcome`

#### `peer.idle_subscribe`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `subscriptionId` | `string` | はい |  |
| `currentOrNext` | `boolean` |  | (default `false`) |

結果: `PeerIdleSubscribeResult`

#### `peer.idle_unsubscribe`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `subscriptionId` | `string` | はい |  |

結果: `PeerIdleUnsubscribeResult`

#### `peer.info`

パラメーターなし。

結果: `PeerInfo`

#### `peer.message`

`peer.message` params: a message from another session. Where the socket reports the
connecting process (Unix credentials), a `from` that disagrees with it is refused: a `pid`
other than the connecting process's, or the `name` of a registered session that isn't it.
Everything else in `from`, and `policy`, is self-reported: shown only, never grounds for
allowing anything. Always held until the receiving user confirms (SPEC §5.11); a plugin can
take it over via the `peer/inbound` event. Never an approval.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `from` | `PeerRef` |  | (default `{"name": null, "pid": null, "cwd": null, "sessionId": null}`) |
| `text` | `string` | はい |  |
| `notifyWhenIdle` | `boolean` |  | also send one `peer.idle` notification on this connection the next time the receiver goes idle (default `false`) |
| `queueOnly` | `boolean` |  | enqueue the message without waking an idle receiver (default `false`) |
| `policy` | `any` |  | the sender's policy as it reports it (display only until identities can be verified) |

結果: `PeerMessageResult`

#### `peer.notify_when_idle`

パラメーターなし。

結果: `OkResult`

### pkg

#### `pkg.install`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `name` | `string` |  | Optional package name; omitted operates on all eligible packages. |
| `reload` | `boolean` |  | When true and the package operation succeeds, run a full host reload. |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `log` | `string[]` | はい |  |
| `reload` | `{ added: string[], notices: string[], reloaded: string[], removed: string[], replaced: string[] }` |  |  |

#### `pkg.list`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `kind` | `"skills" \| "extensions" \| "prompts" \| "themes" \| "types"` |  | Optional content kind (`skills \| extensions \| prompts \| themes \| types`) for `dirs`; omitted returns package roots. |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `dirs` | `{ dir: string, name: string }[]` | はい |  |
| `packages` | `object[]` | はい |  |

#### `pkg.remove`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `name` | `string` |  | Optional package name; omitted operates on all eligible packages. |
| `reload` | `boolean` |  | When true and the package operation succeeds, run a full host reload. |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `log` | `string[]` | はい |  |
| `reload` | `{ added: string[], notices: string[], reloaded: string[], removed: string[], replaced: string[] }` |  |  |

#### `pkg.update`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `name` | `string` |  | Optional package name; omitted operates on all eligible packages. |
| `reload` | `boolean` |  | When true and the package operation succeeds, run a full host reload. |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `log` | `string[]` | はい |  |
| `reload` | `{ added: string[], notices: string[], reloaded: string[], removed: string[], replaced: string[] }` |  |  |

### prompt

#### `prompt`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string \| null` |  |  |
| `text` | `string` | はい |  |
| `attachments` | `Attachment[]` |  | (default `[]`) |
| `content` | `ContentPart[]` |  | Optional structured content parts (text, image, video, audio, file) alongside `attachments`. |
| `wait` | `boolean` |  | respond only when the run finished (result in `PromptResult.result`); otherwise respond immediately and follow progress through `event` notifications (default `false`) |
| `requestId` | `string \| null` |  | Idempotency key: a repeated `prompt` with the same `requestId` in the same session returns the original `turnId` instead of starting another turn; the same id with different content is an error (`REQUEST_ID_CONFLICT`). Non-empty and at most `PROMPT_REQUEST_ID_MAX_BYTES` (1024) UTF-8 bytes; an empty or longer id is rejected with `INVALID_PARAMS` before anything runs |
| `outputSchema` | `any` |  | Optional JSON Schema that the final assistant output must conform to (`-32602` if malformed or agent is busy; final answer is validated into `result.structured` or fails with `error_kind = "invalid_output"`). |

結果: `PromptResult`

#### `prompt.try`

Conditional whole-run idle admission. Never queues when the agent is busy.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `text` | `string` | はい |  |
| `sessionId` | `string` | はい |  |
| `expected_epoch` | `string \| null` |  |  |
| `attachments` | `Attachment[]` |  | (default `[]`) |
| `options` | `TryPromptOptions` |  | (default `{}`) |

結果: `TryPromptResult`

### providers

#### `providers.register`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `name` | `string` | はい |  |
| `defaultModel` | `string \| null` |  |  |
| `models` | `ProviderModelSpec[]` | はい |  |
| `replace` | `boolean` |  | (default `false`) |
| `scope` | `RegistrationScopeKind \| null` |  |  |
| `session_id` | `string \| null` |  |  |

結果: `ProviderRegistration`

#### `providers.unregister`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | `string` | はい |  |

結果: `ProviderUnregisterResult`

### query

#### `query.call`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `arguments` | `object` | はい |  |
| `operation` | `string` | はい |  |
| `provider` | `string` |  |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `cursor` | `string` |  |  |
| `provider` | `string` |  |  |

#### `query.providers`

パラメーターなし。

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `data` | `{ generation: string, name: string, operations: string[], priority: integer, source: { capability: "in-process" \| "opaque" } }[]` | はい |  |
| `next_cursor` | `string` |  |  |

### registrations

#### `registrations.release`

Release one registration this connection holds; answered once it is withdrawn.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `registration_id` | `string` | はい |  |

結果: `ReleaseResult`

### services

#### `services.call`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `service` | `string` | はい |  |
| `method` | `string` | はい |  |
| `arguments` | `any` |  | (default `{}`) |

結果: `any`

#### `services.list`

パラメーターなし。

結果: `Array_of_ServiceInfo`

#### `services.register`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `name` | `string` | はい |  |
| `methods` | `map&lt;string, MethodSpec&gt;` | はい |  |
| `replace` | `boolean` |  | (default `false`) |
| `scope` | `RegistrationScopeKind \| null` |  |  |
| `session_id` | `string \| null` |  |  |

結果: `Registration`

#### `services.unregister`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | `string` | はい |  |

結果: `UnregisterResult`

### session

#### `session.archive`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string` | はい |  |

結果: `object`

#### `session.delete`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string` | はい |  |

結果: `object`

#### `session.entries`

Optional `session_id` parameter for session-scoped queries/actions that otherwise take no arguments.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string \| null` |  |  |

結果: `SessionEntriesResult`

#### `session.fork`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string \| null` |  |  |
| `beforeEntry` | `string \| null` |  | fork the path before this entry id (default: copy the whole current path) |
| `subscribe` | `boolean \| null` |  | subscribe this RPC connection to the forked session's events (default: true; pass false to opt out) |

結果: `SessionInfo`

#### `session.label_item`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `item_id` | `string` |  |  |
| `label` | `string` | はい |  |
| `session_id` | `string` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `item_id` | `string` | はい |  |
| `label` | `string` |  |  |

#### `session.list`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `all` | `boolean` |  |  |
| `archived` | `boolean` |  |  |
| `cwd` | `string` |  |  |
| `limit` | `integer` |  |  |
| `loaded` | `boolean` |  |  |
| `parent_session_id` | `string` |  |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `data` | `mare.Session[]` | はい |  |
| `next_cursor` | `string` |  |  |

#### `session.messages`

Optional `session_id` parameter for session-scoped queries/actions that otherwise take no arguments.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string \| null` |  |  |

結果: `SessionMessagesResult`

#### `session.new`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `subscribe` | `boolean \| null` |  | subscribe this RPC connection to the created session's events (default: true; pass false to opt out) |

結果: `SessionInfo`

#### `session.read_event`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `eventId` | `string` | はい |  |
| `before` | `integer \| null` |  |  |
| `after` | `integer \| null` |  |  |
| `offset` | `integer \| null` |  |  |
| `maxBytes` | `integer \| null` |  |  |

結果: `HistoryEvent`

#### `session.record`

Session-owned custom record write. Sync acknowledges fsync, not merely file creation.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `kind` | `string` | はい |  |
| `data` | `RecordData` | はい |  |
| `sessionId` | `string` | はい |  |
| `expected_epoch` | `string \| null` |  |  |
| `sync` | `boolean` |  | (default `false`) |
| `persist` | `boolean` |  | (default `false`) |

結果: `SessionRecordResult`

#### `session.records`

Read custom records of `kind` for the expected session owner.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `kind` | `string` | はい |  |
| `sessionId` | `string` | はい |  |
| `expected_epoch` | `string \| null` |  |  |

結果: `Array_of_RecordData`

#### `session.resume`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session` | `string` | はい | session file path, or a session id (prefix) |
| `subscribe` | `boolean \| null` |  | subscribe this RPC connection to the resumed session's events (default: true; pass false to opt out) |

結果: `SessionInfo`

#### `session.rewind`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string \| null` |  |  |
| `beforeEntry` | `string \| null` |  |  |
| `text` | `string \| null` |  |  |
| `summarize` | `boolean` |  | (default `false`) |

結果: `SessionInfo`

#### `session.search_events`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `query` | `string` |  | (default `""`) |
| `titleQuery` | `string \| null` |  |  |
| `sortKey` | `HistorySortKey \| null` |  |  |
| `sortDirection` | `HistorySortDirection \| null` |  |  |
| `filters` | `HistoryFilters \| null` |  |  |
| `eventFilters` | `HistoryEventFilters \| null` |  |  |
| `sessionId` | `string \| null` |  |  |
| `cursor` | `string \| null` |  |  |
| `stepBound` | `boolean \| null` |  |  |

結果: `HistoryPage`

#### `session.search_sessions`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `query` | `string` |  | (default `""`) |
| `titleQuery` | `string \| null` |  |  |
| `sortKey` | `HistorySortKey \| null` |  |  |
| `sortDirection` | `HistorySortDirection \| null` |  |  |
| `filters` | `HistoryFilters \| null` |  |  |
| `eventFilters` | `HistoryEventFilters \| null` |  |  |
| `sessionId` | `string \| null` |  |  |
| `cursor` | `string \| null` |  |  |
| `stepBound` | `boolean \| null` |  |  |

結果: `HistoryPage`

#### `session.trace_event`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `sessionId` | `string \| null` |  |  |
| `eventId` | `string \| null` |  |  |
| `seq` | `integer \| null` |  |  |

結果: `HistoryEventTrace`

#### `session.trace_session`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `sessionId` | `string` | はい |  |

結果: `HistorySessionTrace`

#### `session.transition`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `spec` | `any` | はい |  |
| `expected` | `TransitionSource` | はい |  |
| `defer` | `boolean` |  | (default `false`) |

結果: `TransitionReceipt`

#### `session.unarchive`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string` | はい |  |

結果: `object`

#### `session.update`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `expected_revision` | `integer` |  |  |
| `name` | `string` | はい |  |
| `session_id` | `string` | はい |  |

結果: `mare.Session`

### `shutdown`

パラメーターなし。

結果: `OkResult`

### spill

#### `spill.list_backends`

パラメーターなし。

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `data` | `{ name: string, selected: boolean }[]` | はい |  |
| `next_cursor` | `string` |  |  |

#### `spill.read`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `cursor` | `integer` |  |  |
| `encoding` | `"text" \| "base64"` |  |  |
| `handle` | `string` | はい |  |
| `limit` | `integer` |  |  |
| `offset` | `integer` |  |  |
| `session_id` | `string` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `content` | `string` |  |  |
| `data_base64` | `string` |  |  |
| `more` | `boolean` | はい |  |
| `next_byte` | `integer` | はい |  |
| `size` | `integer` |  |  |

#### `spill.remove`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `handle` | `string` | はい |  |
| `session_id` | `string` | はい |  |

結果: `object`

#### `spill.save`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `backend` | `string` |  |  |
| `content` | `string` |  |  |
| `data_base64` | `string` |  |  |
| `session_id` | `string` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `handle` | `string` | はい |  |
| `size` | `integer` | はい |  |

### state

#### `state.compare_exchange`

Atomically replace durable namespace state at `expected_revision` (`ok`, `conflict` with the current snapshot, or `rejected`).
Strict JSON preserves null and empty containers; deletion requires `null` and retains a monotonic revision. Cancellation before publication prevents writes; after publication admission rollback is not guaranteed, and `unknown_state` requires reread/reconciliation.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `namespace` | `string` | はい |  |
| `expected_revision` | `integer ≥ 0` | はい |  |
| `value` | `any` | はい |  |
| `delete` | `boolean` |  | (default `false`) |

結果: `StateCompareExchangeResult`

#### `state.get`

Optional `session_id` parameter for session-scoped queries/actions that otherwise take no arguments.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string \| null` |  |  |

結果: `object`

#### `state.snapshot`

Read isolated durable application state (distinct from agent `state.get`).
Absent or deleted namespaces report `exists: false` and `null` value with tombstone revision retained.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `namespace` | `string` | はい |  |

結果: `StateSnapshotResult`

### status

#### `status.get`

パラメーターなし。

結果: `mare.Status`

### `steer`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string \| null` |  |  |
| `text` | `string` | はい |  |
| `attachments` | `Attachment[]` |  | (default `[]`) |
| `content` | `ContentPart[]` |  | Optional structured content parts (text, image, video, audio, file) alongside `attachments`. |

結果: `OkResult`

### subagent

#### `subagent.cancel`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `cancelled` | `boolean` | はい |  |

#### `subagent.get`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string` | はい |  |

結果: `mare.SubagentInfo`

#### `subagent.list`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `cursor` | `string` |  |  |
| `limit` | `integer` |  |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `data` | `mare.SubagentInfo[]` | はい |  |
| `next_cursor` | `string` |  |  |

#### `subagent.spawn`

| フィールド | 型 | 必須 | 説明 |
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
| `prompt` | `string` | はい |  |
| `run_id` | `string` |  |  |
| `sections` | `object[]` |  |  |
| `seq` | `integer` |  |  |
| `system` | `string` |  |  |
| `task` | `string` |  |  |
| `tools` | `string[]` |  |  |

結果: `mare.SubagentInfo`

#### `subagent.steer`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string` | はい |  |
| `text` | `string` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `delivered` | `boolean` | はい |  |

#### `subagent.wait`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string` | はい |  |
| `timeout_ms` | `integer` |  |  |

結果: `mare.SubagentWaitResult`

### terminal

#### `terminal.close`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `grace_ms` | `integer` |  | Optional SIGTERM grace period in milliseconds (0..30000, default 3000). |
| `terminal_id` | `string` | はい | Owned terminal identifier returned by `terminal.open`. |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `exit_code` | `integer` |  |  |
| `exit_signal` | `integer` |  |  |
| `stop_unconfirmed` | `boolean` | はい |  |
| `stopped` | `boolean` | はい |  |
| `terminal_id` | `string` | はい |  |

#### `terminal.list`

パラメーターなし。

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `data` | `mare.TerminalSessionSnapshot[]` | はい |  |
| `next_cursor` | `string` |  |  |

#### `terminal.open`

| フィールド | 型 | 必須 | 説明 |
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

結果: `mare.TerminalSessionSnapshot`

#### `terminal.read`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `count` | `integer` |  |  |
| `cursor` | `integer` |  |  |
| `max_bytes` | `integer` |  | Maximum output bytes to return (1..4194304, default 262144). Applies to both incremental `cursor` slicing (UTF-8 safe, floor one char) and VT page mode as well as `screen`; sets `truncated` true when capped. |
| `offset` | `integer` |  |  |
| `screen` | `boolean` |  |  |
| `terminal_id` | `string` | はい | Owned terminal identifier returned by `terminal.open`. |
| `wait_ms` | `integer` |  | Optional bounded wait in milliseconds (0..60000). |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `alternate_screen` | `boolean` |  |  |
| `cols` | `integer` | はい |  |
| `command_exit_code` | `integer` |  |  |
| `cursor` | `integer` | はい |  |
| `exit_code` | `integer` |  |  |
| `exit_signal` | `integer` |  |  |
| `line_begin` | `integer` | はい |  |
| `line_end` | `integer` | はい |  |
| `name` | `string` |  |  |
| `next_cursor` | `integer` | はい |  |
| `pid` | `integer` |  |  |
| `prompt_generation` | `integer` |  |  |
| `rows` | `integer` | はい |  |
| `screen` | `string` |  |  |
| `status` | `"running" \| "exited"` | はい |  |
| `terminal_id` | `string` | はい |  |
| `text` | `string` | はい |  |
| `total_lines` | `integer` | はい |  |
| `truncated` | `boolean` | はい |  |
| `view_truncated` | `boolean` |  |  |

#### `terminal.resize`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `cols` | `integer` | はい | Terminal columns (1..500, default 80). |
| `rows` | `integer` | はい | Terminal rows (1..200, default 24). |
| `terminal_id` | `string` | はい | Owned terminal identifier returned by `terminal.open`. |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `cols` | `integer` | はい |  |
| `ok` | `boolean` | はい |  |
| `rows` | `integer` | はい |  |
| `terminal_id` | `string` | はい |  |

#### `terminal.send`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `max_bytes` | `integer` |  | Maximum output bytes to return (1..4194304, default 262144). Output is truncated at a UTF-8 boundary (always returning at least one character if non-empty) and sets `truncated` true; when `screen` is true, rendered screen is head-trimmed to fit and sets `view_truncated`. |
| `screen` | `boolean` |  |  |
| `submit` | `boolean` |  |  |
| `terminal_id` | `string` | はい | Owned terminal identifier returned by `terminal.open`. |
| `text` | `string` |  |  |
| `wait_ms` | `integer` |  | Optional bounded wait in milliseconds (0..60000). |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `alternate_screen` | `boolean` |  |  |
| `cols` | `integer` | はい |  |
| `command_exit_code` | `integer` |  |  |
| `cursor` | `integer` | はい |  |
| `exit_code` | `integer` |  |  |
| `exit_signal` | `integer` |  |  |
| `name` | `string` |  |  |
| `next_cursor` | `integer` | はい |  |
| `output` | `string` | はい |  |
| `pid` | `integer` |  |  |
| `prompt_generation` | `integer` |  |  |
| `rows` | `integer` | はい |  |
| `screen` | `string` |  |  |
| `status` | `"running" \| "exited"` | はい |  |
| `terminal_id` | `string` | はい |  |
| `timed_out` | `boolean` | はい |  |
| `truncated` | `boolean` | はい |  |
| `view_truncated` | `boolean` |  |  |

#### `terminal.signal`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `signal` | `"SIGINT" \| "SIGTERM" \| "SIGKILL" \| "SIGTSTP" \| "SIGHUP"` | はい |  |
| `terminal_id` | `string` | はい | Owned terminal identifier returned by `terminal.open`. |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `delivered` | `boolean` | はい |  |
| `signal` | `"SIGINT" \| "SIGTERM" \| "SIGKILL" \| "SIGTSTP" \| "SIGHUP"` | はい |  |
| `target_pgid` | `integer` | はい |  |
| `terminal_id` | `string` | はい |  |

### theme

#### `theme.cancel_preview`

パラメーターなし。

結果: `mare.ThemeSnapshot`

#### `theme.get`

パラメーターなし。

結果: `mare.ThemeSnapshot`

#### `theme.list`

パラメーターなし。

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `data` | `{ label: string, name: string, origin: string, variants: "dark" \| "light"[] }[]` | はい |  |
| `next_cursor` | `string` |  |  |

#### `theme.override`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | `string` | はい |  |
| `styles` | `map&lt;string, object&gt;` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `registration_id` | `string` | はい |  |

#### `theme.preview`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `name` | `string` | はい |  |

結果: `mare.ThemeSnapshot`

#### `theme.register`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `definition` | `object` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `registration_id` | `string` | はい |  |

#### `theme.select`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `name` | `string` | はい |  |
| `save` | `boolean` |  |  |

結果: `mare.ThemeSnapshot`

### tools

#### `tools.register`

Atomically register a batch of host tools alongside built-ins (removed on disconnect).

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `tools` | `ToolSpec[]` | はい |  |
| `scope` | `RegistrationScopeKind \| null` |  |  |
| `session_id` | `string \| null` |  |  |

結果: `ToolsRegisterResult`

#### `tools.unregister`

`tools.unregister` (host → mare)

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `ids` | `string[]` | はい |  |

結果: `ToolsUnregisterResult`

### ui

#### `ui.list_markdown_presenters`

パラメーターなし。

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `data` | `{ language: string, preview: boolean, requires_artifact_images: boolean, timeout_ms: integer }[]` | はい |  |
| `next_cursor` | `string` |  |  |

#### `ui.markdown_cancel`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | `string` | はい |  |
| `session_id` | `string` | はい |  |

結果: `object`

#### `ui.markdown_document`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `base_node` | `mare.Node` |  |  |
| `id` | `string` | はい |  |
| `replay` | `boolean` |  |  |
| `source` | `string` | はい |  |
| `viewport` | `{ height?: integer, supports_artifact_images?: boolean, supports_images?: boolean, width?: integer }` |  |  |
| `session_id` | `string` | はい |  |

結果: `mare.MarkdownSnapshot`

#### `ui.markdown_forget`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | `string` | はい |  |
| `session_id` | `string` | はい |  |

結果: `object`

#### `ui.markdown_snapshot`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | `string` | はい |  |
| `session_id` | `string` | はい |  |

結果: `mare.MarkdownSnapshot`

#### `ui.select.highlight`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string \| null` |  |  |
| `selectId` | `string` | はい |  |
| `index` | `integer ≥ 0` | はい | 0-based item index |
| `tab` | `integer ≥ 0` |  | 0-based tab index (default `0`) |

結果: `UiSelectHighlightResult`

#### `ui.transform_markdown`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `available_width` | `integer` |  |  |
| `is_streaming` | `boolean` |  |  |
| `message_id` | `string` |  |  |
| `message_type` | `"user" \| "assistant" \| "assistant-thinking" \| "custom" \| "summary" \| "changelog"` |  |  |
| `text` | `string` | はい |  |
| `timestamp` | `integer` |  |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `text` | `string` | はい |  |

### usage

#### `usage.get`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `context_tokens` | `integer` | はい |  |
| `rate_limits` | `map&lt;string, { at: number, credits?: string, limit_name?: string, primary?: object, reached?: string, secondary?: object }&gt;` | はい |  |
| `totals` | `object` | はい |  |

### web

#### `web.fetch`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `timeout_ms` | `integer` |  |  |
| `url` | `string` | はい |  |

結果: `mare.WebFetchResult`

#### `web.list_providers`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `kind` | `"search" \| "fetch"` | はい |  |

結果:

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `data` | `{ available: boolean, id: string, selected: boolean, unconfined: boolean }[]` | はい |  |
| `next_cursor` | `string` |  |  |
| `reason` | `string` |  |  |

#### `web.register`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `kind` | `WebKind` | はい |  |
| `id` | `string` | はい |  |
| `scope` | `RegistrationScopeKind \| null` |  |  |
| `session_id` | `string \| null` |  |  |

結果: `OkResult`

#### `web.search`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `queries` | `string[]` | はい |  |
| `timeout_ms` | `integer` |  |  |

結果: `mare.WebSearchResult`

#### `web.unregister`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `kind` | `WebKind` | はい |  |
| `id` | `string` | はい |  |
| `scope` | `RegistrationScopeKind \| null` |  |  |
| `session_id` | `string \| null` |  |  |

結果: `OkResult`

### workspace

#### `workspace.get`

`workspace.get` params (`SPEC §5.8.1`).

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `cwd` | `string` | はい |  |

結果: `WorkspaceGetResult`

#### `workspace.set_trust`

`workspace.set_trust` params (`SPEC §5.8.1`).

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `cwd` | `string` | はい |  |
| `trusted` | `boolean` | はい |  |
| `save` | `boolean \| null` |  |  |

結果: `object`

## 通知（mare → クライアント）

### `$/cancelRequest`

Cancels an outstanding mare-to-host request. Late replies to this ID are ignored.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | `RequestId` | はい |  |

### `dropped`

Drop count for unretained `lossy` or refused events omitted from external stream consumers.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `count` | `integer ≥ 0` | はい |  |

### `event`

Envelope of an `event` notification (`SPEC §5.8.3`): unified across RPC and headless streams.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `type` | `string` | はい | kernel event name, e.g. `agent/start`, `agent/stream`, `agent/tool-end`, `agent/end` |
| `session_id` | `string \| null` |  | session the event belongs to |
| `session_epoch` | `string \| null` |  | opaque in-memory epoch identifier that rotates on every session create, load, or switch |
| `seq` | `integer ≥ 0` |  | per-session, per-epoch sequence number (1-based, contiguous) (default `0`) |
| `turn_id` | `string \| null` |  | run (prompt) the event belongs to — matches `PromptResult.turnId` |
| `ignorable` | `boolean \| null` |  | whether a client that does not recognize this event type may skip it |
| `data` | `any` |  |  |

### `fs/changed`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `watchId` | `string` | はい |  |
| `changedPaths` | `string[]` | はい |  |
| `truncated` | `boolean` |  |  |

### `lagged`

Sequence range omitted when an ordinary consumer cursor fell behind the bounded event log.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `from_seq` | `integer ≥ 0` | はい |  |
| `to_seq` | `integer ≥ 0` | はい |  |

### `peer.idle`

`peer.idle` notification (mare → peer).

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `subscriptionId` | `string \| null` |  |  |
| `pid` | `integer ≥ 0` | はい |  |
| `name` | `string \| null` |  |  |
| `state` | `string` | はい | "idle" \| "exited" |

### `peer.message_status`

`peer.message_status` notification (mare → peer): the receiving user's decision on a held
message.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | `string` | はい |  |
| `status` | `string` | はい | "delivered" \| "rejected" |
| `reason` | `string \| null` |  |  |

### `snapshot`

`snapshot` notification (mare → host): emitted immediately after an `events.subscribe` reply
with `mode = "baseline"`, and immediately after `lagged` when a live cursor is evicted (`SPEC §5.8.3`).

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `session_id` | `string \| null` |  |  |
| `session_epoch` | `string` | はい |  |
| `seq` | `integer ≥ 0` | はい | Ring tail sequence number `S` at the moment of the non-yielding cut; following events start at `S + 1`. |
| `baseline_id` | `string` | はい | Opaque handle for paging `parts` via `baseline.read`. |
| `retained` | `object` |  | Retained state (`events`, `status`, `queue`, `active_turn`, `active_items` skeletons, pending approvals/interactions). (default `{}`) |
| `parts` | `string[]` |  | Baseline parts available to page via `baseline.read` (e.g. `["entries", "active_items"]`). (default `[]`) |

### `stream.failed`

`event` notification params — exactly one `mare -p --json` line.
An event stream is incomplete and this connection will close.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `error` | `string` | はい |  |

### `ui.editor_config`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `prompt` | `string \| null` |  |  |
| `placeholder` | `string \| null` |  |  |
| `busyPlaceholder` | `string \| null` |  |  |
| `border` | `string \| null` |  |  |

### `ui.editor_hint`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `text` | `string` | はい |  |

### `ui.markdown_changed`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | `string` | はい |  |
| `source` | `string` | はい |  |
| `revision` | `integer ≥ 0` | はい |  |
| `generation` | `integer ≥ 0` | はい |  |
| `sessionId` | `string \| null` |  |  |
| `session_epoch` | `string \| null` |  |  |
| `pending` | `integer ≥ 0` | はい |  |
| `enhanced` | `boolean` | はい |  |
| `supportsArtifactImages` | `boolean` | はい |  |
| `diagnostic` | `string \| null` |  |  |
| `node` | `any` | はい | Existing Node description. Image bytes become bounded canonical base64 `data`; no paths, callbacks, tokens, or userdata. Deserialize via mare.ui.node_from_wire in a Lua frontend. |
| `expandedNode` | `any` | はい | Same Markdown document with each enhanced fence followed by its complete source. |

### `ui.notify`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `text` | `string` | はい |  |
| `level` | `string \| null` |  | info \| success \| warning \| error |

### `ui.select.close`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `selectId` | `string` | はい |  |

### `ui.select.update`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `selectId` | `string` | はい |  |
| `items` | `UiSelectItem[]` |  |  |
| `tabs` | `UiSelectTab[]` |  |  |

### `ui.set_editor`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `text` | `string` | はい |  |
| `keepDraft` | `boolean` |  | (default `false`) |
| `prepend` | `boolean` |  | (default `false`) |

### `ui.status`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | `string` | はい |  |
| `align` | `string` | はい |  |
| `order` | `integer` |  | (default `0`) |
| `keep` | `boolean` |  | (default `false`) |
| `text` | `string \| null` |  |  |

### `ui.widget`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | `string` | はい |  |
| `slot` | `string` | はい |  |
| `order` | `integer` |  | (default `0`) |
| `text` | `string \| null` |  |  |

## 通知（クライアント → mare）

### `callback.update`

`callback.update`: client → server notification streaming a partial update for an in-flight
`callback.call` request identified by `id` (A7-1a, SPEC §5.8.1).

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | `RequestId` | はい |  |
| `partial` | `any` | はい |  |

### `provider.stream_delta`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `streamId` | `string` | はい |  |
| `event` | `any` | はい |  |

### `tool.update`

`tool.update` notification (host → mare): incremental progress for an in-flight `tool.call`.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `callId` | `string` | はい | Active `tool.call` identifier from [`ToolCallParams::call_id`]. |
| `partial` | `ToolUpdatePartial` | はい | Incremental update payload matching `tctx.update(partial)` / `agent/tool-update` (for example `{"output": "..."}`). |

## コールバック（mare → クライアントへのリクエスト）

### `approval.request`

`approval.request` (mare → host): a tool call or a network host needs approval.
No answer (timeout, disconnect, error, invalid result) counts as `deny`.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `kind` | `string` | はい | "tool" or "network" |
| `approvalId` | `string \| null` |  | unique approval lifecycle id (pairs with `approval/requested` and `approval/resolved`) |
| `callId` | `string \| null` |  | tool call id (kind = tool) |
| `tool` | `string \| null` |  | tool name (kind = tool) |
| `arguments` | `any` |  | the call's arguments (kind = tool) |
| `command` | `string \| null` |  | shell command, when the tool runs one |
| `diff` | `string \| null` |  | proposed change (patch / edit), when the tool writes files |
| `host` | `string \| null` |  | host:port (kind = network) |
| `cwd` | `string` | はい |  |
| `reason` | `string \| null` |  | why approval is needed (from the policy vote) |
| `sideEffect` | `string \| null` |  | "read" \| "write" \| "external" |
| `unconfined` | `boolean` |  | runs outside the local sandbox (MCP / RPC-host tools) (default `false`) |
| `proposedAmendment` | `any` |  | a rule the policy proposes for `allowAmend` (opaque to core) |
| `requestedPermissions` | `PermissionProfile \| null` |  | Explicit permission increment requested by this tool call (read/write paths, network hosts). |
| `scope` | `PermissionGrantScope \| null` |  | Requested maximum lifetime, when this is a structured permission request. |

結果: `ApprovalRequestResult`

### `callback.call`

`callback.call`: server → client request invoking one contract callback on a registration the
client holds (D11, SPEC §5.8.1 "回调"). Arguments match the callback's params schema; result is
checked against its result schema.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `registration_id` | `string` | はい |  |
| `callback` | `string` | はい |  |
| `session_id` | `string \| null` |  |  |
| `turn_id` | `string \| null` |  |  |
| `call_id` | `string \| null` |  |  |
| `arguments` | `any` | はい |  |

結果: `any`

### `entry.render`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `kind` | `string` | はい |  |
| `entry` | `any` | はい |  |
| `expanded` | `boolean` | はい |  |

結果: `RenderCallbackResult`

### `markdown.transform_call`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | `string` | はい |  |
| `text` | `string` | はい |  |
| `messageType` | `MarkdownMessageType \| null` |  |  |
| `isStreaming` | `boolean \| null` |  |  |
| `availableWidth` | `integer \| null` |  |  |
| `messageId` | `string \| null` |  |  |
| `timestamp` | `integer \| null` |  |  |

結果: `MarkdownTransformResult`

### `mcp.elicitation`

`mcp.elicitation` (mare → host): an MCP server requested user input or URL confirmation.

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `server` | `string` | はい |  |
| `requestId` | `any` |  |  |
| `mode` | `string \| null` |  |  |
| `message` | `string` |  | (default `""`) |
| `requestedSchema` | `any` |  |  |
| `url` | `string \| null` |  |  |
| `elicitationId` | `string \| null` |  |  |
| `_meta` | `any` |  |  |

結果: `McpElicitationResult`

### `provider.stream`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `registrationId` | `string` | はい |  |
| `provider` | `string` | はい |  |
| `streamId` | `string` | はい |  |
| `request` | `any` | はい |  |

結果: `object`

### `service.call`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `registration_id` | `string` | はい |  |
| `service` | `string` | はい |  |
| `method` | `string` | はい |  |
| `arguments` | `any` | はい |  |
| `caller_id` | `string \| null` |  | Server-derived correlation only; not a permission grant or a client-supplied id. |
| `session_id` | `string \| null` |  | The session a session-scoped call is bound to. |

結果: `any`

### `tool.call`

`tool.call` (mare → host)

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `name` | `string` | はい |  |
| `callId` | `string` | はい |  |
| `arguments` | `any` |  |  |
| `idempotencyKey` | `string \| null` |  |  |
| `cwd` | `string \| null` |  |  |

結果: `ToolCallResult`

### `ui.confirm`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `prompt` | `string` | はい |  |
| `default` | `boolean \| null` |  |  |

結果: `UiConfirmResult`

### `ui.editor`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `title` | `string` |  | (default `""`) |
| `prefill` | `string` |  | (default `""`) |

結果: `UiEditorResult`

### `ui.input`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `title` | `string` |  | (default `""`) |
| `placeholder` | `string` |  | (default `""`) |
| `default` | `string \| null` |  |  |
| `secret` | `boolean` |  | (default `false`) |

結果: `UiInputResult`

### `ui.questions`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `title` | `string \| null` |  |  |
| `questions` | `UiQuestionItem[]` | はい |  |

結果: `UiQuestionsResult`

### `ui.select`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `selectId` | `string \| null` |  |  |
| `title` | `string` |  | (default `""`) |
| `titleRight` | `string \| null` |  |  |
| `body` | `string[]` |  | Explanatory lines shown above the options. |
| `items` | `UiSelectItem[]` | はい |  |
| `selected` | `integer ≥ 0` |  | 0-based preselected index (default `0`) |
| `filter` | `string \| null` |  |  |
| `tabs` | `UiSelectTab[]` |  |  |
| `tab` | `integer ≥ 0` |  | 0-based initial tab index (default `0`) |
| `kind` | `string \| null` |  | "list" \| "confirm" |
| `keys` | `UiSelectKey[]` |  |  |
| `vim` | `boolean \| null` |  |  |
| `hasHighlight` | `boolean \| null` |  |  |

結果: `UiSelectResult`

### `web.call`

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `kind` | `WebKind` | はい |  |
| `id` | `string` | はい |  |
| `request` | `any` | はい |  |

結果: `WebCallbackResult`

## エラーコード

エラーの `data.code` は何が失敗したかを、`data.data` は追加データを表します。サービス独自のコードは `<サービス>.<名前>` で、サービスの契約が宣言します（`services.list` に表示）。それ以外はすべて `internal` です。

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
