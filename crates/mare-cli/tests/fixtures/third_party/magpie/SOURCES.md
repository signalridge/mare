# Third-Party Fixtures: magpie

Source repository: `yetone/magpie@f9807c5`
License: MIT (`Copyright (c) 2026 yetone`)

| Local file | Original path | Type | Notes |
|---|---|---|---|
| `reasoning-uncounted-deepseek-anthropic.sse` | `internal/gateway/testdata/reasoning-uncounted-deepseek-anthropic.sse` | Real recording | 2026-10-31, DeepSeek V4 Pro Messages endpoint; thinking deltas without `thinking_tokens` in `message_delta.usage`. |
| `copilot_rotating_ids.sse` | `internal/gateway/testdata/copilot_rotating_ids.sse` | Real recording | Copilot `gpt-5.5` Responses SSE rotating `item_id` per event while `output_index` stays stable. |
| `vertex_openai_thoughts.sse` | `internal/gateway/testdata/vertex_openai_thoughts.sse` | Real recording | Vertex OpenAI-compatible `gemini-3.8-flash` Chat SSE using `delta.extra_content.google.thought`. |
| `clinepass_stream.sse` | `internal/gateway/testdata/clinepass_stream.sse` | Real recording | ClinePass DeepSeek V4.1 Flash Chat SSE (MIT, originally from `wkeking/clinepass-channel-monitor`) with `provider_metadata`, `cost`, and `reasoning_tokens: 16`. |
| `grok_reasoning_then_call.sse` | `internal/gateway/testdata/grok_reasoning_then_call.sse` | Real recording | `grok-4.6-build` Responses SSE: reasoning then a function call. |
| `anthropic_severed_upstream.sse` | `internal/gateway/translate_severed_test.go:48-56` | Synthetic | Severed Anthropic SSE stream (`message_start` + `text_delta` without `message_delta`/`message_stop`); added `content_block_start` for text block. |
