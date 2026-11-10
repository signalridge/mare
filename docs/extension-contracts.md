# Extension contracts

These levels describe the current compatibility intent and its limits; they do not turn trusted
Lua plugins into a security boundary. `preset/types/mare.lua` describes the callable interfaces.

| Surface | Level | Current contract and evidence |
|---|---|---|
| Tool execution and permissions | Security-sensitive, change only with contract review | The built-in Lua `tools:execute` runs the policy pipeline and requires `on_state` for persistent sessions. The default agent requires an explicit persistence acknowledgement and blocks tools if none is received; it also persists the result and completion marker. The Rust execution context enforces the selected policy while the tool is running. Replacing the Lua tools service, bypassing it, supplying a callback that does not persist, or falsely acknowledging persistence can bypass those Lua-level guarantees. `--no-session` and child mode have no durable tool-state log. See SPEC §3.6 and the third-party tool contract test in `suite::plugins`. |
| Request readiness | Security-sensitive, Lua agent contract | The built-in agent uses `emit_checked` for `request/prepare`, honors the fail-closed `request/ready` policy and holds a host request lease from request assembly through the provider stream. The MCP plugin checks required servers on every prompt; the host votes to deny while configuration reload is in progress or a plugin reload is unresolved. Config, full and individual plugin reloads cannot begin while the lease is held. A replacement agent must invoke and honor these mechanisms; the host does not force a plugin that bypasses them to do so. |
| Session JSONL | Versioned persisted format | Session records have versions; migrations and recovery must preserve data and be tested with older files. Do not interpret a successful write as proof that every old or damaged session can be recovered. See `mare-store` and `suite::session`. |
| Provider and transport | Replaceable, evolving | `llm` and provider hooks are public integration points; protocol fields, cancellation, terminal status, and error semantics require compatibility tests for each change. See `suite::providers` and `docs/rpc.md` for the separately versioned RPC wire interface. |
| UI components and hooks | Replaceable, evolving | Plugins may override or wrap components and register hooks. Layout and presentation can evolve; preserve documented signatures or provide a migration, and verify the rendered result with `suite::render` and `suite::tui`. |

When splitting a large implementation, move one responsibility at a time behind the same public
service and event interfaces. Keep the existing contract tests and add a test using a separately
loaded user plugin for any new security-sensitive contract. Do not introduce an incompatible
extension point merely to reduce a file's line count.
