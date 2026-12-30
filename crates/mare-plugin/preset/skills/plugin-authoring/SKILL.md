---
name: plugin-authoring
description: Write, load, and reload a local Lua plugin tool for mare using the plugins tool (action="reload"), then call it on the next request to verify each change. Use when asked to write, create, edit, load, or reload a local mare plugin or agent tool.
---

# Writing and reloading a local mare plugin tool

Use only mare's public plugin entry points (`mare.plugins.add`, `ctx.tools:register`, the `plugins` tool, `/plugins`, and `mare test`). Call the `plugins` tool with `action = "reload"` after writing or editing a plugin; the user confirms unless they choose `Reload for this session`, and the reload runs when the turn ends and wakes a new turn with the result or load error. For service and API signatures, read the type stubs under `../../types/mare/`, relative to this skill's directory, which sits inside mare's runtime directory (`mare.paths.runtime`; `mare runtime` prints it). Every tool registered by a plugin goes through the same schema check, `tool/before` vote, and permission/approval pipeline as built-in tools.

## 1. Write the plugin into an approved location

Use either `~/.config/mare/plugins/` for a standalone user plugin, or an approved local dev package directory (for example `~/code/my-tools` or a trusted project's `.mare/plugins/`):

```text
my-tools/
  plugins/
    local_tagger.lua     # entry file (or plugins/local_tagger/init.lua)
  mare-plugin.toml       # optional metadata (name, version, requires)
  tests/
    local_tagger_spec.lua
```

Declare a local package in `~/.config/mare/init.lua` (or in trusted `.mare/init.lua`) with `mare.plugins.add`:

```lua
mare.plugins.add {
  { dir = "/path/to/my-tools" },
}
```

Local `{ dir = "..." }` packages load straight from disk and are never copied or written to `mare-lock.json`. Plugins under `.mare/plugins/` load only in trusted folders.

## 2. Register the tool

Return a plugin definition table whose `apply(ctx, cfg)` registers tools on `ctx.tools`:

```lua
-- plugins/local_tagger.lua
return {
  name = "local_tagger",
  inject = { "tools" },
  apply = function(ctx)
    ctx.tools:register("tag_text", {
      snippet = "Tag text with a versioned prefix",
      description = "Return the input text prefixed with a tag.",
      parameters = {
        type = "object",
        properties = {
          text = { type = "string", description = "Text to tag" },
        },
        required = { "text" },
      },
      side_effect = "read",
      summary = function(args)
        return ("TagText(%s)"):format(tostring(args.text or ""))
      end,
      execute = function(args)
        if type(args.text) ~= "string" then
          return { content = "text must be a string", is_error = true }
        end
        return { content = "v1:" .. args.text }
      end,
    })
  end,
}
```

Rules:

- **Permissions & safety:** Set `side_effect` accurately (`"read"`, `"write"`, or `"external"`). `"read"` marks the tool read-only (and allows parallel calls unless `concurrency_safe` overrides it); `ctx.tools:register` does not accept a `readonly` field. Validate `args` and return `{ content = "...", is_error = true }` on bad input.
- **Lifetime & subagent child VMs:** Do no side-effectful work at module top level. Register tools, commands, and event listeners inside `apply(ctx)` so mare withdraws them automatically on dispose or reload. Subagents spawned in the same trusted workspace inherit project trust and run `apply(ctx)` again in a child VM (`mare.mode == "child"`). Register tools and permission hooks unconditionally so subagents can use and obey them, and guard parent-only startup actions (`app/ready`, background automation) with `if mare.mode == "child" then return end`.
- **Reload boundary:** Reloading an already-loaded `<name>` re-reads its entry file (`plugins/<name>.lua` or `plugins/<name>/init.lua`) and the modules it `require`d from its own `lua/` directory; plugins that `require` its modules reload after it. A brand-new file, a new package, or `plugins` itself requires a full reload (the confirmation prompt says so). Only core modules (`cordis*`, `mare_kernel*`, `mare_lib*`, `mare.test`) stay cached.

## 3. Load and call it on the next request

Call `plugins` with:

```json
{ "action": "reload", "name": "local_tagger" }
```

The user decides whether to run it (or remember it for this session). When the turn ends, mare reloads and wakes a new turn with the result:

- If loading fails, the woken turn carries the load error. Fix the file and call `plugins` with `action = "reload"` again.
- If the user runs `/reload` themselves (or in headless mode where nobody can answer, or in an unsaved `--no-session` run where a full reload would end the conversation), let them reload when ready.
- Once active, `/plugins` (or `mare.plugins.status("local_tagger")`) reports the plugin as active and `tag_text` is offered on the woken request. Call it to verify v1 behavior (`"v1:hello"`).
- Optionally add automated lifecycle tests in `tests/local_tagger_spec.lua` using `require("mare.test")` and run `mare test`.

## 4. Edit and reload

Edit `plugins/local_tagger.lua` (for example changing `"v1:"` to `"v2:"`), then call `plugins` with:

```json
{ "action": "reload", "name": "local_tagger" }
```

Omit `name` only when `init.lua` or package declarations also changed (full reload). When the next turn wakes, call `tag_text` and confirm the updated output (`"v2:hello"`).

## 5. Optional: rollback check

Only if the user wants to see that mare protects the live session against broken edits:

1. Introduce a deliberate syntax error in `plugins/local_tagger.lua` (for example `return { name = "local_tagger", broken syntax !!!`).
2. Call `plugins` with `{ "action": "reload", "name": "local_tagger" }`. The woken turn reports the load error; both syntax errors and errors inside `apply()` keep the previous working version active (unless the previous version itself can no longer restart).
3. Call `tag_text` again and confirm the **previous working version (v2)** is still active and returns `"v2:..."`.
4. Restore valid Lua and call `plugins` with `{ "action": "reload", "name": "local_tagger" }` to resume iterating.
