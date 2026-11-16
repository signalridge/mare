# Third-Party Fixtures: kimi-code

Source repository: `MoonshotAI/kimi-code@f082f04`
License: MIT (`Copyright (c) 2026 Moonshot AI`)

| Local file | Original path | Type | Notes |
|---|---|---|---|
| `usage-hoist.sse` | `packages/core/test/llm/kimi/fixtures/decode/usage-hoist.ts:8` | Synthetic | Converted from the TypeScript chunk object `{ id, choices: [{ delta, finish_reason, usage }] }` into SSE `data:` frames. |
| `function-call.ts` | `packages/core/test/llm/google-genai/fixtures/decode/function-call.ts` | Synthetic | Gemini decode fixture; parsed from disk at test runtime. |
| `text-and-thought-signatures.ts` | `packages/core/test/llm/google-genai/fixtures/decode/text-and-thought-signatures.ts` | Synthetic | Gemini decode fixture; parsed from disk at test runtime. |
| `gemini-3-signatures-and-media.ts` | `packages/core/test/llm/google-genai/fixtures/encode/gemini-3-signatures-and-media.ts` | Synthetic | Encode scenario, ported by hand in protocol_quirks.rs. |
| `gemini-2-tool-history.ts` | `packages/core/test/llm/google-genai/fixtures/encode/gemini-2-tool-history.ts` | Synthetic | Encode scenario, ported by hand in protocol_quirks.rs. |
