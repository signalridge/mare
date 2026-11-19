# イベントリファレンス

`protocol_events!`（`crates/mare-protocol/src/event_registry.rs`）で宣言されたすべての組み込み公開イベントと、`mare rpc schema` 由来のペイロードスキーマです。使い方は [JSON イベントストリーム](../integrate/json-stream.md) と [サービスとイベント](../extend/services-and-events.md) を参照してください。

> このページは `scripts/gen_docs.py` がコードから生成します。手で編集しないでください。説明文はコード由来のため英語のままです。

プロトコルバージョン: **2.3**

## turn

### `turn/started`

Agent turn started.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `turn_id` | `string` | はい |  |
| `trigger` | `string` | はい |  |
| `input_item_ids` | `string[] \| null` |  |  |
| `text` | `string \| null` |  |  |
| `source` | `string \| null` |  |  |

**例**

```json
{
  "turn_id": "t-1",
  "trigger": "prompt"
}
```

### `turn/completed`

Agent turn completed after run-end durability confirmation.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `turn_id` | `string` | はい |  |
| `status` | `TurnStatus` | はい |  |
| `termination_reason` | `AgentTerminationReason \| null` |  |  |
| `text` | `string \| null` |  |  |
| `structured` | `any` |  |  |
| `usage` | `object \| null` |  |  |
| `error` | `string \| null` |  |  |
| `error_kind` | `string \| null` |  |  |
| `not_sent` | `boolean \| null` |  |  |

**例**

```json
{
  "turn_id": "t-1",
  "status": "completed",
  "usage": {}
}
```

## step

### `step/started`

Model step started within a turn.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `turn_id` | `string` | はい |  |
| `step_id` | `string` | はい |  |
| `turn` | `integer \| null` |  |  |
| `model` | `any` |  |  |
| `attempt` | `integer \| null` |  |  |

**例**

```json
{
  "turn_id": "t-1",
  "step_id": "s-1",
  "turn": 1,
  "attempt": 0
}
```

### `step/completed`

Model step finished (completed, failed, or retrying).

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `turn_id` | `string` | はい |  |
| `step_id` | `string` | はい |  |
| `status` | `StepStatus` | はい |  |
| `stop_reason` | `string \| null` |  |  |
| `usage` | `any` |  |  |
| `error` | `string \| null` |  |  |
| `kind` | `string \| null` |  |  |
| `will_retry` | `boolean \| null` |  |  |
| `attempt` | `integer \| null` |  |  |
| `delay_ms` | `number \| null` |  |  |
| `reset` | `boolean \| null` |  |  |

**例**

```json
{
  "turn_id": "t-1",
  "step_id": "s-1",
  "status": "completed",
  "will_retry": false
}
```

## item

### `item/started`

Semantic item (message, tool call, custom record, or compaction) started.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `turn_id` | `string \| null` |  |  |
| `item_id` | `string` | はい |  |
| `step_id` | `string \| null` |  |  |
| `item` | `Item` | はい |  |

**例**

```json
{
  "turn_id": "t-1",
  "item_id": "it-1",
  "item": {
    "type": "assistant_message",
    "id": "it-1"
  }
}
```

### `item/delta`

Append-only incremental delta for an in-flight item.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | はい | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `turn_id` | `string` | はい |  |
| `item_id` | `string` | はい |  |
| `kind` | `ItemDeltaKind` | はい |  |
| `delta` | `string` | はい |  |
| `offset` | `integer ≥ 0` | はい |  |
| `call_id` | `string \| null` |  |  |
| `partial` | `any` |  |  |
| `event` | `any` |  |  |

**例**

```json
{
  "turn_id": "t-1",
  "item_id": "it-1",
  "kind": "text",
  "delta": "hi",
  "offset": 0
}
```

### `item/completed`

Authoritative completed item (or item_omitted when oversized).

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `turn_id` | `string \| null` |  |  |
| `item_id` | `string` | はい |  |
| `status` | `ItemStatus` | はい |  |
| `item` | `Item \| null` |  |  |
| `item_omitted` | `boolean \| null` |  |  |

**例**

```json
{
  "turn_id": "t-1",
  "item_id": "c-1",
  "status": "completed",
  "item": {
    "type": "tool_call",
    "id": "c-1",
    "call_id": "c-1",
    "name": "read",
    "status": "completed",
    "call": {
      "id": "c-1",
      "name": "read"
    },
    "message": {
      "role": "tool_result",
      "tool_call_id": "c-1",
      "tool_name": "read",
      "content": [],
      "is_error": false
    },
    "result_status": "success",
    "execution_status": "unknown"
  }
}
```

## queue

### `queue/changed`

Agent steer/follow-up queue snapshot changed.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `lossy` | いいえ | はい | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `items` | `QueueItem[]` | はい |  |
| `steer` | `any[] \| null` |  |  |
| `follow` | `any[] \| null` |  |  |
| `action` | `string \| null` |  |  |

**例**

```json
{
  "items": [
    {
      "id": "q-1",
      "lane": "steer",
      "text": "stop"
    }
  ],
  "steer": [],
  "follow": []
}
```

## notice

### `notice`

Informational or warning notice from the agent or host.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `lossy` | はい | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `level` | `string` | はい |  |
| `text` | `string` | はい |  |
| `message` | `string \| null` |  |  |

**例**

```json
{
  "level": "info",
  "text": "ok"
}
```

## subagent

### `subagent/started`

Subagent run started.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | `integer ≥ 0` | はい |  |
| `agent_id` | `string \| null` |  |  |
| `name` | `string \| null` |  |  |
| `label` | `string \| null` |  |  |
| `run_id` | `string \| null` |  |  |
| `seq` | `integer \| null` |  |  |
| `task` | `string \| null` |  |  |
| `parent_session_id` | `string \| null` |  |  |
| `parent_session` | `string \| null` |  |  |
| `parent_generation` | `string \| null` |  |  |
| `child_session_id` | `string \| null` |  |  |

**例**

```json
{
  "id": 1,
  "child_session_id": "child-1",
  "parent_session_id": "parent-1"
}
```

### `subagent/completed`

Subagent run completed.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | `integer ≥ 0` | はい |  |
| `agent_id` | `string \| null` |  |  |
| `name` | `string \| null` |  |  |
| `label` | `string \| null` |  |  |
| `status` | `string` | はい |  |
| `run_id` | `string \| null` |  |  |
| `seq` | `integer \| null` |  |  |
| `parent_session_id` | `string \| null` |  |  |
| `parent_session` | `string \| null` |  |  |
| `parent_generation` | `string \| null` |  |  |
| `child_session_id` | `string \| null` |  |  |
| `text` | `string \| null` |  |  |
| `error` | `string \| null` |  |  |
| `usage` | `any` |  |  |

**例**

```json
{
  "id": 1,
  "status": "completed",
  "child_session_id": "child-1",
  "parent_session_id": "parent-1"
}
```

## approval

### `approval/requested`

Approval prompt opened or requested for an action.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `approval_id` | `string` | はい |  |
| `category` | `string` | はい |  |
| `call_id` | `string \| null` |  |  |
| `snapshot` | `any` |  |  |
| `child_approval_id` | `integer \| null` |  |  |

**例**

```json
{
  "approval_id": "ap-1",
  "category": "tool",
  "call_id": "c-1",
  "snapshot": "snap-1"
}
```

### `approval/resolved`

Approval prompt resolved with its decision outcome.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `approval_id` | `string` | はい |  |
| `category` | `string` | はい |  |
| `call_id` | `string \| null` |  |  |
| `result` | `ApprovalResult` | はい |  |

**例**

```json
{
  "approval_id": "ap-1",
  "category": "tool",
  "call_id": "c-1",
  "result": {
    "call": {
      "id": "c-1",
      "name": "write"
    },
    "decision": "allow",
    "source": "user"
  }
}
```

### `approval/changed`

Approval policy or revision changed.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `lossy` | いいえ | はい | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `policy` | `any` | はい |  |
| `revision` | `integer ≥ 0` | はい |  |

**例**

```json
{
  "policy": "ask",
  "revision": 1
}
```

### `approval/review-result`

Automated approval reviewer outcome.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `category` | `string` | はい |  |
| `result` | `ApprovalResult` | はい |  |

**例**

```json
{
  "category": "exec",
  "result": {
    "call": {
      "id": "c-1",
      "name": "exec"
    },
    "decision": "allow",
    "source": "reviewer"
  }
}
```

## compact

### `compact/stage`

Best-effort compaction pipeline stage diagnostic.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `lossy` | はい | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `stage` | `string` | はい |  |
| `phase` | `string` | はい |  |
| `tokens` | `number \| null` |  |  |
| `changed` | `boolean \| null` |  |  |
| `tokens_before` | `number \| null` |  |  |
| `tokens_after` | `number \| null` |  |  |
| `reason` | `string \| null` |  |  |

**例**

```json
{
  "stage": "prune",
  "phase": "before",
  "tokens": 100.0
}
```

## jobs

### `jobs/changed`

Background job state changed.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `lossy` | いいえ | はい | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `job` | `object` | はい |  |

**例**

```json
{
  "job": {
    "id": "j-1",
    "status": "running"
  }
}
```

## status

### `status/changed`

Unified agent status changed.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `lossy` | いいえ | はい | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `state` | `string` | はい |  |
| `message` | `string` | はい |  |
| `session` | `object` | はい |  |
| `seq` | `integer ≥ 0` | はい |  |

**例**

```json
{
  "state": "idle",
  "message": "ready",
  "session": {},
  "seq": 1
}
```

## permission

### `permission/changed`

Active permission preset or policy state changed.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `lossy` | いいえ | はい | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `preset` | `string \| null` |  |  |
| `label` | `string \| null` |  |  |
| `partial` | `boolean \| null` |  |  |

**例**

```json
{
  "preset": "default",
  "label": "DEFAULT"
}
```

## session

### `session/changed`

Active session created, resumed, or forked.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | はい | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | `string` | はい |  |
| `path` | `string \| null` |  |  |
| `reason` | `string` | はい |  |

**例**

```json
{
  "id": "s-1",
  "path": null,
  "reason": "start"
}
```

## model

### `model/changed`

Active model selection changed.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `lossy` | いいえ | はい | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `provider` | `string` | はい |  |
| `id` | `string` | はい |  |
| `ref` | `string` | はい |  |

**例**

```json
{
  "ref": "openai/gpt-5",
  "provider": "openai",
  "id": "gpt-5"
}
```

## usage

### `usage/changed`

Session token usage and cost totals changed.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `lossy` | いいえ | はい | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `input` | `number` | はい |  |
| `output` | `number` | はい |  |
| `cache_read` | `number` | はい |  |
| `cache_write` | `number` | はい |  |
| `cache_write_1h` | `number \| null` |  |  |
| `cost` | `number` | はい |  |
| `cost_unknown` | `boolean \| null` |  |  |
| `requests` | `number` | はい |  |
| `subscription_requests` | `number` | はい |  |
| `side_requests` | `number` | はい |  |
| `last_context` | `number` | はい |  |
| `last_cache_read` | `number` | はい |  |

**例**

```json
{
  "input": 1.0,
  "output": 2.0,
  "cache_read": 0.0,
  "cache_write": 0.0,
  "cost": 0.01,
  "requests": 1.0,
  "subscription_requests": 0.0,
  "side_requests": 0.0,
  "last_context": 10.0,
  "last_cache_read": 0.0
}
```

## web

### `web/providers-changed`

Registered web search or fetch providers changed.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `lossy` | いいえ | はい | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `kind` | `string` | はい |  |

**例**

```json
{
  "kind": "added"
}
```

## interaction

### `interaction/requested`

Interactive prompt opened and waiting for a responder.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `interaction_id` | `string` | はい |  |
| `kind` | `InteractionKind` | はい |  |
| `title` | `string \| null` |  |  |
| `session_id` | `string \| null` |  |  |

**例**

```json
{
  "interaction_id": "int-1",
  "kind": "select",
  "title": "Pick"
}
```

### `interaction/resolved`

Interactive prompt finished with answered, cancelled, or unavailable.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `interaction_id` | `string` | はい |  |
| `kind` | `InteractionKind` | はい |  |
| `outcome` | `InteractionOutcome` | はい |  |
| `title` | `string \| null` |  |  |
| `session_id` | `string \| null` |  |  |

**例**

```json
{
  "interaction_id": "int-1",
  "kind": "select",
  "outcome": "answered"
}
```

## ui

### `ui/print`

Ephemeral UI print output outside the durable session log.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `lossy` | はい | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `text` | `string` | はい |  |
| `lines` | `string[] \| null` |  |  |

**例**

```json
{
  "text": "hello",
  "lines": [
    "hello"
  ]
}
```

### `ui/card`

UI card emitted via ui.card (persistent cards are also written to session records).

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | `string \| null` |  |  |
| `block_id` | `integer \| null` |  |  |
| `title` | `string` | はい |  |
| `markdown` | `string` | はい |  |
| `kind` | `string` | はい |  |
| `persistent` | `boolean` | はい |  |
| `after_entry_id` | `string \| null` |  |  |
| `meta` | `any` |  |  |

**例**

```json
{
  "title": "Note",
  "markdown": "**hi**",
  "kind": "info",
  "persistent": false
}
```
