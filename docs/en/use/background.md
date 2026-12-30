# Detachable sessions

An ordinary interactive session belongs to the terminal it was started in: closing the window or losing the SSH connection ends it. A detachable session runs in its own process with its own terminal. When yours goes away, the session keeps running, and you can show it again in another terminal. This is available on Linux and macOS.

## Starting one

```sh
mare --set detachable=true
MARE_DETACHABLE=1 mare
```

The session is started before `init.lua` is read, so the option cannot be set there. To make every interactive session detachable, export `MARE_DETACHABLE=1` in your shell profile. Runs without a TUI (`mare -p`, `--rpc`, `--acp`, `TERM=dumb`, piped input or output) ignore the option.

## Leaving and coming back

Close the terminal, lose the connection, or press `Ctrl+Z` (in a detachable session the default binding runs the `detach` action; any key bound to `suspend` also releases the terminal here instead of stopping the process). The session prints how to come back when it still can:

```text
Detached. Reattach: mare bg attach myproject-a1b2
```

Every detachable session has a name: `peer.name` if set, otherwise `<directory>-<4 hex>` (the same name used by the peer registry). The initial launcher relay prints the pid if it detached before the session name was chosen; later attaches print the name.

`mare bg attach [TARGET]` shows the session in the current terminal, with its transcript and whatever it is waiting for. `TARGET` may be the session's pid, name, session id or a unique session id prefix. When `TARGET` is omitted, it attaches to the only detached session in the current directory, or prints the session list and exits with `2`.

A new attach takes over from an already attached terminal: the previous relay restores its terminal, prints `Detached: attached from another terminal` with the reattach command, and exits `0`. A session still refuses to be attached inside itself.

## Listing and stopping sessions

```sh
mare bg                 # same as: mare bg list
mare bg list [--json]   # list running detachable sessions (NAME, PID, STATUS, ATTACHED, CWD, SESSION)
mare bg stop <TARGET>   # ask a session to shut down gracefully over its socket
```

Queries are answered from a snapshot maintained outside the Lua thread, so `mare bg list` and `mare bg attach` still respond while Lua is busy. Listing removes stale sockets whose process is gone. `mare bg stop` never signals a process by pid; it sends a stop request over the socket and waits up to 30 seconds for the worker to exit, printing the pid if it does not stop in time.

| Command | Exit code | Meaning |
|---|---|---|
| `mare bg attach` | the session's own | The session ended while you were attached. |
| `mare bg attach` | `0` | You left or another terminal took over; the session keeps running. |
| `mare bg attach` | `1` | The connection was lost, the session ended unexpectedly, or the session refused it. |
| `mare bg attach` | `2` | No matching session, an ambiguous target, no unique detached session in this directory, self-attach, or this is not a usable terminal. |
| `mare bg` / `mare bg list` | `0` | Listed running detachable sessions. |
| `mare bg stop` | `0` | The session shut down cleanly. |
| `mare bg stop` | `1` | Timed out after 30 seconds, connection lost, or refused. |
| `mare bg stop` | `2` | No matching session, or an ambiguous target. |

## What keeps running

Everything the process does: the current turn, tool commands, background jobs and subagents. A question such as a permission prompt stays open until you come back and answer it. Quitting the session (`Ctrl+D`, `/quit`) ends it as usual, whether it is detachable or not.

`$EDITOR` started from the input box keeps running too, and has the terminal again after an attach.

## Requirements and limits

- Whoever can connect to the socket can type into the session. The directory is only accessible to your user, and mare hides it from sandboxed commands (`fs_host_protect`), as it does the [web listener's](web.md) token. When the sandbox backend cannot do that, for example on Linux without `bubblewrap`, the session starts as an ordinary one and says so.
- A detachable session does not survive a restart of the machine. Continue it from its session file with `mare --resume` (see [Sessions](sessions.md)). With `KillUserProcesses=yes` in `logind.conf`, systemd also ends it when you log out.
- Settings that come from the environment, such as `TERM` and `SSH_AUTH_SOCK`, stay those of the terminal the session was started in. Attach from the same kind of terminal.
- Windows is not supported yet: the option is ignored with a notice.
