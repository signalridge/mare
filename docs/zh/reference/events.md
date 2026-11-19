# 事件参考

`protocol_events!`（`crates/mare-protocol/src/event_registry.rs`）中声明的全部内置公开事件，载荷 schema 来自 `mare rpc schema`。用法见 [JSON 事件流](../integrate/json-stream.md) 与 [服务与事件](../extend/services-and-events.md)。

> 本页由 `scripts/gen_docs.py` 从代码生成，请勿手工修改。说明文字来自代码，保持英文。

协议版本: **2.3**

## turn

### `turn/started`

Agent turn started.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `turn_id` | `string` | 是 |  |
| `trigger` | `string` | 是 |  |
| `input_item_ids` | `string[] \| null` |  |  |
| `text` | `string \| null` |  |  |
| `source` | `string \| null` |  |  |

**示例**

```json
{
  "turn_id": "t-1",
  "trigger": "prompt"
}
```

### `turn/completed`

Agent turn completed after run-end durability confirmation.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `turn_id` | `string` | 是 |  |
| `status` | `TurnStatus` | 是 |  |
| `termination_reason` | `AgentTerminationReason \| null` |  |  |
| `text` | `string \| null` |  |  |
| `structured` | `any` |  |  |
| `usage` | `object \| null` |  |  |
| `error` | `string \| null` |  |  |
| `error_kind` | `string \| null` |  |  |
| `not_sent` | `boolean \| null` |  |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `turn_id` | `string` | 是 |  |
| `step_id` | `string` | 是 |  |
| `turn` | `integer \| null` |  |  |
| `model` | `any` |  |  |
| `attempt` | `integer \| null` |  |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `turn_id` | `string` | 是 |  |
| `step_id` | `string` | 是 |  |
| `status` | `StepStatus` | 是 |  |
| `stop_reason` | `string \| null` |  |  |
| `usage` | `any` |  |  |
| `error` | `string \| null` |  |  |
| `kind` | `string \| null` |  |  |
| `will_retry` | `boolean \| null` |  |  |
| `attempt` | `integer \| null` |  |  |
| `delay_ms` | `number \| null` |  |  |
| `reset` | `boolean \| null` |  |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `turn_id` | `string \| null` |  |  |
| `item_id` | `string` | 是 |  |
| `step_id` | `string \| null` |  |  |
| `item` | `Item` | 是 |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 是 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `turn_id` | `string` | 是 |  |
| `item_id` | `string` | 是 |  |
| `kind` | `ItemDeltaKind` | 是 |  |
| `delta` | `string` | 是 |  |
| `offset` | `integer ≥ 0` | 是 |  |
| `call_id` | `string \| null` |  |  |
| `partial` | `any` |  |  |
| `event` | `any` |  |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `turn_id` | `string \| null` |  |  |
| `item_id` | `string` | 是 |  |
| `status` | `ItemStatus` | 是 |  |
| `item` | `Item \| null` |  |  |
| `item_omitted` | `boolean \| null` |  |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `lossy` | 否 | 是 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `items` | `QueueItem[]` | 是 |  |
| `steer` | `any[] \| null` |  |  |
| `follow` | `any[] \| null` |  |  |
| `action` | `string \| null` |  |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `lossy` | 是 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `level` | `string` | 是 |  |
| `text` | `string` | 是 |  |
| `message` | `string \| null` |  |  |

**示例**

```json
{
  "level": "info",
  "text": "ok"
}
```

## subagent

### `subagent/started`

Subagent run started.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | `integer ≥ 0` | 是 |  |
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

**示例**

```json
{
  "id": 1,
  "child_session_id": "child-1",
  "parent_session_id": "parent-1"
}
```

### `subagent/completed`

Subagent run completed.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | `integer ≥ 0` | 是 |  |
| `agent_id` | `string \| null` |  |  |
| `name` | `string \| null` |  |  |
| `label` | `string \| null` |  |  |
| `status` | `string` | 是 |  |
| `run_id` | `string \| null` |  |  |
| `seq` | `integer \| null` |  |  |
| `parent_session_id` | `string \| null` |  |  |
| `parent_session` | `string \| null` |  |  |
| `parent_generation` | `string \| null` |  |  |
| `child_session_id` | `string \| null` |  |  |
| `text` | `string \| null` |  |  |
| `error` | `string \| null` |  |  |
| `usage` | `any` |  |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `approval_id` | `string` | 是 |  |
| `category` | `string` | 是 |  |
| `call_id` | `string \| null` |  |  |
| `snapshot` | `any` |  |  |
| `child_approval_id` | `integer \| null` |  |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `approval_id` | `string` | 是 |  |
| `category` | `string` | 是 |  |
| `call_id` | `string \| null` |  |  |
| `result` | `ApprovalResult` | 是 |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `lossy` | 否 | 是 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `policy` | `any` | 是 |  |
| `revision` | `integer ≥ 0` | 是 |  |

**示例**

```json
{
  "policy": "ask",
  "revision": 1
}
```

### `approval/review-result`

Automated approval reviewer outcome.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `category` | `string` | 是 |  |
| `result` | `ApprovalResult` | 是 |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `lossy` | 是 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `stage` | `string` | 是 |  |
| `phase` | `string` | 是 |  |
| `tokens` | `number \| null` |  |  |
| `changed` | `boolean \| null` |  |  |
| `tokens_before` | `number \| null` |  |  |
| `tokens_after` | `number \| null` |  |  |
| `reason` | `string \| null` |  |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `lossy` | 否 | 是 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `job` | `object` | 是 |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `lossy` | 否 | 是 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `state` | `string` | 是 |  |
| `message` | `string` | 是 |  |
| `session` | `object` | 是 |  |
| `seq` | `integer ≥ 0` | 是 |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `lossy` | 否 | 是 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `preset` | `string \| null` |  |  |
| `label` | `string \| null` |  |  |
| `partial` | `boolean \| null` |  |  |

**示例**

```json
{
  "preset": "default",
  "label": "DEFAULT"
}
```

## session

### `session/changed`

Active session created, resumed, or forked.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 是 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | `string` | 是 |  |
| `path` | `string \| null` |  |  |
| `reason` | `string` | 是 |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `lossy` | 否 | 是 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `provider` | `string` | 是 |  |
| `id` | `string` | 是 |  |
| `ref` | `string` | 是 |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `lossy` | 否 | 是 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `input` | `number` | 是 |  |
| `output` | `number` | 是 |  |
| `cache_read` | `number` | 是 |  |
| `cache_write` | `number` | 是 |  |
| `cache_write_1h` | `number \| null` |  |  |
| `cost` | `number` | 是 |  |
| `cost_unknown` | `boolean \| null` |  |  |
| `requests` | `number` | 是 |  |
| `subscription_requests` | `number` | 是 |  |
| `side_requests` | `number` | 是 |  |
| `last_context` | `number` | 是 |  |
| `last_cache_read` | `number` | 是 |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `lossy` | 否 | 是 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `kind` | `string` | 是 |  |

**示例**

```json
{
  "kind": "added"
}
```

## interaction

### `interaction/requested`

Interactive prompt opened and waiting for a responder.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `interaction_id` | `string` | 是 |  |
| `kind` | `InteractionKind` | 是 |  |
| `title` | `string \| null` |  |  |
| `session_id` | `string \| null` |  |  |

**示例**

```json
{
  "interaction_id": "int-1",
  "kind": "select",
  "title": "Pick"
}
```

### `interaction/resolved`

Interactive prompt finished with answered, cancelled, or unavailable.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `interaction_id` | `string` | 是 |  |
| `kind` | `InteractionKind` | 是 |  |
| `outcome` | `InteractionOutcome` | 是 |  |
| `title` | `string \| null` |  |  |
| `session_id` | `string \| null` |  |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `lossy` | 是 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `text` | `string` | 是 |  |
| `lines` | `string[] \| null` |  |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `id` | `string \| null` |  |  |
| `block_id` | `integer \| null` |  |  |
| `title` | `string` | 是 |  |
| `markdown` | `string` | 是 |  |
| `kind` | `string` | 是 |  |
| `persistent` | `boolean` | 是 |  |
| `after_entry_id` | `string \| null` |  |  |
| `meta` | `any` |  |  |

**示例**

```json
{
  "title": "Note",
  "markdown": "**hi**",
  "kind": "info",
  "persistent": false
}
```
