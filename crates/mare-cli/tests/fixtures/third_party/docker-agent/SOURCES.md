# Third-Party Fixtures: docker-agent

Source repository: `docker/docker-agent@e4d121b`
License: Apache-2.0

All fixtures were extracted from `e2e/testdata/cassettes/` (`interactions[0].response.body`) and scanned for credentials/tokens (none present).

| Local file | Original path | Type | Notes |
|---|---|---|---|
| `anthropic-tool-call-turn0.sse` | `e2e/testdata/cassettes/TestExec_Anthropic_ToolCall.yaml` | Real recording | Anthropic `claude-sonnet-4-20250514` SSE with `event: ping`, empty `partial_json: ""` delta, and `cache_creation.ephemeral_5m_input_tokens`. |
| `openai-responses-thinking-budget.sse` | `e2e/testdata/cassettes/TestExec_OpenAI_WithThinkingBudget.yaml` | Real recording | OpenAI `gpt-5-2025-08-07` Responses SSE with `reasoning_summary_text.delta`, `obfuscation` fields, and `reasoning_tokens`. |
| `gemini-sampling-tools-turn0.sse` | `e2e/testdata/cassettes/TestExec_Gemini_SamplingWithTools.yaml` | Real recording | Google Gemini SSE with `thoughtSignature` and `functionCall`. |
