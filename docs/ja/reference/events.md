# イベントリファレンス

`protocol_events!`（`crates/mare-protocol/src/event_registry.rs`）で宣言されたすべての組み込み公開イベントと、`mare rpc schema` 由来のペイロードスキーマです。使い方は [JSON イベントストリーム](../integrate/json-stream.md) と [サービスとイベント](../extend/services-and-events.md) を参照してください。

> このページは `scripts/gen_docs.py` がコードから生成します。手で編集しないでください。説明文はコード由来のため英語のままです。

プロトコルバージョン: **2.3**

## agent

### `agent/start`

Agent turn started.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `turn_id` | `string` | はい |  |
| `text` | `string \| null` |  |  |
| `source` | `string \| null` |  |  |
| `continue` | `boolean \| null` |  |  |
| `notification` | `boolean \| null` |  |  |

**例**

```json
{
  "turn_id": "t-1",
  "text": "hi"
}
```

### `agent/turn-start`

Model turn step started within a run.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `turn` | `integer ≥ 0` | はい |  |

**例**

```json
{
  "turn": 1
}
```

### `agent/stream`

Raw provider stream delta.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `lossy` | はい | いいえ | `continue` |

オープンな JSON ペイロード（フィールドはプロバイダー／拡張により定義）。

**例**

```json
{
  "type": "text_delta",
  "delta": "hi"
}
```

### `agent/message-start`

Assistant or tool message started.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `message` | `object` | はい |  |

**例**

```json
{
  "message": {
    "role": "assistant"
  }
}
```

### `agent/message-update`

Incremental update to an in-flight message.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `lossy` | はい | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `message` | `object \| null` |  |  |
| `event` | `StreamPayload` | はい |  |

**例**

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

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `message` | `object` | はい |  |

**例**

```json
{
  "message": {
    "role": "assistant"
  }
}
```

### `agent/message-end`

Assistant or tool message completed.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `message` | `object` | はい |  |

**例**

```json
{
  "message": {
    "role": "assistant"
  }
}
```

### `agent/tool-start`

Tool invocation started.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `call` | `object` | はい |  |
| `info` | `object` | はい |  |

**例**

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

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `lossy` | はい | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `call` | `object` | はい |  |
| `partial` | `any` |  |  |

**例**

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

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `call` | `object` | はい |  |
| `result` | `object` | はい |  |

**例**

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

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `call` | `ToolResultCall` | はい |  |
| `message` | `ToolResultMessage` | はい |  |
| `result_status` | `ResultStatus` | はい |  |
| `execution_status` | `ExecutionStatus` | はい |  |

**例**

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

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `message` | `object` | はい |  |
| `results` | `any[]` | はい |  |
| `usage` | `any` |  |  |

**例**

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

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `text` | `string` | はい |  |
| `messages` | `any[]` | はい |  |
| `usage` | `object` | はい |  |
| `error` | `string \| null` |  |  |
| `error_kind` | `string \| null` |  |  |
| `termination_reason` | `AgentTerminationReason` | はい |  |
| `not_sent` | `boolean \| null` |  |  |
| `turn_id` | `string \| null` |  |  |

**例**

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

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `error` | `string` | はい |  |

**例**

```json
{
  "error": "boom"
}
```

### `agent/request-error`

Model request error emitted before retry or failure.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `error` | `string \| null` |  |  |
| `kind` | `string \| null` |  |  |

**例**

```json
{
  "error": "bad",
  "kind": "provider"
}
```

### `agent/notice`

Informational or warning notice from the agent.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `lossy` | はい | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `level` | `string` | はい |  |
| `text` | `string` | はい |  |

**例**

```json
{
  "level": "info",
  "text": "ok"
}
```

### `agent/steer`

Steering message injected into the running turn.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `text` | `string` | はい |  |

**例**

```json
{
  "text": "stop"
}
```

### `agent/child-start`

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
| `parent_session` | `string \| null` |  |  |
| `parent_generation` | `string \| null` |  |  |
| `child_session_id` | `string \| null` |  |  |

**例**

```json
{
  "id": 1
}
```

### `agent/child-end`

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
| `ok` | `boolean` | はい |  |
| `status` | `string \| null` |  |  |
| `run_id` | `string \| null` |  |  |
| `seq` | `integer \| null` |  |  |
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
  "ok": true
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

## llm

### `llm/retry`

Model request retry scheduled after a transient failure.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `attempt` | `integer ≥ 0` | はい |  |
| `delay_ms` | `number` | はい |  |
| `error` | `string` | はい |  |
| `kind` | `string \| null` |  |  |
| `reset` | `boolean` | はい |  |

**例**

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

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `messages` | `integer ≥ 0` | はい |  |

**例**

```json
{
  "messages": 4
}
```

### `compact/pruned`

Messages pruned during compaction.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `count` | `integer ≥ 0` | はい |  |
| `tokens_before` | `number` | はい |  |
| `tokens_after` | `number` | はい |  |

**例**

```json
{
  "count": 2,
  "tokens_before": 100.0,
  "tokens_after": 50.0
}
```

### `compact/offloaded`

Large payloads offloaded to artifacts during compaction.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `count` | `integer ≥ 0` | はい |  |
| `tokens_before` | `number` | はい |  |
| `tokens_after` | `number` | はい |  |
| `reason` | `string \| null` |  |  |

**例**

```json
{
  "count": 1,
  "tokens_before": 100.0,
  "tokens_after": 80.0
}
```

### `compact/stage`

Compaction pipeline stage transition.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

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

### `compact/end`

Context compaction finished.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `tokens_before` | `number` | はい |  |
| `tokens_after` | `number` | はい |  |
| `changed` | `boolean` | はい |  |
| `summary` | `any` |  |  |
| `split` | `any` |  |  |
| `mid_turn` | `boolean \| null` |  |  |
| `error` | `string \| null` |  |  |
| `cancelled` | `boolean \| null` |  |  |

**例**

```json
{
  "tokens_before": 100.0,
  "tokens_after": 60.0,
  "changed": true
}
```

### `compact/after`

Post-compaction summary and accounting.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `reason` | `string` | はい |  |
| `ok` | `boolean` | はい |  |
| `tokens_before` | `number` | はい |  |
| `tokens_after` | `number` | はい |  |
| `error` | `string \| null` |  |  |
| `cancelled` | `boolean \| null` |  |  |

**例**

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

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `tokens` | `number` | はい |  |
| `threshold` | `number` | はい |  |
| `window` | `number` | はい |  |
| `compactions` | `integer ≥ 0` | はい |  |
| `overhead` | `number` | はい |  |
| `summary` | `number` | はい |  |
| `kept` | `number` | はい |  |
| `message` | `string` | はい |  |

**例**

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

### `session/entry`

Session journal entry appended.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `entry` | `object` | はい |  |

**例**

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
