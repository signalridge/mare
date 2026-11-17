# Third-Party Fixtures: opencode

Source repository: `anomalyco/opencode@367d24b`
License: MIT (`Copyright (c) 2025 opencode`)

All fixtures were extracted from `packages/ai/test/fixtures/recordings/` (`interactions[0].response.body`) and scanned for credentials/tokens (already redacted upstream by `packages/http-recorder`).

| Local file | Original path | Type | Notes |
|---|---|---|---|
| `moonshot-responses-400-tool-choice.json` | `packages/ai/test/fixtures/recordings/moonshot-responses/k3-rejects-unsupported-tool-choice-none.json` | Real recording | Moonshot 400 `invalid_request_error` JSON body for unsupported `tool_choice: "none"`. |
| `gemini-parallel-tool-signatures.sse` | `packages/ai/test/fixtures/recordings/openai-compatible-chat/gemini-parallel-tool-signatures.json` | Real recording | Gemini 3.8 Flash over OpenAI-compat Chat SSE: parallel tool calls where only the first carries `extra_content.google.thought_signature`, plus `usage` on every chunk. |
| `moonshot-kimi-k2-6-reasoning-tool.sse` | `packages/ai/test/fixtures/recordings/moonshot-chat/kimi-k2-6-preserves-reasoning-through-a-tool-loop-and-follow-up.json` | Real recording | Moonshot `kimi-k2.6` Chat SSE with `reasoning_content` deltas and `tool_calls`. |
| `openai-responses-gpt-5-5-reasoning.sse` | `packages/ai/test/fixtures/recordings/openai-responses/openai-responses-gpt-5-5-reasoning-continuation.json` | Real recording | OpenAI `gpt-5.5` Responses SSE with reasoning summary + encrypted content + output text. |
| `google-vertex-tool-call.sse` | `packages/ai/test/fixtures/recordings/google-vertex/calls-a-tool.json` | Real recording | Google Vertex Gemini SSE with `thought: true` reasoning part, `thoughtSignature`, and `functionCall`. |

### TEST-DATA batch 2 (`interactions[i].response.body`, byte-for-byte; no credentials present)

| Local file | Original path | Type | Notes |
|---|---|---|---|
| `zai-400-disabled-thinking.json` | `packages/ai/test/fixtures/recordings/zai-chat/glm-5-3-rejects-disabled-thinking.json` (`interactions[0]`, status 400) | Real recording | Z.ai 400 body with a numeric-string vendor `code: "1210"` and no `type`. |
| `zai-glm-4-5-nonstream-tool-args.sse` | `packages/ai/test/fixtures/recordings/zai-chat/glm-4-5-calls-a-tool-without-streaming-arguments.json` (`interactions[0]`) | Real recording | Z.ai GLM-4.5 `reasoning_content` deltas, then one chunk with complete tool `arguments`; `reasoning_tokens` in usage. |
| `anthropic-cache-lookback-tool-turn.sse` | `packages/ai/test/fixtures/recordings/anthropic-messages-cache/keeps-a-long-tool-turn-inside-the-cache-lookback.json` (`interactions[0]`) | Real recording | Anthropic Messages `cache_creation_input_tokens` with `stop_reason: "max_tokens"`. |
| `minimax-m3-anthropic-tool-call.sse` | `packages/ai/test/fixtures/recordings/anthropic-compatible-messages/minimax-m3-anthropic-compatible-tool-call.json` (`interactions[0]`) | Real recording | MiniMax Anthropic-compatible stream: `cache_read_input_tokens` in both `message_start` and `message_delta`, `tool_use`. |
| `gemini-cached-content-tokens.sse` | `packages/ai/test/fixtures/recordings/gemini-cache/reports-cachedcontenttokencount-on-identical-second-call.json` (`interactions[1]`) | Real recording | Gemini `cachedContentTokenCount` included in `promptTokenCount`. |
| `groq-qwen-parallel-tool-calls.sse` | `packages/ai/test/fixtures/recordings/groq-chat/continues-qwen-parallel-tool-calls.json` (`interactions[0]`) | Real recording | Groq Qwen parallel `tool_calls`; usage arrives in a final `choices: []` chunk. |
| `cerebras-gpt-oss-tool-call.sse` | `packages/ai/test/fixtures/recordings/cerebras-chat/cerebras-gpt-oss-120b-tool-call.json` (`interactions[0]`) | Real recording | Cerebras `delta.reasoning` (not `reasoning_content`) + `tool_calls`. |
| `mistral-native-reasoning.sse` | `packages/ai/test/fixtures/recordings/mistral-chat/replays-native-reasoning.json` (`interactions[0]`) | Real recording | Mistral native `thinking` content-array chunks. |
| `openai-responses-gpt-5-5-tool-call.sse` | `packages/ai/test/fixtures/recordings/openai-responses/openai-responses-gpt-5-5-tool-loop.json` (`interactions[0]`) | Real recording | OpenAI Responses `function_call` item + usage. |
