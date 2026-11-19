# Event reference

Every built-in public event declared in `protocol_events!` (`crates/mare-protocol/src/event_registry.rs`), with payload schemas from `mare rpc schema`. See [JSON event stream](../integrate/json-stream.md) and [Services and events](../extend/services-and-events.md) for usage.

> This page is generated from the code by `scripts/gen_docs.py`. Do not edit it by hand.

Protocol version: **2.3**

## agent

### `agent/start`

Agent turn started.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `turn_id` | `string` | yes |  |
| `text` | `string \| null` |  |  |
| `source` | `string \| null` |  |  |
| `continue` | `boolean \| null` |  |  |
| `notification` | `boolean \| null` |  |  |

**Example**

```json
{
  "turn_id": "t-1",
  "text": "hi"
}
```

### `agent/turn-start`

Model turn step started within a run.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `turn` | `integer ≥ 0` | yes |  |

**Example**

```json
{
  "turn": 1
}
```

### `agent/stream`

Raw provider stream delta.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `lossy` | yes | no | `continue` |

Open JSON payload (provider/extension-defined fields).

**Example**

```json
{
  "type": "text_delta",
  "delta": "hi"
}
```

### `agent/message-start`

Assistant or tool message started.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `message` | `object` | yes |  |

**Example**

```json
{
  "message": {
    "role": "assistant"
  }
}
```

### `agent/message-update`

Incremental update to an in-flight message.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `lossy` | yes | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `message` | `object \| null` |  |  |
| `event` | `StreamPayload` | yes |  |

**Example**

```json
{
  "message": {
    "role": "assistant"
  },
  "event": {
    "type": "text_delta",
    "delta": "hi"
  }
}
```

### `agent/message`

Complete message emitted to the conversation.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `message` | `object` | yes |  |

**Example**

```json
{
  "message": {
    "role": "assistant"
  }
}
```

### `agent/message-end`

Assistant or tool message completed.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `message` | `object` | yes |  |

**Example**

```json
{
  "message": {
    "role": "assistant"
  }
}
```

### `agent/tool-start`

Tool invocation started.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `call` | `object` | yes |  |
| `info` | `object` | yes |  |

**Example**

```json
{
  "call": {
    "id": "c-1",
    "name": "read"
  },
  "info": {}
}
```

### `agent/tool-update`

Incremental tool execution output.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `lossy` | yes | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `call` | `object` | yes |  |
| `partial` | `any` |  |  |

**Example**

```json
{
  "call": {
    "id": "c-1",
    "name": "read"
  },
  "partial": {
    "text": "x"
  }
}
```

### `agent/tool-end`

Tool invocation finished executing.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `call` | `object` | yes |  |
| `result` | `object` | yes |  |

**Example**

```json
{
  "call": {
    "id": "c-1",
    "name": "read"
  },
  "result": {
    "content": []
  }
}
```

### `agent/tool-result`

Final persisted tool result with outcome and status.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `call` | `ToolResultCall` | yes |  |
| `message` | `ToolResultMessage` | yes |  |
| `result_status` | `ResultStatus` | yes |  |
| `execution_status` | `ExecutionStatus` | yes |  |

**Example**

```json
{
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
```

### `agent/turn-end`

Model turn step completed with assistant message, tool results, and usage.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `message` | `object` | yes |  |
| `results` | `any[]` | yes |  |
| `usage` | `any` |  |  |

**Example**

```json
{
  "message": {
    "role": "assistant"
  },
  "results": [],
  "usage": {
    "input": 1
  }
}
```

### `agent/end`

Agent turn completed with final text, messages, usage, and termination reason.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `text` | `string` | yes |  |
| `messages` | `any[]` | yes |  |
| `usage` | `object` | yes |  |
| `error` | `string \| null` |  |  |
| `error_kind` | `string \| null` |  |  |
| `termination_reason` | `AgentTerminationReason` | yes |  |
| `not_sent` | `boolean \| null` |  |  |
| `turn_id` | `string \| null` |  |  |

**Example**

```json
{
  "text": "done",
  "messages": [],
  "usage": {},
  "termination_reason": "completed"
}
```

### `agent/error`

Fatal agent loop error.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `error` | `string` | yes |  |

**Example**

```json
{
  "error": "boom"
}
```

### `agent/request-error`

Model request error emitted before retry or failure.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `error` | `string \| null` |  |  |
| `kind` | `string \| null` |  |  |

**Example**

```json
{
  "error": "bad",
  "kind": "provider"
}
```

### `agent/notice`

Informational or warning notice from the agent.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `lossy` | yes | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `level` | `string` | yes |  |
| `text` | `string` | yes |  |

**Example**

```json
{
  "level": "info",
  "text": "ok"
}
```

### `agent/steer`

Steering message injected into the running turn.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `text` | `string` | yes |  |

**Example**

```json
{
  "text": "stop"
}
```

### `agent/child-start`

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
| `parent_session` | `string \| null` |  |  |
| `parent_generation` | `string \| null` |  |  |
| `child_session_id` | `string \| null` |  |  |

**Example**

```json
{
  "id": 1
}
```

### `agent/child-end`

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
| `ok` | `boolean` | yes |  |
| `status` | `string \| null` |  |  |
| `run_id` | `string \| null` |  |  |
| `seq` | `integer \| null` |  |  |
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
  "ok": true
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

## llm

### `llm/retry`

Model request retry scheduled after a transient failure.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `attempt` | `integer ≥ 0` | yes |  |
| `delay_ms` | `number` | yes |  |
| `error` | `string` | yes |  |
| `kind` | `string \| null` |  |  |
| `reset` | `boolean` | yes |  |

**Example**

```json
{
  "attempt": 1,
  "delay_ms": 100.0,
  "error": "rate",
  "reset": false
}
```

## compact

### `compact/start`

Context compaction started.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `messages` | `integer ≥ 0` | yes |  |

**Example**

```json
{
  "messages": 4
}
```

### `compact/pruned`

Messages pruned during compaction.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `count` | `integer ≥ 0` | yes |  |
| `tokens_before` | `number` | yes |  |
| `tokens_after` | `number` | yes |  |

**Example**

```json
{
  "count": 2,
  "tokens_before": 100.0,
  "tokens_after": 50.0
}
```

### `compact/offloaded`

Large payloads offloaded to artifacts during compaction.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `count` | `integer ≥ 0` | yes |  |
| `tokens_before` | `number` | yes |  |
| `tokens_after` | `number` | yes |  |
| `reason` | `string \| null` |  |  |

**Example**

```json
{
  "count": 1,
  "tokens_before": 100.0,
  "tokens_after": 80.0
}
```

### `compact/stage`

Compaction pipeline stage transition.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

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

### `compact/end`

Context compaction finished.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `tokens_before` | `number` | yes |  |
| `tokens_after` | `number` | yes |  |
| `changed` | `boolean` | yes |  |
| `summary` | `any` |  |  |
| `split` | `any` |  |  |
| `mid_turn` | `boolean \| null` |  |  |
| `error` | `string \| null` |  |  |
| `cancelled` | `boolean \| null` |  |  |

**Example**

```json
{
  "tokens_before": 100.0,
  "tokens_after": 60.0,
  "changed": true
}
```

### `compact/after`

Post-compaction summary and accounting.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `reason` | `string` | yes |  |
| `ok` | `boolean` | yes |  |
| `tokens_before` | `number` | yes |  |
| `tokens_after` | `number` | yes |  |
| `error` | `string \| null` |  |  |
| `cancelled` | `boolean \| null` |  |  |

**Example**

```json
{
  "reason": "auto",
  "ok": true,
  "tokens_before": 100.0,
  "tokens_after": 60.0
}
```

### `compact/stalled`

Compaction failed to reduce context below threshold.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `tokens` | `number` | yes |  |
| `threshold` | `number` | yes |  |
| `window` | `number` | yes |  |
| `compactions` | `integer ≥ 0` | yes |  |
| `overhead` | `number` | yes |  |
| `summary` | `number` | yes |  |
| `kept` | `number` | yes |  |
| `message` | `string` | yes |  |

**Example**

```json
{
  "tokens": 100.0,
  "threshold": 90.0,
  "window": 128.0,
  "compactions": 3,
  "overhead": 10.0,
  "summary": 20.0,
  "kept": 70.0,
  "message": "stalled"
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

### `session/entry`

Session journal entry appended.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

| Field | Type | Required | Description |
|---|---|---|---|
| `entry` | `object` | yes |  |

**Example**

```json
{
  "entry": {
    "type": "custom",
    "kind": "note"
  }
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
