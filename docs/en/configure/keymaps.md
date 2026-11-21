# Key bindings

Bind and remove keys with mare.keymap: key notation, contexts and conditions, the keys shorthand, Lua actions and the default bindings.

## Bind a key

`mare.keymap.set(context, key, action, opts)` binds `key` in `context` to an action. The action is the name of a built-in action, the name of a Lua action, or a Lua function.

```lua
-- ~/.config/mare/init.lua
mare.keymap.set("editor", "<C-o>", "transcript", { desc = "open the transcript" })

mare.keymap.set("editor", "<M-n>", function()
  ui.notify("hello from a key")
end, { desc = "say hello" })
```

`opts` accepts:

| Field | Meaning |
|---|---|
| `desc` | Text shown in `/hotkeys` and the `?` help. |
| `unique` | When `true`, raise an error if the key is already bound in that context. Ignored for `false`. |
| `when` | A predicate or a list of predicates. The binding takes the key only while all hold. An unbinding (`false`) cannot have a condition. |

`set` returns a handle. `handle:remove()` undoes that binding.

Bindings stack per key: plugin bindings come below user `init.lua` bindings, which come below project `.mare/init.lua` bindings, regardless of load order. Within a layer, bindings keep their registration order (and lookup tries the topmost matching entry). Removing one brings the one below back, and the editor's own handling sits at the bottom.

## Key notation

These spellings are all the same key, and `<C-t>`, `C-t`, `Ctrl+T` and `ctrl+t` normalise to `ctrl+t`:

| You write | Meaning |
|---|---|
| `<C-t>`, `ctrl+t`, `C-t` | Ctrl+T |
| `<M-CR>`, `alt+enter` | Alt+Enter |
| `<S-Tab>`, `shift+tab` | Shift+Tab |
| `<Esc>`, `<Space>`, `<Up>`, `<F5>` | Escape, Space, Up, F5 |

Modifiers: `ctrl` (`c`, `control`), `alt` (`m`, `meta`, `opt`, `option`), `shift` (`s`), `super` (`cmd`, `command`, `win`). Named keys: `esc`, `enter` (`return`, `cr`), `tab`, `backspace` (`bs`), `delete` (`del`), `insert`, `up`, `down`, `left`, `right`, `home`, `end`, `pageup` (`pgup`), `pagedown` (`pgdn`), `space`, `f1` to `f12`. A single character is itself.

A key sequence is several keys in one string: `"<C-x>g"`, `"<C-x> g"` and `"ctrl+x g"` are the same. After the first key mare shows the continuations. Sequences work in `editor`, `transcript`, and their subcontexts.

```lua
mare.keymap.set("editor", "<C-x>t", "transcript", { desc = "transcript (chord)" })
```

Which keys reach mare at all depends on your terminal. `mare doctor` explains known conflicts such as Alt+Enter in Windows Terminal, and the `key_conflicts` and `terminal_caps` options in [Options](options.md) extend what mare knows.

## Contexts

Keys are resolved along a context lookup chain determined by focus and state:

| Context | Lookup chain | Where it applies |
|---|---|---|
| `global` | `global` | Shared non-modal fallback for `editor` and `transcript`. |
| `text` | `text` | Line-editing context shared by text inputs (`editor`, `input`). |
| `editor` | `editor` → `text` → `global` | The prompt input. |
| `editor.completion`, `editor.queue`, `editor.history`, `editor.selection` | subcontext → `editor` → `text` → `global` | Active while completion is open, queue selection/editing is active, history is being browsed, or mouse selection is active. |
| `input` | `input` → `text` | The `mare.ui.input` text dialog (falls back to `text` for line-editing keys). |
| `transcript` | `transcript` → `global` | The transcript overlay (`Ctrl+T`) and views that plugins open, such as a sub-agent's view. |
| `transcript.search` | `transcript.search` → `transcript` → `global` | Active while typing a `/` search in the transcript (printable keys append to the query before `transcript` and `global`). |
| `select` | `select` | Selection dialogs (`mare.ui.select`); sequences are allowed. |
| `select.vim` | `select.vim` → `select` | Active in a selection dialog opened with `vim = true` while not searching. |
| `select.search` | `select.search` → `select` | Active while typing a `/` search filter in a selection dialog (printable keys append to the filter before `select`). |
| `confirm` | `confirm` | Confirmation dialogs (`mare.ui.confirm`). |
| `help` | `help` | Key help modals (`?`). |
| `info` | `info` | Scrollable info overlays (`mare.ui.overlay`). |

Printable rule: when a chain includes `text` and the key is a printable character without `Ctrl` or `Alt`, lookup stops after `text` so `global` bindings never steal typed text.

`context` may also be a list: `mare.keymap.set({ "editor", "transcript" }, "<F2>", "redraw")`. Plugins can declare subcontexts with `mare.keymap.context(name, { parent })` (where `name` is `parent .. "." .. seg` with `seg` matching `^[a-z][a-z0-9_-]*$`); `handle:remove()` removes the subcontext, its descendants, and all bindings in them. Any unknown context name is an error. The install screen and startup error screen do not use the keymap.

## Reserved key

`Ctrl+C` is reserved by the core and cannot be bound or unbound. It acts on the topmost focus:

| Focus | Effect |
|---|---|
| Modal | Close it with reason `interrupted`; Esc and other ordinary dismissals give `cancelled`. |
| Pending prefix or completion | Cancel the prefix or close the completion menu. |
| Transcript or plugin view | Cancel a search being typed; otherwise close the view. |
| Input | Copy a selection, clear a draft, interrupt work, or exit on a second press. |

## Conditions

`when` lets one key do different things. The predicates are fixed; plugins cannot add more. Prefix a name with `!` to negate it.

| Predicate | True when |
|---|---|
| `editor_empty` | The input has no text. |
| `completion_open` | The completion menu is open. |
| `paste_burst` | A fast run of keys is being treated as a paste. |
| `working` | The agent is running. |

```lua
-- F6 queues a follow-up, but only while the agent is busy
mare.keymap.set("editor", "<F6>", "follow-up", { when = "working" })

-- "?" opens the key help only on an empty input
mare.keymap.set("editor", "?", "keymap-help", { when = { "editor_empty", "!completion_open" } })
```

## Actions

A string action is looked up in this order: a core action, then a named Lua action. An unregistered action passes the key to the next binding or the editor. Core actions declare the contexts they support; binding a core action in an unsupported context is an error. `mare.keymap.actions()` lists registered core and Lua actions.

Core actions in the `editor` context:

| Action | Does |
|---|---|
| `interrupt` | Close completion, or stop the running work. Twice when idle: the rewind picker. |
| `quit-if-empty` | Quit when the input is empty. |
| `quit` | Quit. |
| `transcript` | Open the transcript overlay. |
| `toggle-expand` | Switch tool output between compact and expanded. |
| `steer` | Send the input into the running turn. |
| `follow-up` | Queue the input to run after the current turn. |
| `history-search` | Search the input history. |
| `external-editor` | Edit the input in your editor. |
| `paste-image` | Paste an image from the clipboard. |
| `complete` | Complete `@file` or `/command`. |
| `newline` | Insert a newline. |
| `redraw` | Redraw the screen. |
| `suspend` | Suspend mare (not on Windows). |
| `select-mode` | Select text in the live area with the mouse. |
| `keymap-help` | Open the searchable list of all bindings. |
| `editor.submit` | Send the input (insert a newline when preceded by `\`). |

In the `text` context (shared by `editor` and `input`), the line-editing actions are `text.newline`, `text.left`, `text.right`, `text.word_left`, `text.word_right`, `text.line_start`, `text.line_end`, `text.up`, `text.down`, `text.delete_back`, `text.delete_word_back`, `text.delete_forward`, `text.delete_word_forward`, `text.kill_line_start`, `text.kill_line_end`, `text.yank`, `text.yank_pop`, and `text.undo`.

In the `input` context, the dialog actions are `input.accept` (confirm the dialog text) and `input.cancel` (dismiss with `cancelled`).

In the `transcript` context the actions are `view.close`, `view.back`, `view.up`, `view.down`, `view.page_up`, `view.page_down`, `view.top`, `view.bottom`, `view.search`, `view.copy`, `view.next_match` and `view.prev_match`.

In modal contexts the actions and their default keys (registered by `keymap-default`) are:
- `select` (`select.vim` adds `k`/`j`/`g`/`<S-g>`/`l`/`h`): `select.up` (`<Up>`), `select.down` (`<Down>`), `select.page_up` (`<PageUp>`), `select.page_down` (`<PageDown>`), `select.top` (`<Home>`), `select.bottom` (`<End>`), `select.accept` (`<CR>`), `select.back` (`<Esc>`), `select.search` (`/`), `select.tab_next` (`<Tab>`, `<Right>`, `]`), `select.tab_prev` (`<S-Tab>`, `<Left>`, `[`), `select.help` (`?`), `select.preview_up`/`down`/`page_up`/`page_down`/`top`/`bottom` (`<S-Up>`/`<S-Down>`/`<S-PageUp>`/`<S-PageDown>`/`<S-Home>`/`<S-End>`), `select.body_up`/`down`/`page_up`/`page_down`/`top`/`bottom` (`<C-Up>`/`<C-Down>`/`<C-PageUp>`/`<C-PageDown>`/`<C-Home>`/`<C-End>`).
- `confirm`: `confirm.yes` (`y`, `<S-y>`), `confirm.no` (`n`, `<S-n>`), `confirm.toggle` (`<Left>`, `<Right>`, `<Tab>`, `<S-Tab>`, `h`, `l`), `confirm.accept` (`<CR>`), `confirm.cancel` (`<Esc>`, `q`), `confirm.scroll_up`/`scroll_down`/`page_up`/`page_down`/`top`/`bottom` (`<Up>`/`k`, `<Down>`/`j`, `<PageUp>`, `<PageDown>`, `<Home>`, `<End>`).
- `help`: `help.up` (`<Up>`), `help.down` (`<Down>`), `help.accept` (`<CR>`), `help.cancel` (`<Esc>`).
- `info`: `info.up` (`<Up>`, `k`), `info.down` (`<Down>`, `j`), `info.page_up` (`<PageUp>`), `info.page_down` (`<PageDown>`, `<Space>`), `info.top` (`<Home>`), `info.bottom` (`<End>`).

Plugins add more. The built-in `copy` plugin defines `copy.last` with no default key; the `agents` plugin defines `agents`, `agents.back`, `agents.prev` and `agents.next`.

```lua
mare.keymap.set("editor", "<M-c>", "copy.last", { desc = "copy the last response" })
```

### Lua actions

`mare.keymap.action(name, fn, opts)` registers a named action, so users can rebind it by name and hints can find its keys. `fn(ev)` receives `{ key, context }`. It runs at once, up to its first yield, so decide before waiting on anything. Returning exactly `false` declines: the key goes on to the binding below, then along the chain to the editor. Any other result takes the key.

`opts.keys` declares default keys by context: a key string, a record such as `{ key = "<F5>", when = "working" }`, or a list of strings and records. A single record needs a string `key`; an empty table declares no keys. Removing the action also removes its default bindings.

```lua
mare.keymap.action("greet", function(ev)
  if ev.context ~= "editor" then return false end   -- decline: the key falls through
  ui.notify("pressed " .. ev.key)
end, { desc = "show the key that ran this action" })

mare.keymap.set("editor", "<M-d>", "greet")
```

A function you pass directly to `set` behaves the same way.

## The keys shorthand

`mare.setup { keys = { ... } }` binds editor keys from a table. A value of `false` or `"none"` masks bindings registered earlier at the plugin layer (such as `keymap-default` or `commands`); to mask a plugin loaded later, use `mare.keymap.set` in `init.lua`.

```lua
mare.setup {
  keys = {
    ["<C-o>"] = "transcript",
    ["<M-p>"] = false,          -- free Alt+P (the model picker's default key)
  },
}
```

Writing one key two ways with different actions (`"<C-o>"` and `"ctrl+o"`) is an error and neither is bound. Use `mare.keymap.set` when you need a context other than `editor`, `when`, or a function.

## Remove and inspect bindings

| Call | Does |
|---|---|
| `mare.keymap.set(context, key, false)` | Mask bindings for the key in this context at the caller's layer and all contexts after it in the chain. Remove the returned handle to lift the mask. |
| `mare.keymap.del(context, key)` | Remove the newest binding of `key` in `context` in the caller's own layer. The one below comes back. |
| `mare.keymap.context(name, { parent })` | Declare a plugin subcontext under `parent`; `handle:remove()` deletes it, its descendants, and their bindings. |
| `mare.keymap.remove(handle)` | Remove the binding a `set` call returned. |
| `mare.keymap.list()` | The top binding of each unmasked key in each context, as `{ key, context, desc, action, when }`. |
| `mare.keymap.hint(action, context)` | The keys that can trigger `action` with focus at `context` (project > user > runtime, then binding order). |
| `mare.keymap.actions()` | Registered core and Lua actions (`{ name, desc, contexts, core, essential }`). |

```lua
mare.keymap.set("editor", "<C-z>", false) -- disable suspend
```

`/hotkeys` shows the same list in the TUI. Press `?` on an empty input for a searchable list. Bindings made in `init.lua` are dropped and made again on `/reload config`.

If an essential action (`editor.submit`, `input.accept`, `input.cancel`) is left without any key (for example with `keymap-default` disabled or an explicit unbind), `/hotkeys` lists it under `No key` and `mare doctor` prints a warning instead of restoring a default key silently.

## Default bindings

Core action defaults come from the built-in `keymap-default` plugin. `mare.plugin("keymap-default", { enabled = false })` disables all of them; bindings registered by other plugins remain, and the reserved `Ctrl+C` keeps working.

Editor context:

| Key | Action |
|---|---|
| `Enter` | `editor.submit` |
| `Esc` | `interrupt` |
| `Ctrl+D` | `quit-if-empty` |
| `Ctrl+O` | `toggle-expand` |
| `Ctrl+T` | `transcript` |
| `Ctrl+S` | `steer` |
| `Alt+Enter` (also `Ctrl+Q` on Windows) | `follow-up` |
| `Ctrl+R` | Review viewer from the `review` plugin. `history-search` is below it. |
| `Ctrl+G` | `external-editor` |
| `Ctrl+V` (`Alt+V` on Windows) | `paste-image` |
| `Tab` | `complete` |
| `Ctrl+L` | `redraw` |
| `Ctrl+Z` | `suspend` |
| `Ctrl+B` | The `tools` plugin's `background` action while a command runs; otherwise cursor left |
| `Alt+S` | `select-mode` |
| `?` | `keymap-help`, only on an empty input |
| `Left` | Open the sub-agents list, only on an empty input (`agents` plugin) |
| `Alt+P` | Model picker (`commands` plugin option `model_picker_key`) |
| `Alt+M` | Next favourite model (`model_cycle_key`) |
| `Alt+,` and `Alt+.` | Lower and raise the reasoning effort (`effort_down_key`, `effort_up_key`) |

Text context (`editor` and `input`):

| Key | Action |
|---|---|
| `Shift+Enter`, `Alt+Enter`, `Ctrl+J` | `text.newline` |
| `Left`, `Ctrl+B` / `Right`, `Ctrl+F` | `text.left` / `text.right` |
| `Ctrl+Left`, `Alt+Left`, `Alt+B` / `Ctrl+Right`, `Alt+Right`, `Alt+F` | `text.word_left` / `text.word_right` |
| `Home`, `Ctrl+A` / `End`, `Ctrl+E` | `text.line_start` / `text.line_end` |
| `Up`, `Ctrl+P` / `Down`, `Ctrl+N` | `text.up` / `text.down` |
| `Backspace`, `Ctrl+H` / `Ctrl+Backspace`, `Alt+Backspace`, `Ctrl+W` | `text.delete_back` / `text.delete_word_back` |
| `Delete`, `Ctrl+D` / `Ctrl+Delete`, `Alt+Delete`, `Alt+D` | `text.delete_forward` / `text.delete_word_forward` |
| `Ctrl+U` / `Ctrl+K` | `text.kill_line_start` / `text.kill_line_end` |
| `Ctrl+Y` / `Alt+Y` | `text.yank` / `text.yank_pop` |
| `Ctrl+Z`, `Ctrl+_` | `text.undo` |

Input dialog context (`input`):

| Key | Action |
|---|---|
| `Enter` | `input.accept` |
| `Esc` | `input.cancel` |

Several of these keys are plugin options. Change them with `mare.plugin`. Setting `model_picker_key`, `model_cycle_key` or the review `key` to `""` leaves that key unbound:

```lua
mare.plugin("commands", { model_picker_key = "<M-o>", model_cycle_key = "" })
mare.plugin("review", { key = "<C-y>" })
mare.plugin("agents", { keys = { open = "<M-a>" } })
```

Transcript context:

| Key | Action |
|---|---|
| `Ctrl+T`, `q` | `view.close` |
| `Esc` | `view.back` (clears a search first) |
| `k`, `Up` / `j`, `Down` | `view.up` / `view.down` |
| `b`, `PageUp` / `Space`, `f`, `PageDown` | `view.page_up` / `view.page_down` |
| `g`, `Home` / `Shift+G`, `End` | `view.top` / `view.bottom` |
| `/` | `view.search` |
| `n` / `Shift+N` | `view.next_match` / `view.prev_match` |
| `y` | `view.copy` |
| `Esc`, `Alt+Left`, `Alt+Right` | In a sub-agent's view: back to the list, previous, next |
