# Detachable sessions

An ordinary interactive session belongs to the terminal it was started in: closing the window or losing the SSH connection ends it. A detachable session runs in its own process with its own terminal. When yours goes away, the session keeps running, and you can show it again in another terminal. This is available on Linux and macOS.

## Starting one

```sh
mare --set detachable=true
MARE_DETACHABLE=1 mare
```

The session is started before `init.lua` is read, so the option cannot be set there. To make every interactive session detachable, export `MARE_DETACHABLE=1` in your shell profile. Runs without a TUI (`mare -p`, `--rpc`, `--acp`, `TERM=dumb`, piped input or output) ignore the option.

## Starting in the background

```sh
mare --bg
mare --bg "refactor the parser"
mare --bg -- -prompt-starting-with-a-dash
```

`mare --bg [PROMPT]` implies `detachable`, starts the session without attaching to it, prints the session name on the first line and `mare bg attach <name>` on the second, and exits `0`. It works even when stdin or stdout is a pipe (stdin is not read as a prompt).

Because nobody watches the terminal while a background session starts, `mare --bg` resolves folder trust before spawning (without loading `init.lua`). If trust for the directory is still undecided, it exits `2` without starting a worker or modifying `trust.json`, and points you at `mare trust`, running `mare` there once, or passing `--trust` or `--no-trust`. A directory already saved as not trusted starts untrusted, just like in the TUI.

If the worker fails before opening its own terminal, its stderr is printed and `mare --bg` exits `1`. If it exits after that without anyone ever attaching, up to 1 MiB of its screen output is written to `<state>/log/bg-<pid>.out` (mode `0600`; the 10 newest files are kept), and `mare --bg` names that file and exits `1`. Pressing `Ctrl+C` while `mare --bg` waits exits the launcher and leaves the worker starting in the background; find it with `mare bg list` or stop it with `mare bg stop`.

`--bg` cannot be combined with `-p`/`--print`, `--json`, `--mode`, `--rpc`, `--stream-deltas`, `--output-schema`, `--timeout`, `--web`, `--web-listen`, `--no-web-ui`, `--profile-startup`, subcommands, or the `--resume` picker without a value. If the launching shell has `TERM=dumb`, the worker starts with `TERM=xterm-256color` on its own terminal so it is ready for a later attach. On Windows it exits `2` with the same "not available on Windows yet" message as `mare bg`.

## Leaving and coming back

Close the terminal, lose the connection, press `Ctrl+Z`, or type `/detach` (in a detachable session the default binding of `Ctrl+Z` runs the `detach` action; any key bound to `suspend` also releases the terminal here instead of stopping the process). The session prints how to come back when it still can:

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
| `mare --bg` | `0` | Started in the background; stdout prints the name and `mare bg attach <name>`. |
| `mare --bg` | `1` | Failed to start (stderr gives the reason, or names `<state>/log/bg-<pid>.out`). |
| `mare --bg` | `2` | Invalid arguments, undecided folder trust, or Windows. |
| `mare bg attach` | the session's own | The session ended while you were attached. |
| `mare bg attach` | `0` | You left or another terminal took over; the session keeps running. |
| `mare bg attach` | `1` | The connection was lost, the session ended unexpectedly, or the session refused it. |
| `mare bg attach` | `2` | No matching session, an ambiguous target, no unique detached session in this directory, self-attach, or this is not a usable terminal. |
| `mare bg` / `mare bg list` | `0` | Listed running detachable sessions. |
| `mare bg stop` | `0` | The session shut down cleanly. |
| `mare bg stop` | `1` | Timed out after 30 seconds, connection lost, or refused. |
| `mare bg stop` | `2` | No matching session, or an ambiguous target. |

## What keeps running

Everything the process does: the current turn, tool commands, background jobs and subagents. A question such as a permission prompt stays open until you come back and answer it. Quitting a detachable session (`Ctrl+D`, `/quit`) while work is still running asks whether to keep it running in the background, to stop the work and quit, or to stay. With nothing running, the session ends as usual.

`$EDITOR` started from the input box keeps running too, and has the terminal again after an attach.

A view-only [web listener](web.md) started with `--web`, `webserver.enabled = true`, or `/web on` runs inside the session process and stays up while the terminal is detached.

## Requirements and limits

- Whoever can connect to the socket can type into the session. The directory is only accessible to your user, and mare hides it from sandboxed commands (`fs_host_protect`), as it does the [web listener's](web.md) token. When the sandbox backend cannot do that, for example on Linux without `bubblewrap`, the session starts as an ordinary one and says so.
- A detachable session does not survive a restart of the machine. Continue it from its session file with `mare --resume` (see [Sessions](sessions.md)). With `KillUserProcesses=yes` in `logind.conf`, systemd also ends it when you log out.
- Settings that come from the environment, such as `TERM` and `SSH_AUTH_SOCK`, stay those of the terminal the session was started in. Attach from the same kind of terminal.
- Windows is not supported yet: the option is ignored with a notice.
