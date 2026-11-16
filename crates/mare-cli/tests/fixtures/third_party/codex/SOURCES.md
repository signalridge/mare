# Third-Party Fixtures: OpenAI Codex

Source repository: `openai/codex@5cb38e7`
License: Apache-2.0 (`Copyright 2025 OpenAI`, see `THIRD_PARTY_NOTICES.md`)

| Local file | Original path | Type | Notes |
|---|---|---|---|
| `responses-failed-retry-after.sse` | `codex-rs/codex-api/src/sse/responses_error_tests.rs:196-224` | Synthetic | `response.failed` with `rate_limit_exceeded` and plaintext `"Try again in 35 seconds."`. |
| `responses-failed-model-not-found.sse` | `codex-rs/codex-api/src/sse/responses_error_tests.rs:177-193` | Synthetic | `response.failed` with statusless `code: "model_not_found"`. |
| `responses-failed-server-overloaded.sse` | `codex-rs/codex-api/src/sse/responses_error_tests.rs:62-99` | Synthetic | `response.failed` with `server_is_overloaded` and `type: "policy_error"`. |
| `responses-incomplete-partial-output.sse` | `codex-rs/codex-api/src/sse/responses.rs:1456-1472` | Synthetic | `response.incomplete` with `incomplete_details.reason` and partial `output` items. |
