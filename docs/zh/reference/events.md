# 事件参考

`protocol_events!`（`crates/mare-protocol/src/event_registry.rs`）中声明的全部内置公开事件，载荷 schema 来自 `mare rpc schema`。用法见 [JSON 事件流](../integrate/json-stream.md) 与 [服务与事件](../extend/services-and-events.md)。

> 本页由 `scripts/gen_docs.py` 从代码生成，请勿手工修改。说明文字来自代码，保持英文。

协议版本: **3.0**

## turn

### `turn/started`

Agent turn started.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

开放 JSON 载荷（字段由 provider/扩展定义）。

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

开放 JSON 载荷（字段由 provider/扩展定义）。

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

开放 JSON 载荷（字段由 provider/扩展定义）。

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

开放 JSON 载荷（字段由 provider/扩展定义）。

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

开放 JSON 载荷（字段由 provider/扩展定义）。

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

开放 JSON 载荷（字段由 provider/扩展定义）。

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

开放 JSON 载荷（字段由 provider/扩展定义）。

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

开放 JSON 载荷（字段由 provider/扩展定义）。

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

开放 JSON 载荷（字段由 provider/扩展定义）。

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

开放 JSON 载荷（字段由 provider/扩展定义）。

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

开放 JSON 载荷（字段由 provider/扩展定义）。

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

开放 JSON 载荷（字段由 provider/扩展定义）。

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

开放 JSON 载荷（字段由 provider/扩展定义）。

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

## status

### `status/changed`

Unified agent status changed.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `lossy` | 否 | 是 | `continue` |

开放 JSON 载荷（字段由 provider/扩展定义）。

**示例**

```json
{
  "state": "idle",
  "message": "ready",
  "session": {},
  "seq": 1
}
```

## interaction

### `interaction/requested`

Interactive prompt opened and waiting for a responder.

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `required` | 否 | 否 | `continue` |

开放 JSON 载荷（字段由 provider/扩展定义）。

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

开放 JSON 载荷（字段由 provider/扩展定义）。

**示例**

```json
{
  "interaction_id": "int-1",
  "kind": "select",
  "outcome": "answered"
}
```

## keymap

### `keymap/changed`

Runtime keymap bindings changed (set, del, or detach cleanup).

| 模式 | 投递 | 可忽略 | 保留快照 | 出错时 |
|---|---|---|---|---|
| `emit` | `lossy` | 否 | 是 | `continue` |

开放 JSON 载荷（字段由 provider/扩展定义）。

**示例**

```json
{
  "context": "editor",
  "key": "ctrl+t",
  "action": "transcript"
}
```
