# Detachable sessions

An ordinary interactive session belongs to the terminal it was started in: closing the window or losing the SSH connection ends it. A detachable session runs in its own process with its own terminal. When yours goes away, the session keeps running, and you can show it again in another terminal. This is available on Linux and macOS.

## Starting one

```sh
mare --set detachable=true
MARE_DETACHABLE=1 mare
```

The session is started before `init.lua` is read, so the option cannot be set there. To make every interactive session detachable, export `MARE_DETACHABLE=1` in your shell profile. Runs without a TUI (`mare -p`, `--rpc`, `--acp`, `TERM=dumb`, piped input or output) ignore the option.

## Leaving and coming back

Close the terminal, lose the connection, or press `Ctrl+Z` (the `suspend` action, which releases the terminal here instead of stopping the process). The session prints how to come back when it still can:

```text
Detached. Reattach: mare bg attach 48213
```

`mare bg attach <pid>` shows the session in the current terminal, with its transcript and whatever it is waiting for. The number is the session's process id; it is also the name of its socket in `~/.local/state/mare/attach/`. One terminal can be attached at a time, and a session refuses to be attached inside itself.

| Exit code of `mare bg attach` | Meaning |
|---|---|
| the session's own | The session ended while you were attached. |
| `0` | You left; the session keeps running. |
| `1` | The connection was lost, the session ended unexpectedly, or the session refused it. |
| `2` | There is no such session, or this is not a usable terminal. |

## What keeps running

Everything the process does: the current turn, tool commands, background jobs and subagents. A question such as a permission prompt stays open until you come back and answer it. Quitting the session (`Ctrl+D`, `/quit`) ends it as usual, whether it is detachable or not.

`$EDITOR` started from the input box keeps running too, and has the terminal again after an attach.

## Requirements and limits

- Whoever can connect to the socket can type into the session. The directory is only accessible to your user, and mare hides it from sandboxed commands (`fs_host_protect`), as it does the [web listener's](web.md) token. When the sandbox backend cannot do that, for example on Linux without `bubblewrap`, the session starts as an ordinary one and says so.
- A detachable session does not survive a restart of the machine. Continue it from its session file with `mare --resume` (see [Sessions](sessions.md)). With `KillUserProcesses=yes` in `logind.conf`, systemd also ends it when you log out.
- Settings that come from the environment, such as `TERM` and `SSH_AUTH_SOCK`, stay those of the terminal the session was started in. Attach from the same kind of terminal.
- Windows is not supported yet: the option is ignored with a notice.
