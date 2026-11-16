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
