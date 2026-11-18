# opencode recordings (cassette v1, unchanged)

Upstream: `anomalyco/opencode` @ `0e447fc`, `packages/ai/test/fixtures/recordings/<same relative path>`.
License: MIT, Copyright (c) 2025 opencode (`LICENSE`; `packages/http-recorder/LICENSE` is the same MIT text).
Type: Real recording (opencode's HTTP recorder; its redactor and secret scan ran before upload).

Files are copied byte for byte; the relative path here is the upstream one. They are replayed
response-only (`MatchMode::ResponseOnly`): the request bodies are opencode's own serialization,
not mare's, so they are kept for provenance only.

Selection (mare-test criteria, review/test-data-public-and-recorder.md A2.2): only the four wires
mare implements (OpenAI Responses, Anthropic Messages, OpenAI-compatible Chat, Gemini); no
Bedrock (no mare provider), WebSocket or video; one cassette per decoder path; none already under
`fixtures/third_party/opencode` (see its SOURCES.md).

| File | Wire | What it exercises |
|---|---|---|
| anthropic-messages-cache/writes-then-reads-cache-control-on-identical-second-call.json | Anthropic | cache write then cache read usage over two calls |
| openai-responses-cache/reports-cached-tokens-on-identical-second-call.json | Responses | cached input tokens on the second call |
| venice-chat/surfaces-venice-model-errors.json | Chat | HTTP 404 model error body |
| vercel-native/rejects-invalid-credentials-without-retryable-classification.json | Anthropic | HTTP 401, not retried |
| moonshot-responses/k3-rejects-unsupported-tool-choice-required.json | Responses | HTTP 400 tool_choice=required rejection |
| zai-chat/glm-5-3-preserves-reasoning-through-a-tool-loop-and-follow-up.json | Chat | reasoning_content across a tool loop |
| groq-chat/replays-gpt-oss-reasoning-through-a-tool-loop.json | Chat | gpt-oss reasoning field over a tool loop |
| mistral-chat/drives-a-tool-loop.json | Chat | Mistral tool loop |
| mistral-chat-glm/streams-an-indexed-tool-call.json | Chat | indexed tool-call deltas |
| openai-compatible-chat/togetherai-streams-tool-call.json | Chat | Together AI tool-call stream |
| google-vertex/continues-after-a-tool-result.json | Gemini | continuation after a function response |
| google-vertex/streams-text.json | Gemini | plain text stream |
| digitalocean-chat/haiku-continues-a-tool-call-with-cache-markers.json | Chat | cache usage fields on an OpenAI-compatible gateway |
| cerebras-chat/cerebras-gpt-oss-120b-tool-loop.json | Chat | Cerebras gpt-oss tool loop |
