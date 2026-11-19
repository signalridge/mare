# Event reference

Every built-in public event declared in `protocol_events!` (`crates/mare-protocol/src/event_registry.rs`), with payload schemas from `mare rpc schema`. See [JSON event stream](../integrate/json-stream.md) and [Services and events](../extend/services-and-events.md) for usage.

> This page is generated from the code by `scripts/gen_docs.py`. Do not edit it by hand.

Protocol version: **2.3**

## turn

### `turn/started`

Agent turn started.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `turn_id` | `string` | yes |  |
| `trigger` | `string` | yes |  |
| `input_item_ids` | `string[] \| null` |  |  |
| `text` | `string \| null` |  |  |
| `source` | `string \| null` |  |  |

**Example**

```json
{
  "turn_id": "t-1",
  "trigger": "prompt"
}
```

### `turn/completed`

Agent turn completed after run-end durability confirmation.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `turn_id` | `string` | yes |  |
| `status` | `TurnStatus` | yes |  |
| `termination_reason` | `AgentTerminationReason \| null` |  |  |
| `text` | `string \| null` |  |  |
| `structured` | `any` |  |  |
| `usage` | `object \| null` |  |  |
| `error` | `string \| null` |  |  |
| `error_kind` | `string \| null` |  |  |
| `not_sent` | `boolean \| null` |  |  |

**Example**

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

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `turn_id` | `string` | yes |  |
| `step_id` | `string` | yes |  |
| `turn` | `integer \| null` |  |  |
| `model` | `any` |  |  |
| `attempt` | `integer \| null` |  |  |

**Example**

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

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `turn_id` | `string` | yes |  |
| `step_id` | `string` | yes |  |
| `status` | `StepStatus` | yes |  |
| `stop_reason` | `string \| null` |  |  |
| `usage` | `any` |  |  |
| `error` | `string \| null` |  |  |
| `kind` | `string \| null` |  |  |
| `will_retry` | `boolean \| null` |  |  |
| `attempt` | `integer \| null` |  |  |
| `delay_ms` | `number \| null` |  |  |
| `reset` | `boolean \| null` |  |  |

**Example**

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

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `turn_id` | `string \| null` |  |  |
| `item_id` | `string` | yes |  |
| `step_id` | `string \| null` |  |  |
| `item` | `Item` | yes |  |

**Example**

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

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | yes | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `turn_id` | `string` | yes |  |
| `item_id` | `string` | yes |  |
| `kind` | `ItemDeltaKind` | yes |  |
| `delta` | `string` | yes |  |
| `offset` | `integer ≥ 0` | yes |  |
| `call_id` | `string \| null` |  |  |
| `partial` | `any` |  |  |
| `event` | `any` |  |  |

**Example**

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

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `turn_id` | `string \| null` |  |  |
| `item_id` | `string` | yes |  |
| `status` | `ItemStatus` | yes |  |
| `item` | `Item \| null` |  |  |
| `item_omitted` | `boolean \| null` |  |  |

**Example**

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

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `lossy` | no | yes | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `items` | `QueueItem[]` | yes |  |
| `steer` | `any[] \| null` |  |  |
| `follow` | `any[] \| null` |  |  |
| `action` | `string \| null` |  |  |

**Example**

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

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `lossy` | yes | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `level` | `string` | yes |  |
| `text` | `string` | yes |  |
| `message` | `string \| null` |  |  |

**Example**

```json
{
  "level": "info",
  "text": "ok"
}
```

## subagent

### `subagent/started`

Subagent run started.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `id` | `integer ≥ 0` | yes |  |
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

**Example**

```json
{
  "id": 1,
  "child_session_id": "child-1",
  "parent_session_id": "parent-1"
}
```

### `subagent/completed`

Subagent run completed.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `id` | `integer ≥ 0` | yes |  |
| `agent_id` | `string \| null` |  |  |
| `name` | `string \| null` |  |  |
| `label` | `string \| null` |  |  |
| `status` | `string` | yes |  |
| `run_id` | `string \| null` |  |  |
| `seq` | `integer \| null` |  |  |
| `parent_session_id` | `string \| null` |  |  |
| `parent_session` | `string \| null` |  |  |
| `parent_generation` | `string \| null` |  |  |
| `child_session_id` | `string \| null` |  |  |
| `text` | `string \| null` |  |  |
| `error` | `string \| null` |  |  |
| `usage` | `any` |  |  |

**Example**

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

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `approval_id` | `string` | yes |  |
| `category` | `string` | yes |  |
| `call_id` | `string \| null` |  |  |
| `snapshot` | `any` |  |  |
| `child_approval_id` | `integer \| null` |  |  |

**Example**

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

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `approval_id` | `string` | yes |  |
| `category` | `string` | yes |  |
| `call_id` | `string \| null` |  |  |
| `result` | `ApprovalResult` | yes |  |

**Example**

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

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `lossy` | no | yes | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `policy` | `any` | yes |  |
| `revision` | `integer ≥ 0` | yes |  |

**Example**

```json
{
  "policy": "ask",
  "revision": 1
}
```

### `approval/review-result`

Automated approval reviewer outcome.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `category` | `string` | yes |  |
| `result` | `ApprovalResult` | yes |  |

**Example**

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

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `lossy` | yes | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `stage` | `string` | yes |  |
| `phase` | `string` | yes |  |
| `tokens` | `number \| null` |  |  |
| `changed` | `boolean \| null` |  |  |
| `tokens_before` | `number \| null` |  |  |
| `tokens_after` | `number \| null` |  |  |
| `reason` | `string \| null` |  |  |

**Example**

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

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `lossy` | no | yes | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `job` | `object` | yes |  |

**Example**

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

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `lossy` | no | yes | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `state` | `string` | yes |  |
| `message` | `string` | yes |  |
| `session` | `object` | yes |  |
| `seq` | `integer ≥ 0` | yes |  |

**Example**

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

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `lossy` | no | yes | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `preset` | `string \| null` |  |  |
| `label` | `string \| null` |  |  |
| `partial` | `boolean \| null` |  |  |

**Example**

```json
{
  "preset": "default",
  "label": "DEFAULT"
}
```

## session

### `session/changed`

Active session created, resumed, or forked.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | yes | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `id` | `string` | yes |  |
| `path` | `string \| null` |  |  |
| `reason` | `string` | yes |  |

**Example**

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

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `lossy` | no | yes | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `provider` | `string` | yes |  |
| `id` | `string` | yes |  |
| `ref` | `string` | yes |  |

**Example**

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

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `lossy` | no | yes | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `input` | `number` | yes |  |
| `output` | `number` | yes |  |
| `cache_read` | `number` | yes |  |
| `cache_write` | `number` | yes |  |
| `cache_write_1h` | `number \| null` |  |  |
| `cost` | `number` | yes |  |
| `cost_unknown` | `boolean \| null` |  |  |
| `requests` | `number` | yes |  |
| `subscription_requests` | `number` | yes |  |
| `side_requests` | `number` | yes |  |
| `last_context` | `number` | yes |  |
| `last_cache_read` | `number` | yes |  |

**Example**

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

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `lossy` | no | yes | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `kind` | `string` | yes |  |

**Example**

```json
{
  "kind": "added"
}
```

## interaction

### `interaction/requested`

Interactive prompt opened and waiting for a responder.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `interaction_id` | `string` | yes |  |
| `kind` | `InteractionKind` | yes |  |
| `title` | `string \| null` |  |  |
| `session_id` | `string \| null` |  |  |

**Example**

```json
{
  "interaction_id": "int-1",
  "kind": "select",
  "title": "Pick"
}
```

### `interaction/resolved`

Interactive prompt finished with answered, cancelled, or unavailable.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `interaction_id` | `string` | yes |  |
| `kind` | `InteractionKind` | yes |  |
| `outcome` | `InteractionOutcome` | yes |  |
| `title` | `string \| null` |  |  |
| `session_id` | `string \| null` |  |  |

**Example**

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

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `lossy` | yes | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `text` | `string` | yes |  |
| `lines` | `string[] \| null` |  |  |

**Example**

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

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `id` | `string \| null` |  |  |
| `block_id` | `integer \| null` |  |  |
| `title` | `string` | yes |  |
| `markdown` | `string` | yes |  |
| `kind` | `string` | yes |  |
| `persistent` | `boolean` | yes |  |
| `after_entry_id` | `string \| null` |  |  |
| `meta` | `any` |  |  |

**Example**

```json
{
  "title": "Note",
  "markdown": "**hi**",
  "kind": "info",
  "persistent": false
}
```
