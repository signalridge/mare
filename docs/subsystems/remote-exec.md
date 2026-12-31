# Remote execution

mare can carry out file and command operations on another machine. The machine the user sits at runs the **controller**: the agent, the plugins, the permission rules and the session. The other one runs an **executor**: the same mare binary, started as `mare exec-server --stdio`. The controller starts a **launcher** (ssh, `docker exec`, any command) whose stdin and stdout reach the executor.

This page is the reference for the protocol between them and for the registry that shares executors inside one mare process. The `mare.target` Lua API exposes them to plugins; `read`, `ls`, `write`, `edit`, `apply_patch`, foreground `bash`, and `!cmd`/`!!cmd` use it in bound sessions.

| Part | Source |
|---|---|
| Wire types and limits | [`crates/mare-exec/src/protocol.rs`](../../crates/mare-exec/src/protocol.rs) |
| Framing | [`crates/mare-exec/src/codec.rs`](../../crates/mare-exec/src/codec.rs) |
| Client connection, file and process calls, registry | [`crates/mare-exec/src/client`](../../crates/mare-exec/src/client/mod.rs) |
| Executor | [`crates/mare-binding/src/exec_server`](../../crates/mare-binding/src/exec_server/mod.rs) |

The executor reads no configuration, plugins, credentials or sessions. Its operations are the code behind `mare.fs` and `mare.proc`, so results and errors read like local ones.

## Protocol v1

### Transport

- The only transport is the launcher's stdin and stdout. There is no listening socket and no authentication in the protocol: who may reach the executor is the launcher's business.
- One JSON-RPC 2.0 message per line, ended by `\n`, in UTF-8. A message is at most 64 MiB long. Request ids are unsigned integers.
- Binary data is standard base64. Paths are plain absolute paths of the target.
- Nothing else may appear on stdout. A banner, a password prompt, a truncated line or an oversized message ends the connection. The executor sends whatever its own process prints to stderr instead.
- The launcher's stderr goes to the mare log, up to 64 KiB for each connection, and its last 2 KiB into the error when the launcher fails.

### Handshake

The first request is `initialize`; the executor refuses any other until it succeeded.

| | Fields |
|---|---|
| Parameters | `client_version`, `protocol` |
| Result | `executor_version`, `protocol`, `info` |

`protocol` is the major version, 1. The client refuses an executor with another one. A compatible addition does not change it: a new method is listed in `info.methods`.

`info` describes the target: `os` (`linux`, `macos`, `windows`), `arch`, `home`, `tmp_dir`, `path_class` (`posix`, `windows`), `shell` (`{path, kind}` or null), `executor_version`, `protocol`, `methods`, and `sandbox` in the shape of `mare.proc.sandbox.capabilities()`.

### Requests

| Method | Parameters | Result |
|---|---|---|
| `fs/stat` | `path`, `follow?` (default true) | `kind`, `size`, `mtime`, `ctime`, `mode?`, `nlink?` as in `mare.fs.stat` |
| `fs/list` | `path`, `strict?` | `entries`: `{name, kind}`, sorted by name |
| `fs/read` | `path`, `offset?`, `max_bytes?` | `data`, `size`, `mtime_ns` |
| `fs/read_window` | `path`, `offset`, `limit`, `max_line_bytes`, `max_output_bytes` | as `mare.fs.read_window` |
| `fs/sniff` | `path` | `binary`, `kind`, `size`, `encoding?` |
| `fs/realpath` | `path` | `path` |
| `fs/write` | `path`, `data`, `mode` (`truncate`, `append`, `exclusive`), `file_mode?`, `expected_hash?`, `temp?` | `{}` |
| `fs/mkdir` | `path`, `recursive?` | `{}` |
| `fs/remove` | `path`, `recursive?`, `refuse_links?` | `{}` |
| `fs/rename` | `from`, `to`, `expected_hash?`, `create_new?`, `no_follow?`, `refuse_links?`, `file_mode?`, `preserve_mode?` | `{}` |
| `proc/which` | `name` | `path` or null |
| `process/start` | `id`, `argv`, `cwd`, `env?`, `stdin?`, `tty?` | `{}` |
| `process/signal` | `id`, `signal` (`interrupt`, `terminate`, `kill`) | `{}` |

- One `fs/read` returns at most 1 MiB. `size` and `mtime_ns` are the file's after the read. The client reads a whole file in such ranges, up to 32 MiB unless its caller names another limit, and fails with `io_failed` when they change between two ranges.
- One `fs/write` chunk sends at most 1 MiB. Whole-file writes are capped at 32 MiB on the client. Atomic writes stage chunks into a private (`0600`) sibling temp file (`mode: "exclusive"`, `temp: true`) and publish it via `fs/rename` with `expected_hash`, `create_new`, `no_follow`/`refuse_links`, and mode preservation checked by the executor right before the rename. Writes to non-regular targets (such as FIFOs) fail with `io_failed` without blocking.
- The executor removes unconsumed `temp: true` files when it shuts down; if it was killed abruptly, the client keeps those paths per `(id, generation)` and removes them best-effort when the connection comes back.
- An older executor whose `initialize` `info.methods` omits a write method fails client-side with `ENV_UNSUPPORTED` (never a decoding error).
- `fs/list` fails with `too_large` for a directory of more than 50,000 entries. Without `strict`, a directory that cannot be read is an empty list.
- The executor carries out up to 16 file requests at once, and answers them in the order they finish.
- A request with a field the executor does not know is refused with `-32602`, never carried out without it. Results and notifications may gain fields.

### Processes

The client chooses the `id`, which must not be in use. A command starts from the executor's environment, without credential-like and `MARE_*` names, plus the variables in `env`. The controller never sends its own environment. `stdin` is `null`, the default: the command reads end-of-file at once. This version refuses `"pipe"` and `tty: true`.

Every command leads its own process group. A signal goes to the whole group, also after the command itself exited, and succeeds when nothing is left to signal.

| Notification | Fields | Meaning |
|---|---|---|
| `process/output` | `id`, `seq`, `stream` (`stdout`, `stderr`), `data` | At most 64 KiB of output. `seq` counts both streams together. A character may be split between two of them. |
| `process/exited` | `id`, `code`, `signal?` | The command exited. `code` is null when a signal ended it. Output may still follow. |
| `process/closed` | `id` | The command exited and both streams ended. Nothing more follows. |

At most 16 `process/output` notifications of one process wait to be written. Beyond that the executor stops reading the command's pipes, so a command that writes faster than the connection carries waits. The client takes every notification as it arrives and leaves limiting what it keeps to the caller.

When its stdin ends, its stdout breaks, the client breaks the protocol, or it receives SIGTERM or SIGHUP, the executor ends every group it started, SIGTERM first and SIGKILL three seconds later, and exits. On macOS, which has no parent-death signal, live groups are recorded under `pgroups/` in the state directory; the executor sweeps groups left by killed predecessors in the background at start and removes its own entry on normal exit.

### Errors

A JSON-RPC error may carry `data`:

- `data.kind`: a failed file operation, as a `mare.FsErrorKind` (`not_found`, `denied`, `too_large`, `already_exists`, `not_text`, `io_failed`), with the message the local operation gives.
- `data.code`: a sandbox code (`SANDBOX_UNAVAILABLE`, `SANDBOX_INSUFFICIENT`), reserved for confined requests.

The codes are JSON-RPC's `-32600`, `-32601` and `-32602`, and `-32000` for a request that failed.

The client adds failures of the environment itself:

| Code | Meaning |
|---|---|
| `ENV_OFFLINE` | The launcher failed, or no executor completed the handshake in time |
| `ENV_EXECUTOR_MISSING` | The launcher exited with 126 or 127: there is no mare to start on the target |
| `ENV_EXECUTOR_VERSION` | The executor speaks another protocol major |
| `ENV_LOST` | The connection dropped. For a call that was in flight, whether it took effect is unknown |
| `ENV_CLOSED` | The handle was closed |
| `ENV_UNSUPPORTED` | The executor does not advertise the requested method (older executor) |

## Registry

One mare process runs many Lua VMs, each on its own thread and runtime. They share executors through a process-wide registry with one entry for each environment id and **generation**.

- The generation is the fingerprint of the declaration: SHA-256 over the canonical JSON of the launcher command, the working directory, the sandbox mode and the launcher's declared environment, whose values are hashed first. It changes when the declaration does, so two VMs with different declarations of one id never take each other's executor. Reconnecting keeps it.
- The **epoch** names one executor process. It is 0 before the first and grows with every new one, so what belonged to an earlier executor can be told apart.
- An entry owns at most one executor. `connect` returns a handle and starts nothing; `open` starts the launcher when there is no live connection. Callers that open at the same time share one attempt.
- An entry's status is `idle`, `connecting`, `ready`, `lost` (the last attempt failed or its connection dropped) or `closed`. A lost connection stays lost until somebody opens it again; no call is ever repeated.
- Closing a handle does not affect the others. When the last one closes, the executor's stdin ends. A launcher that is still there ten seconds later is killed.
- All connection I/O runs on one thread, `mare-exec`. Handles and connections can be used from any thread.
- The launcher runs unconfined in its own session, without a terminal, and with exactly the environment its caller gives it.
