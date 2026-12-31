# Interactive interface

How the mare terminal UI works: fullscreen and inline modes, the input editor, key bindings, slash commands, file mentions, shell commands, queued messages, transcript and notifications.

By default mare runs fullscreen in the terminal's alternate screen: the conversation scrolls above an input box and status bar pinned to the bottom, and mare handles scrolling, the mouse and copying itself. With `--no-alt-screen`, or on a terminal that can't host fullscreen, it runs inline in the main screen instead: finished output (messages, tool calls, diffs) is written to your terminal's normal scrollback and only the bottom of the screen is live. See [Fullscreen and inline modes](#fullscreen-and-inline-modes). Start it with:

```sh
mare                       # new session
mare "explain this repo"   # new session, first prompt already sent
mare -c                    # continue the last session in this directory
```

## The input editor

Type a prompt and press Enter to send it.

| Key | Action |
| --- | --- |
| `Enter` | Send. A trailing `\` before Enter inserts a newline instead. |
| `Shift+Enter`, `Ctrl+J` | Insert a newline. |
| `Left` / `Right`, `Ctrl+B` / `Ctrl+F` | Move by character. |
| `Alt+Left` / `Alt+Right`, `Alt+B` / `Alt+F` | Move by word. |
| `Home` / `End`, `Ctrl+A` / `Ctrl+E` | Start / end of line. |
| `Up` / `Down`, `Ctrl+P` / `Ctrl+N` | Move between lines; at the first or last line, browse prompt history. |
| `Backspace`, `Ctrl+H`; `Delete`, `Ctrl+D` | Delete a character. `Ctrl+D` on an empty input exits. |
| `Ctrl+W`, `Alt+Backspace` | Delete the previous word. |
| `Alt+D` | Delete the next word. |
| `Ctrl+U` / `Ctrl+K` | Cut to the start / end of the line. |
| `Ctrl+Y`, `Alt+Y` | Paste the last cut text; cycle earlier cuts. |
| `Ctrl+_`, `Ctrl+7` | Undo in the input. |
| `Ctrl+G` | Edit the input in an external editor. |
| `Ctrl+R` after `Up` | Search the prompt history. |
| `Tab` | Complete a `@file`, `$skill`, or `/command`. |

Large pastes are folded into a placeholder in the input and expanded when you send. Prompt history is stored in `~/.local/state/mare/history.jsonl` (or under `$XDG_STATE_HOME/mare`). Set `prompt_history = "memory"` (or `MARE_PROMPT_HISTORY=memory`) to keep it for the current run only. `--no-session` runs never write it. Delete the file to clear it.

A plugin can show a suggestion in the empty input while the agent is idle. It is only a placeholder: it is never sent or kept in the input.

Not every terminal sends `Shift+Enter` and `Alt+Enter` distinctly. Run `/terminal-setup` to check yours and see how to fix it.

### External editor

`Ctrl+G` hands the input to an editor and puts the result back when the editor exits successfully. mare uses the `editor` option, then `$VISUAL`, then `$EDITOR` (skipping blank values), and finally the first available platform default (`vi`, `nano`, `vim` on Unix; `notepad`, `nano`, `vim`, `nvim` on Windows). The value may contain arguments, for example `code --wait`.

```lua
-- ~/.config/mare/init.lua
mare.setup { editor = "nvim" }
```

### Key bindings

The bindings below are the defaults. Press `?` on an empty input, or run `/hotkeys`, to see the live list, including your changes.

| Key | Action |
| --- | --- |
| `Esc` | Interrupt the agent. When idle, twice quickly opens the rewind picker (`/undo`). |
| `Ctrl+C` | Close a menu, clear the draft, interrupt the running work. Twice on an idle empty input exits. |
| `Ctrl+D` | Exit when the input is empty. |
| `Ctrl+O` | Toggle compact and expanded tool output and thinking. |
| `Ctrl+T` | Open the transcript view. |
| `Ctrl+S` | Send the input into the running turn (steer). |
| `Alt+Enter` | Queue the input as a follow-up (terminals with Kitty keyboard support). Terminals without it (e.g. Apple Terminal, Windows) use `Ctrl+Q`. |
| `Ctrl+V` | Paste an image from the clipboard. On Windows the key is `Alt+V`. |
| `Ctrl+B` | Move the agent's running `bash` tool command to the background (does not apply to user `!cmd` shell-mode commands, which are cancelled with `Esc`); with nothing running, cursor left. |
| `Ctrl+L` | Redraw the screen. |
| `Ctrl+Z` | Suspend mare (`fg` resumes it). In a [detachable session](background.md), the default binding runs `detach`, which releases the terminal and keeps running. Not available on Windows. |
| `Alt+S` | Select mode: drag with the mouse to select text in the live area; releasing copies. |
| `?` | List all key bindings (on an empty input). |

Rebind any of these with `mare.keymap.set`; see [Keymaps](../configure/keymaps.md).

## Slash commands

Type `/` at the start of the input to open the command list, then pick with the arrow keys and `Tab` or `Enter`. `/help` lists every command, `/commands` opens a browsable list that runs the one you pick, and `/skills` does the same for [skills](context.md).

| Group | Commands |
| --- | --- |
| Session | `/new` (`/clear`), `/resume` (`/sessions`), `/name`, `/undo`, `/rewind`, `/fork`, `/clone`, `/tree`, `/compact`, `/export`, `/copy`, `/delete`, `/archive` |
| Model | `/model`, `/effort`, `/fast`, `/login`, `/logout` |
| Context | `/init`, `/memory`, `/context`, `/add-dir` |
| Safety | `/permission` (`/permissions`), `/yolo`, `/approval` |
| Inspect | `/status`, `/usage`, `/diff`, `/jobs`, `/mcp`, `/doctor`, `/config`, `/debug` |
| Interface | `/theme`, `/language`, `/statusline`, `/hotkeys`, `/terminal-setup`, `/show-reasoning`, `/notifications` |
| Other | `/btw`, `/reload`, `/plugins`, `/exit` (`/quit`) |

The command list depends on which plugins are enabled, so use `/help` for the authoritative list in your install. The full reference is in [Slash commands](../reference/slash-commands.md).

You can add your own short names with `mare.command.alias("m", "model")` in `init.lua`.

## File mentions

Type `@` and start a path. `Tab` completes it with a fuzzy match over the files under the working directory and any directory added with `/add-dir`.

```text
review @src/main.rs and compare it with @"docs/old design.md"
```

On send, mare attaches the contents of each mentioned file to your message. Paths with spaces use `@"..."`. A directory is attached as a listing. A reference that cannot be attached is not dropped silently: the message gets a one-line note saying why (missing, binary, too large, denied) and pointing at the `read` tool. Limits are 100 KiB per file and 256 KiB per message; both are options of the `file-ref` plugin (`max_bytes`, `max_total_bytes`).

```lua
mare.plugin("file-ref", { max_bytes = 200 * 1024 })
```

## Shell commands

Type `!` on an empty input to enter shell mode, then a command:

```text
!git status           runs the command; command and output go into the context
!!cat .env.example    runs the command; the output is shown but not added to the context
```

The command uses the same configured shell program and prelude as the agent's `bash` tool, and inherits the `bash` tool's `env_include` and `env_exclude` filtering policy, though it is a separate process and does not share the agent shell's state (working directory, exported variables). `Esc` or `Ctrl+C` aborts it. Backspace on an empty shell prompt leaves shell mode. If the agent is busy, the output is delivered after the current tool results, like a steering message. The model sees at most 2000 lines or 50 KiB of the output (the middle is cut).

Shell commands you type do not go through the approval prompt; they are your commands. See [Permissions](permissions.md) for what the policy covers.

## Working while the agent runs

You can keep typing while the agent works.

- `Enter` queues your message. It appears above the input until the agent takes it, then becomes a normal user message.
- `Ctrl+S` steers: the text is injected into the running turn and delivered after the current tool calls finish.
- `Alt+Enter` queues the message as a follow-up, the same as `Enter` while busy.
- With an empty input, `Up` selects a queued message; `Up` and `Down` move between them, `Enter` loads the selected one into the input to edit it, `Delete` removes it and `Esc` leaves the selection.
- `Enter` on an empty input while messages are queued opens a menu: steer now, interrupt and send, or keep queued.
- `Esc` interrupts the turn. `Esc` twice on an idle, empty input opens the `/undo` picker. Pressing `Esc` while a `!cmd` runs aborts only that command.

`/btw <question>` asks a side question that is answered in a widget above the editor and not added to the conversation.

## Fullscreen and inline modes

`terminal.alternate_screen` picks the mode:

| Value | Mode |
| --- | --- |
| `"auto"` (default) | Fullscreen, except inline when `TERM=dumb` or in Warp (`TERM_PROGRAM=WarpTerminal`). |
| `"always"` | Always fullscreen. |
| `"never"` | Always inline. |

`mare --no-alt-screen` runs inline for one session; to make it permanent, set `mare.o.terminal.alternate_screen = "never"` in `init.lua`.

`/tui fullscreen` and `/tui inline` switch the running TUI, also in the middle of a turn; `/tui` alone goes to the other mode. The choice is for this session and is not saved. `/tui inline` writes the conversation below what your terminal already shows and clears nothing, whatever `terminal.reflow.mode` says; it writes at most `terminal.reflow.max_rows` rows, the latest ones. Close the transcript view (`Ctrl+T`) before you switch.

### Fullscreen

| Key | Action |
| --- | --- |
| `PageUp` / `PageDown`, `Shift+PageUp` / `Shift+PageDown` | Scroll the conversation a page. |
| `Ctrl+Home` / `Ctrl+End`, `Alt+<` / `Alt+>` | Top / bottom. |
| `Ctrl+Up` / `Ctrl+Down`, `Ctrl+Shift+Up` / `Ctrl+Shift+Down` | Jump to the previous / next prompt. |
| `F4` | Focus tool and thinking blocks (`Up`/`Down` or `Tab`/`Shift+Tab` move, `Enter`/`Space` toggle, `Esc`/`F4` leave; any other key types in the editor). |

Code lines wider than the window wrap onto the next row instead of being cut. The last column is reserved for a scrollbar thumb whenever the conversation is taller than the viewport; drag the thumb, or press anywhere on the track to centre it there. The mouse wheel scrolls the conversation. Drag with the left button to select text; releasing copies it to the clipboard (through OSC 52 over SSH). A line the screen wraps is copied as one line. Dragging onto the conversation's top or bottom row scrolls it, and the wheel scrolls it while you hold the button, so a selection can span more than one screen. While you are scrolled up, new output does not move the view, and a pill on the bottom row (`↓ Back to bottom`, or `↓ New output` once something new arrived) shows that you are not following it; click it or press `Ctrl+End` to jump back to the bottom.

Click the first row of a tool call or a thinking block to open just that block, and click it again to close it; the row you clicked stays where it is. A block keeps your choice until the next `Ctrl+O`, which sets every block again. The other rows of a block do not react to clicks, so selecting text never opens or closes one. Inline mode has no per-block choice.

Quitting restores the terminal as it was before mare started, so the conversation is not left in its scrollback; mare prints only the command to resume the session (`mare -r <id>`). Reopen it with that command or `mare -c`, or run `/export` before quitting to keep a Markdown copy. To leave the conversation in the terminal, run `/tui inline` before you quit.

### Inline

Finished output goes to the terminal's scrollback, so you scroll, search and copy with the terminal's own tools; the mouse belongs to the terminal until `Alt+S` turns on select mode. When the terminal width changes, mare re-renders what it has written at the new width. `terminal.reflow` controls how:

| `mode` | Behaviour |
| --- | --- |
| `"auto"` (default) | Clear the scrollback and replay the conversation when it fits within `max_rows`; when it is longer, redraw only the visible screen and leave older scrollback as it was. |
| `"full"` | Always clear the scrollback and replay up to `max_rows` rows. |
| `"preserve"` | Never clear the scrollback; redraw only the visible screen. |

`max_rows` caps the replayed rows: `0` is unlimited, and when unset mare uses a per-terminal default that matches the terminal's own scrollback size (1000 rows when unknown). `Ctrl+O` and `/show-reasoning` change how blocks already written look, so they always clear and replay, whatever `mode` says.

## Transcript view

`Ctrl+T` opens the transcript shown in the TUI in an overlay with tool output and thinking expanded. A resumed session replays only its last 30 messages; `/earlier` shows 30 more each time, in the main view and in this overlay. Keys follow `less` and Vim:

| Key | Action |
| --- | --- |
| `j` / `Down`, `k` / `Up` | Scroll a line. |
| `Space`, `f`, `PageDown`; `b`, `PageUp` | Scroll a page. |
| `g` / `Home`, `G` / `End` | Top / bottom. |
| `←` / `h` / `Ctrl+Up`, `→` / `l` / `Ctrl+Down` | Previous / next prompt. |
| `/`, `n`, `N` | Search, next match, previous match. |
| `y` | Copy the message at the reading position. |
| `q`, `Ctrl+T` | Close. |
| `Esc`, `Ctrl+C` | Clear the search, then close. |

`Ctrl+O` toggles compact and expanded tool output and thinking in place across both committed scrollback and live blocks. In fullscreen it also drops the choices you made for single blocks by clicking them.

## Math

TeX between `$…$` or `\(…\)` in an answer is drawn as Unicode: `$\alpha^2 + \frac{a}{b}$` shows as α² + a/b. Display math, `$$…$$` or `\[…\]`, gets an indented row of its own; it must stand alone on its lines and hold no blank line. Greek letters, operators, arrows, superscripts and subscripts, `\frac`, `\sqrt`, `\mathbb`, `\mathcal`, `\mathbf`, `\text` and `\left`/`\right` are supported. An expression with anything else, or longer than 4096 bytes, shows its source as code. Dollar signs that are not math, such as `$5$`, `$PATH$`, `$x$y` or a `$$` inside a sentence, stay as written.

`/copy` and `y` in the transcript view copy the TeX source; a mouse selection copies what is on screen. Turn this off with `markdown = { math = false }` in [`mare.setup`](../configure/ui.md#other-appearance-options).

## Images

`Ctrl+V` (`Alt+V` on Windows) attaches an image from the clipboard to the next message. On terminals with an image protocol (Kitty, iTerm2, sixel) pasted images and images returned by tools are drawn inline; elsewhere the transcript shows `[image]`. Disable inline drawing or change the size with the `images` plugin options `user`, `read`, `tools`, `max_rows` and `max_cols`.

## Status line

The bar under the input shows the permission mode, model and effort, the model's speed when it is not the standard one, a context gauge, the working directory, the git branch and its pull request (through `gh`), changed files, cost and quota. `/statusline` toggles segments and saves the choice in `state.json`. To run your own command instead, give it a JSON object on stdin and show its first output line:

```lua
mare.plugin("statusline", { command = "~/bin/sl" })
```

See [UI](../configure/ui.md) for layouts and themes.

## Notifications

When a turn that took at least five seconds finishes, or mare is waiting for you (a question or an approval), it sends a terminal notification while the terminal is unfocused: OSC 9, 777 or 99 on a terminal known to show it, and a bell on any other terminal. Tune it with the `notify` plugin:

```lua
mare.plugin("notify", { min_turn_ms = 10000, only_unfocused = true })
-- or run a program with a JSON event on stdin:
mare.plugin("notify", { cmd = { "notify-send-mare" } })
```

`cmd` also runs in headless and RPC modes. Set `enabled = false` to turn the plugin off.
