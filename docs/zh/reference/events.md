# 事件参考

`protocol_events!`（`crates/mare-protocol/src/event_registry.rs`）中声明的全部内置公开事件，载荷 schema 来自 `mare rpc schema`。用法见 [JSON 事件流](../integrate/json-stream.md) 与 [服务与事件](../extend/services-and-events.md)。

> 本页由 `scripts/gen_docs.py` 从代码生成，请勿手工修改。说明文字来自代码，保持英文。

协议版本: **2.3**

## agent

### `agent/start`

Agent turn started.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `turn_id` | `string` | 是 |  |
| `text` | `string \| null` |  |  |
| `source` | `string \| null` |  |  |
| `continue` | `boolean \| null` |  |  |
| `notification` | `boolean \| null` |  |  |

**示例**

```json
{
  "turn_id": "t-1",
  "text": "hi"
}
```

### `agent/turn-start`

Model turn step started within a run.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `turn` | `integer ≥ 0` | 是 |  |

**示例**

```json
{
  "turn": 1
}
```

### `agent/stream`

Raw provider stream delta.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `lossy` | 是 | 否 | `continue` |

开放 JSON 载荷（字段由 provider/扩展定义）。

**示例**

```json
{
  "type": "text_delta",
  "delta": "hi"
}
```

### `agent/message-start`

Assistant or tool message started.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `message` | `object` | 是 |  |

**示例**

```json
{
  "message": {
    "role": "assistant"
  }
}
```

### `agent/message-update`

Incremental update to an in-flight message.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `lossy` | 是 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `message` | `object \| null` |  |  |
| `event` | `StreamPayload` | 是 |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `message` | `object` | 是 |  |

**示例**

```json
{
  "message": {
    "role": "assistant"
  }
}
```

### `agent/message-end`

Assistant or tool message completed.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `message` | `object` | 是 |  |

**示例**

```json
{
  "message": {
    "role": "assistant"
  }
}
```

### `agent/tool-start`

Tool invocation started.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `call` | `object` | 是 |  |
| `info` | `object` | 是 |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `lossy` | 是 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `call` | `object` | 是 |  |
| `partial` | `any` |  |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `call` | `object` | 是 |  |
| `result` | `object` | 是 |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `call` | `ToolResultCall` | 是 |  |
| `message` | `ToolResultMessage` | 是 |  |
| `result_status` | `ResultStatus` | 是 |  |
| `execution_status` | `ExecutionStatus` | 是 |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `message` | `object` | 是 |  |
| `results` | `any[]` | 是 |  |
| `usage` | `any` |  |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `text` | `string` | 是 |  |
| `messages` | `any[]` | 是 |  |
| `usage` | `object` | 是 |  |
| `error` | `string \| null` |  |  |
| `error_kind` | `string \| null` |  |  |
| `termination_reason` | `AgentTerminationReason` | 是 |  |
| `not_sent` | `boolean \| null` |  |  |
| `turn_id` | `string \| null` |  |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `error` | `string` | 是 |  |

**示例**

```json
{
  "error": "boom"
}
```

### `agent/request-error`

Model request error emitted before retry or failure.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `error` | `string \| null` |  |  |
| `kind` | `string \| null` |  |  |

**示例**

```json
{
  "error": "bad",
  "kind": "provider"
}
```

### `agent/notice`

Informational or warning notice from the agent.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `lossy` | 是 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `level` | `string` | 是 |  |
| `text` | `string` | 是 |  |

**示例**

```json
{
  "level": "info",
  "text": "ok"
}
```

### `agent/steer`

Steering message injected into the running turn.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `text` | `string` | 是 |  |

**示例**

```json
{
  "text": "stop"
}
```

### `agent/child-start`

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
| `parent_session` | `string \| null` |  |  |
| `parent_generation` | `string \| null` |  |  |
| `child_session_id` | `string \| null` |  |  |

**示例**

```json
{
  "id": 1
}
```

### `agent/child-end`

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
| `ok` | `boolean` | 是 |  |
| `status` | `string \| null` |  |  |
| `run_id` | `string \| null` |  |  |
| `seq` | `integer \| null` |  |  |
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
  "ok": true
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

## llm

### `llm/retry`

Model request retry scheduled after a transient failure.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `attempt` | `integer ≥ 0` | 是 |  |
| `delay_ms` | `number` | 是 |  |
| `error` | `string` | 是 |  |
| `kind` | `string \| null` |  |  |
| `reset` | `boolean` | 是 |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `messages` | `integer ≥ 0` | 是 |  |

**示例**

```json
{
  "messages": 4
}
```

### `compact/pruned`

Messages pruned during compaction.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `count` | `integer ≥ 0` | 是 |  |
| `tokens_before` | `number` | 是 |  |
| `tokens_after` | `number` | 是 |  |

**示例**

```json
{
  "count": 2,
  "tokens_before": 100.0,
  "tokens_after": 50.0
}
```

### `compact/offloaded`

Large payloads offloaded to artifacts during compaction.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `count` | `integer ≥ 0` | 是 |  |
| `tokens_before` | `number` | 是 |  |
| `tokens_after` | `number` | 是 |  |
| `reason` | `string \| null` |  |  |

**示例**

```json
{
  "count": 1,
  "tokens_before": 100.0,
  "tokens_after": 80.0
}
```

### `compact/stage`

Compaction pipeline stage transition.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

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

### `compact/end`

Context compaction finished.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `tokens_before` | `number` | 是 |  |
| `tokens_after` | `number` | 是 |  |
| `changed` | `boolean` | 是 |  |
| `summary` | `any` |  |  |
| `split` | `any` |  |  |
| `mid_turn` | `boolean \| null` |  |  |
| `error` | `string \| null` |  |  |
| `cancelled` | `boolean \| null` |  |  |

**示例**

```json
{
  "tokens_before": 100.0,
  "tokens_after": 60.0,
  "changed": true
}
```

### `compact/after`

Post-compaction summary and accounting.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `reason` | `string` | 是 |  |
| `ok` | `boolean` | 是 |  |
| `tokens_before` | `number` | 是 |  |
| `tokens_after` | `number` | 是 |  |
| `error` | `string \| null` |  |  |
| `cancelled` | `boolean \| null` |  |  |

**示例**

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

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `tokens` | `number` | 是 |  |
| `threshold` | `number` | 是 |  |
| `window` | `number` | 是 |  |
| `compactions` | `integer ≥ 0` | 是 |  |
| `overhead` | `number` | 是 |  |
| `summary` | `number` | 是 |  |
| `kept` | `number` | 是 |  |
| `message` | `string` | 是 |  |

**示例**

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

### `session/entry`

Session journal entry appended.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

| 字段 | 类型 | 必填 | 说明 |
|---|---|---|---|
| `entry` | `object` | 是 |  |

**示例**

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
