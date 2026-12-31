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

From a shell, `mare -c` and `mare -r <id|prefix|name>` also attach before `init.lua` loads (so nothing new runs even in an untrusted folder):

- `mare -c` attaches when there is exactly one detached worker in the current directory (or `-C <dir>`) and it holds the latest saved TUI session there (or no saved session exists in the index yet). If several detached workers are in the directory, mare names them and does not attach.
- `mare -r <id|prefix|name>` attaches when it matches a single live worker by session id, name or unique session id prefix (taking over if another terminal is attached).
- Auto-attach is skipped when stdin/stdout is not a terminal, with `TERM=dumb`, `-p`/`--json`/`--mode`/`--rpc`/`--bg`/`--fork-session`/`-c --all`, `-r -N`, a file path, a prompt argument, or options a running session cannot take over (`--model`, `--set` other than `detachable`, `--effort`, `--agent`, `--tools`, `--exclude-tools`, `--add-dir`, `--append-system-prompt`, `--session-id`, `--name`, `--max-turns`, `--permission`, `--approval-policy`, `--yolo`, `--strict-config`, `--trust`, `--no-trust`, `--approve-mcps`, `--clean`, `--no-alt-screen`, `--startuptime`, `--profile-startup`, or `-C` pointing at another directory with `-r`). When a matching worker exists, mare says which options or prompt were not applied and continues with normal startup.

Inside a TUI, `/resume` marks detached workers as `background`; detachable workers that are attached to another terminal keep `open in <name>`. Choosing one shows the normal read-only/fork lock prompt with the exact `mare bg attach` command to run from a shell (saying it is running in the background when detached, or open in another terminal where that command takes it over; nested attach is not offered). The peer registry (`mare.peers.list()`) includes `session_id` and `detachable = { attached = bool }` for these workers; the attach socket path is never published there.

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

## Reattaching from another terminal or SSH session

When you attach, the relay sends an allowlist of terminal-identity environment variables to the session:

- `TERM`, `COLORTERM`, `TERM_PROGRAM`, `TERM_PROGRAM_VERSION`, `KITTY_WINDOW_ID`, `WEZTERM_PANE`, `ALACRITTY_WINDOW_ID`, `VTE_VERSION`, `MARE_COLOR`, `NO_COLOR`, `MARE_NERD_FONT`, `MARE_WIDTH_METHOD`, `MARE_NO_TERM_PROBE`, `MARE_NO_OSC11`
- Multiplexer markers: `TMUX`, `TMUX_PANE`, `STY`, `ZELLIJ`
- Additional terminal markers: `GHOSTTY_RESOURCES_DIR`, `WEZTERM_EXECUTABLE`, `ALACRITTY_SOCKET`, `WT_SESSION`, `ITERM_SESSION_ID`, `WARP_SESSION_ID`, `KONSOLE_VERSION`, `VSCODE_INJECTION`, `LC_TERMINAL`, `TERMINAL_EMULATOR`, `NERD_FONT`
- SSH session markers: `SSH_TTY`, `SSH_CONNECTION`

Values are bounded in length (1024 bytes) and values containing control characters are ignored. Once sent, any allowlisted variable that is absent in the new terminal counts as unset instead of keeping the old terminal's value. mare re-detects color depth, `NO_COLOR`, image protocol, OSC 8 hyperlinks, notifications and bell, OSC 52 passthrough, clipboard copying (including `tmux` subprocesses using the attached client's `TMUX` and `TMUX_PANE`), browser sign-in (`/login` and MCP sign-in via `mare.env`), the tmux/screen line-end margin, width method, `bce`, paste guard and reflow row cap, and re-runs the in-band capability probe. An older relay that omits `term_env` still attaches and leaves the current settings unchanged.

This overlay is used only for mare's terminal detection. Commands run by the `bash` tool keep the worker's startup environment (plus the `bash` tool's own non-interactive defaults such as `TERM=dumb` and `NO_COLOR=1`), not the newly attached terminal's variables, except for `SSH_AUTH_SOCK`.

For SSH agent forwarding, the worker starts with `SSH_AUTH_SOCK` pointing to `<state>/agent/<pid>.sock` inside a `0700` directory owned by your user (if that directory check fails, the link is disabled with a warning). Each attach from a client that has `SSH_AUTH_SOCK` atomically retargets the symlink to that socket (refusing invalid paths and self-referential links). Attaching without `SSH_AUTH_SOCK` removes the symlink so a new client without an agent does not reuse the previous client's agent. Worker exit removes the symlink, and a stale symlink left by a killed worker with the same pid is removed at startup. The symlink sits outside `<state>/host/` and does not change what sandboxed commands can reach.

## Requirements and limits

- Whoever can connect to the socket can type into the session. The directory is only accessible to your user, and mare hides it from sandboxed commands (`fs_host_protect`), as it does the [web listener's](web.md) token. When the sandbox backend cannot do that, for example on Linux without `bubblewrap`, the session starts as an ordinary one and says so.
- A detachable session does not survive a restart of the machine. Continue it from its session file with `mare --resume` (see [Sessions](sessions.md)). With `KillUserProcesses=yes` in `logind.conf`, systemd also ends it when you log out.
- Non-terminal environment variables (such as `PATH`, `LANG` and tool settings) stay those of the process the session was started in. Terminal-identity settings and `SSH_AUTH_SOCK` follow the attached terminal (see above).
- Windows is not supported yet: the option is ignored with a notice.
