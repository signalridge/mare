# Channel & Backpressure Registry

Every long-lived or cross-boundary channel in `mare` is registered here by class:
producer, consumer, capacity, full-queue behavior (`block`, `coalesce`, or `reject`),
ownership, and upper-bound justification.

## 1. Bounded Channels (External Input & Model-Driven Execution)

Channels driven by out-of-process input
(RPC, peer, WS, HTTP, MCP, ACP, netproxy) or model-driven execution (tool output,
subprocess/PTY output, tap event streams) MUST be bounded.

| Class | Location | Producer | Consumer | Capacity | Full-queue behavior | Ownership |
|---|---|---|---|---|---|---|
| RPC outbound lines | `crates/mare-cli/src/rpc/serve.rs` (`out_tx` / `out_slots`) | Host RPC handlers & event pump (`rpc/stream_pump.rs`) | RPC stdout/socket writer | `OUT_QUEUE` (4096) | `coalesce` / disconnect (`output_lost` + cancel primary run) | RPC `Conn` |
| Kernel event log (RPC, headless, ACP, TUI, agent cursors) | `crates/mare-kernel/src/dispatch/tap/` | `Kernel` event dispatch | `EventCursor` / `HeadlessCursor` readers (RPC `rpc/stream_pump.rs`, headless, ACP forwarder, frontends, agents) | `SESSION_LOG_CAPACITY` entries / `SESSION_LOG_MAX_BYTES` encoded bytes | Ordinary cursors: `coalesce` (`Lagged { from_seq, to_seq }` when evicted before reading). Fixed (headless) cursors: `Required` events `block` up to `TAP_BLOCK_LIMIT`, then fail only that lagging stream; `Lossy` events never wait (`retain` latest state or `Dropped { count }`). Events over `EVENT_MAX_BYTES`: `reject` (`Dropped { count }`, no `seq`) | `Kernel` (one shared log; readers hold cursors, not copies) |
| HTTP request/response body stream | `crates/mare-binding/src/http_serve_req.rs` | `mare.http.serve` handler | Hyper response body | `STREAM_QUEUE_CAPACITY` (16) | `block` (async backpressure, cancellable) | HTTP `ServeBody` |
| HTTP WebSocket inbound/outbound | `crates/mare-binding/src/http_serve_ws.rs` | WS peer / Lua handler | Lua handler / WS sink | `WS_QUEUE_CAPACITY` (64) | Outbound: `block` (async send); Inbound: `reject` (send Close 1008 if writable, log & terminate otherwise) | `ServerWs` |
| MCP server events | `crates/mare-binding/src/mcp/conn.rs` (`Inner::tx`) | `rmcp` client handler / reconnect | Lua `client:next_event()` | `EVENT_CAPACITY` (256) | `coalesce` (`Reconnected`) + `drop_newest` (`try_send` for debounced `list_changed`, `cancel` on `close()`/elicitation) | `mcp::conn::Inner` |
| MCP progress tokens | `crates/mare-binding/src/mcp/conn.rs` (`progress`) | `rmcp` progress notifications | Progress listener | `PROGRESS_CAPACITY` | `reject` (broadcast lag fails the lagging call rather than missing progress) | `mcp::conn::Inner` |
| ACP inbound requests & cancels | `crates/mare-cli/src/acp/mod.rs` (`serve` -> `run` main loop) | `mare-acp` thread | Host `LocalSet` loop | 256 | `block` (async send backpressure on ACP connection) | `acp::run` |
| ACP session forwarder commands | `crates/mare-cli/src/acp/turns.rs` (`SessionForwarders`, `cmd_tx`) | Prompt turn (`begin_turn` / `flush`) | Per-session forwarder task (reads updates from the kernel event log by `EventCursor`) | `FORWARDER_CMD_CAPACITY` | `block` (async send; `flush` fails the turn after `PROMPT_DRAIN_TIMEOUT`) | `SessionForwarders` |
| Network approval asks | `crates/mare-host/src/approvals/net.rs` (`NetApprover`) | `netproxy` sandboxed connections | Host `install_net_approver` task | 256 | `block` (async send, fail-closed on close) | `Host` |
| PTY input & output | `crates/mare-binding/src/pty.rs`, `pty/output.rs` | Lua `pty:write` / PTY reader thread | PTY writer / Lua `pty:read` | `QUEUE_CHUNKS` | `block` (bounded chunk queue) | `Pty` |
| Exec server output | `crates/mare-binding/src/exec_server/` (`Outbound`) | Command output pumps & file requests | Executor stdout writer | `OUTPUT_QUEUE` (16) chunks of 64 KiB for each process, `FILE_SLOTS` (16) answers; the queue itself is unbounded and a line holds its slot until written | `block` (the pump leaves the command's pipe unread; the file request waits) | `exec_server::Server` |
| Headless output writer | `crates/mare-cli/src/headless_output.rs` | `headless::run` | Dedicated stdout writer thread | 1 | `block` (synchronous backpressure) | `Output` |
| Subagent steer queue | `crates/mare-host/src/agent/mod.rs`, `agent_registry.rs` | `subagent_steer` tool / `mare.subagent.steer` / RPC `subagent.steer` | Child agent `steer_task` | `STEER_QUEUE_CAPACITY` (64) | `reject` (`try_send` error when full, `false` when closed) | `AgentRegistry` / `ChildRuntime` |

## 2. Internal, UI, & Lifecycle Channels (Registered Unbounded)

These channels are not driven by unbounded external input or model output; each has an
explicit structural upper bound and/or must remain non-yielding for `__close` / UI invariants.

| Class | Location | Producer | Consumer | Capacity | Full-queue behavior | Ownership & Upper-bound justification |
|---|---|---|---|---|---|---|
| `mare.task.channel()` (default) | `crates/mare-binding/src/task.rs` | Lua coroutines & `__close` finalizers | Lua coroutines | Unbounded (optional `capacity` for bounded) | N/A (sync `send`) | Owned by Lua caller. Used for 1-slot mutexes (`agent/inputs.lua`), per-request oneshots and writer barriers (`session/store.lua`), and `__close` cleanup wakeups (`session/store.lua`) which must never yield or drop. Bounded `mare.task.channel(capacity)` is available for yielding producers. |
| Child agent approvals | `crates/mare-host/src/approvals/child.rs` (`atx`) | Child agent hosts | Parent `answer_child_approval` | Unbounded | N/A | Bounded by `agent_tree::Scope::max_active` (default 16): each child blocks on a single oneshot approval at a time. |
| TUI / Plain UI commands | `crates/mare-cli/src/app/event_loop.rs`, `plain.rs` | `UiShared` (`Host` / `mare.ui`) | TUI / Plain event loop | Unbounded | N/A | Bounded by active modal dialogs (1 at a time via `UiWaits`) and human-rate UI updates; drained on every event loop tick. |
| TUI `AppMsg` | `crates/mare-cli/src/app/event_loop.rs` | Background TUI workers (image decode, etc.) | TUI event loop | Unbounded | N/A | Bounded by active terminal frame / viewport work; drained on every event loop tick. |
| Session config queue | `crates/mare-host/src/session_orchestrator.rs` (`config_tx`) | `SessionRuntime::enqueue_config` (ACP `session/set_config_option`) | Per-session config worker | Unbounded | N/A | One task per in-flight config mutation, each awaited by its caller through a oneshot reply; the worker runs them in FIFO order and stops on session cancel. |
| Package install progress | `crates/mare-host/src/startup/lifecycle.rs`, `crates/mare-host/src/reload.rs`, `mare-plugin/src/pkg_binding.rs` | `mare_plugin_manager` installer | Startup UI / `/plugins` | Unbounded | N/A | Bounded by declared packages in `mare.o.plugins` (one line per git step). |
| Select highlight updates | `crates/mare-binding/src/ui/modals.rs` (`on_highlight`) | Frontend as the user moves the selection | `mare.ui.select` waiter calling `on_highlight` | Unbounded | N/A | Human-rate navigation of one open modal; the waiter drains to the latest highlight before each call. |
| Exec client requests | `crates/mare-exec/src/client/conn.rs` (`Calls::out`) | Callers of a remote connection | Launcher stdin writer | Unbounded | N/A | One line for each call, which its caller awaits, plus one kill for each dropped process. |
