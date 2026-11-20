# Event reference

Every built-in public event declared in `protocol_events!` (`crates/mare-protocol/src/event_registry.rs`), with payload schemas from `mare rpc schema`. See [JSON event stream](../integrate/json-stream.md) and [Services and events](../extend/services-and-events.md) for usage.

> This page is generated from the code by `scripts/gen_docs.py`. Do not edit it by hand.

Protocol version: **3.0**

## turn

### `turn/started`

Agent turn started.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

Open JSON payload (provider/extension-defined fields).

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

Open JSON payload (provider/extension-defined fields).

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

Open JSON payload (provider/extension-defined fields).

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

Open JSON payload (provider/extension-defined fields).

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

Open JSON payload (provider/extension-defined fields).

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

Open JSON payload (provider/extension-defined fields).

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

Open JSON payload (provider/extension-defined fields).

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

Open JSON payload (provider/extension-defined fields).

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

Open JSON payload (provider/extension-defined fields).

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

Open JSON payload (provider/extension-defined fields).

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

Open JSON payload (provider/extension-defined fields).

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

Open JSON payload (provider/extension-defined fields).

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

Open JSON payload (provider/extension-defined fields).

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

## status

### `status/changed`

Unified agent status changed.

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `lossy` | no | yes | `continue` |

Open JSON payload (provider/extension-defined fields).

**Example**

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

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `required` | no | no | `continue` |

Open JSON payload (provider/extension-defined fields).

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

Open JSON payload (provider/extension-defined fields).

**Example**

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

| Mode | Delivery | Ignorable | Retain | On error |
|---|---|---|---|---|
| `emit` | `lossy` | no | yes | `continue` |

Open JSON payload (provider/extension-defined fields).

**Example**

```json
{
  "context": "editor",
  "key": "ctrl+t",
  "action": "transcript"
}
```
