# Third-Party Fixtures: pi-mono

Source repository: `earendil-works/pi-mono@7ce13c0`
License: MIT (`Copyright (c) 2025 Mario Zechner`)

| Local file | Original path | Type | Notes |
|---|---|---|---|
| `anthropic-sensitive-stop.sse` | `packages/ai/test/anthropic-sse-parsing.test.ts:638-686` | Synthetic | Anthropic `stop_reason: "sensitive"` in `message_delta`. |
| `anthropic-message-delta-no-usage.sse` | `packages/ai/test/anthropic-sse-parsing.test.ts:688-714` | Synthetic | `message_delta` omitting `usage` so `message_start` usage is preserved. |
| `anthropic-unknown-post-stop.sse` | `packages/ai/test/anthropic-sse-parsing.test.ts:716-735` | Synthetic | Trailing `event: done` (`[DONE]`) and `event: proxy.stats` (`not json`) after `message_stop`. |
| `openai-responses-usage-limit-429.json` | `packages/ai/test/openai-responses-usage-limit.test.ts:6-9,40-44` | Synthetic | HTTP 429 JSON error body with `subscription_sharing_usage_limit_exceeded`. |
| `openai-responses-usage-limit-failed.sse` | `packages/ai/test/openai-responses-usage-limit.test.ts:52-61` | Synthetic | `response.failed` SSE with `subscription_sharing_usage_limit_exceeded`. |
