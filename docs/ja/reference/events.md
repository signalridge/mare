# イベントリファレンス

`protocol_events!`（`crates/mare-protocol/src/event_registry.rs`）で宣言されたすべての組み込み公開イベントと、`mare rpc schema` 由来のペイロードスキーマです。使い方は [JSON イベントストリーム](../integrate/json-stream.md) と [サービスとイベント](../extend/services-and-events.md) を参照してください。

> このページは `scripts/gen_docs.py` がコードから生成します。手で編集しないでください。説明文はコード由来のため英語のままです。

プロトコルバージョン: **3.0**

## turn

### `turn/started`

Agent turn started.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

オープンな JSON ペイロード（フィールドはプロバイダー／拡張により定義）。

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

オープンな JSON ペイロード（フィールドはプロバイダー／拡張により定義）。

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

オープンな JSON ペイロード（フィールドはプロバイダー／拡張により定義）。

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

オープンな JSON ペイロード（フィールドはプロバイダー／拡張により定義）。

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

オープンな JSON ペイロード（フィールドはプロバイダー／拡張により定義）。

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

オープンな JSON ペイロード（フィールドはプロバイダー／拡張により定義）。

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

オープンな JSON ペイロード（フィールドはプロバイダー／拡張により定義）。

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

オープンな JSON ペイロード（フィールドはプロバイダー／拡張により定義）。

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

オープンな JSON ペイロード（フィールドはプロバイダー／拡張により定義）。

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

オープンな JSON ペイロード（フィールドはプロバイダー／拡張により定義）。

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

オープンな JSON ペイロード（フィールドはプロバイダー／拡張により定義）。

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

オープンな JSON ペイロード（フィールドはプロバイダー／拡張により定義）。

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

オープンな JSON ペイロード（フィールドはプロバイダー／拡張により定義）。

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

## status

### `status/changed`

Unified agent status changed.

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `lossy` | いいえ | はい | `continue` |

オープンな JSON ペイロード（フィールドはプロバイダー／拡張により定義）。

**例**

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

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `required` | いいえ | いいえ | `continue` |

オープンな JSON ペイロード（フィールドはプロバイダー／拡張により定義）。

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

オープンな JSON ペイロード（フィールドはプロバイダー／拡張により定義）。

**例**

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

| モード | 配信 | 無視可能 | 保持 | エラー時 |
|---|---|---|---|---|
| `emit` | `lossy` | いいえ | はい | `continue` |

オープンな JSON ペイロード（フィールドはプロバイダー／拡張により定義）。

**例**

```json
{
  "context": "editor",
  "key": "ctrl+t",
  "action": "transcript"
}
```
