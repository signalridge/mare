# Third-Party Fixtures: Vercel AI SDK

Source repository: `vercel/ai@8ba3940`
License: Apache-2.0 (`Copyright 2023 Vercel, Inc.`, see [`licenses/vercel-ai-Apache-2.0.txt`](../../../../../licenses/vercel-ai-Apache-2.0.txt) and `THIRD_PARTY_NOTICES.md`)

| Local file | Original path | Type | Notes |
|---|---|---|---|
| `placeholder-first-chunk.chunks.txt` | `packages/openai-compatible/src/chat/__fixtures__/placeholder-first-chunk.chunks.txt` | Synthetic / captured | Empty `choices: []` placeholder first chunk and final `choices: []` chunk carrying `usage`. |
| `anthropic-message-delta-input-tokens.chunks.txt` | `packages/anthropic/src/__fixtures__/anthropic-message-delta-input-tokens.chunks.txt` | Real recording | Proxy stream where `message_delta.usage` carries updated `input_tokens: 61`. |
| `anthropic-fallback-mid-output.chunks.txt` | `packages/anthropic/src/__fixtures__/anthropic-fallback-mid-output.chunks.txt` | Synthetic / captured | Mid-output fallback block with `message_delta.usage.iterations`. |
| `github-copilot-id-rotation.1.chunks.txt` | `packages/openai/src/responses/__fixtures__/github-copilot-id-rotation.1.chunks.txt` | Real recording | Copilot `gpt-5.3-codex` Responses stream rotating `item_id` on every event (sanitized). |
| `google-stream-tool-call-array-arguments-missing-terminal-function-call.chunks.txt` | `packages/google/src/__fixtures__/google-stream-tool-call-array-arguments-missing-terminal-function-call.chunks.txt` | Real recording | Gemini 3 `partialArgs` JSONPath incremental tool arguments with `willContinue` and no terminal `functionCall` chunk. |
| `duplicate-message-start.chunks.txt` | `packages/anthropic/src/__fixtures__/duplicate-message-start.chunks.txt` | Synthetic | Duplicate `message_start`. |
| `spliced-message-start.chunks.txt` | `packages/anthropic/src/__fixtures__/spliced-message-start.chunks.txt` | Synthetic | Spliced `message_start`. |
| `anthropic-tool-no-args.chunks.txt` | `packages/anthropic/src/__fixtures__/anthropic-tool-no-args.chunks.txt` | Synthetic | Tool call without arguments. |
| `anthropic-refusal.chunks.txt` | `packages/anthropic/src/__fixtures__/anthropic-refusal.chunks.txt` | Synthetic / captured | Anthropic `stop_reason: "refusal"` with `stop_details` (`category`, `explanation`) and `ping`. |
| `anthropic-fallback.chunks.txt` | `packages/anthropic/src/__fixtures__/anthropic-fallback.chunks.txt` | Synthetic / captured | Anthropic `content_block_start` `type: "fallback"` and `message_delta.usage.iterations`. |
| `google-429-retry-info.json` | `packages/google/src/__fixtures__/google-429-retry-info.json` | Real recording | Google 429 `RESOURCE_EXHAUSTED` error body with `google.rpc.RetryInfo` (`retryDelay: "34.4s"`). |
| `google-stream-no-args-tool-call.chunks.txt` | `packages/google/src/__fixtures__/google-stream-no-args-tool-call.chunks.txt` | Real recording | Gemini 3 stream mixing a no-args `functionCall` (`read_theme` with `thoughtSignature`), `partialArgs`/`willContinue` calls, empty `{}` terminators, and `thoughtsTokenCount`. |
| `openai-error.1.chunks.txt` | `packages/openai/src/responses/__fixtures__/openai-error.1.chunks.txt` | Real recording | OpenAI Responses stream emitting `type: "error"` (`insufficient_quota`) followed by `response.failed`. |
| `openai-refusal.1.chunks.txt` | `packages/openai/src/responses/__fixtures__/openai-refusal.1.chunks.txt` | Real recording | OpenAI Responses stream emitting a `refusal` content part (`response.refusal.delta`/`done`) and `response.completed`. |
| `xai-tool-call.chunks.txt` | `packages/xai/src/__fixtures__/xai-tool-call.chunks.txt` | Real recording | xAI `grok-3-mini` Chat Completions stream with `reasoning_content` deltas, `tool_calls`, and final `choices: []` `usage` chunk. |
