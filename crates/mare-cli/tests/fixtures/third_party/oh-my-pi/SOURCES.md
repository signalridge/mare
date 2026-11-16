# Third-Party Fixtures: oh-my-pi

Source repository: `can1357/oh-my-pi@4193d01`
License: MIT (`Copyright (c) 2025 Mario Zechner`, `Copyright (c) 2025-2026 Can Bölük`, `Copyright (c) 2026 Stencil Labs, Inc.`)

| Local file | Original path | Type | Notes |
|---|---|---|---|
| `anthropic-mid-stream-transient-error.sse` | `packages/ai/test/anthropic-stream-envelope.test.ts:1638-1687` | Synthetic | Open message with committed text followed by in-band `event: error` (`server_error` / `upstream_stream_truncated`). |
| `anthropic-mid-stream-deterministic-error.sse` | `packages/ai/test/anthropic-stream-envelope.test.ts:1689-1727` | Synthetic | Open message followed by terminal `invalid_request_error` (`prompt is too long`). |
| `anthropic-preamble-ping-unknown.sse` | `packages/ai/test/anthropic-stream-envelope.test.ts:1093-1117,1219-1245` | Synthetic | `ping` and unknown preamble event before `message_start`, plus unknown content block type. |
| `anthropic-missing-message-stop.sse` | `packages/ai/test/anthropic-stream-envelope.test.ts:1617-1636` | Synthetic | Raw SSE stream closing after `message_delta` (`end_turn`) without `message_stop`. |
