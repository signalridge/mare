# Configuration design: adversarial comparison

This review compares local source snapshots, not performance measurements or a claim of complete
conformance: Neovim `0c4b900`, WezTerm `458a100`, and Yazi `3ba8887` (the checkouts are under
`~/ghq`). Mare's working tree contains uncommitted changes. The decisions below are constrained by
agent tool approval, persistence, model context, and first-request readiness.

| Proposal | Strongest counterargument and decision |
| --- | --- |
| Lua as the only main configuration | Lua is executable, harder to validate statically, and a typo can prevent startup; a declarative format would improve tooling. A second format would also require precedence, merge, and migration rules. Retain `init.lua` for now, improve diagnostics and examples, and revisit a separate declarative layer only for a concrete need. |
| Neovim-style `require` | Familiarity does not resolve trust or cache ownership. Neovim searches runtime paths in order and caches by module name (`runtime/doc/lua.txt`, `lua-module-load`); mare also has plugin-owned module searchers and a separate package import mechanism. A shared `package.loaded` can make a user module mask a same-named trusted-project module, or let config reload evict a module owned by a running plugin. User and trusted-project config now use separate per-evaluation caches, with project modules taking precedence within the project layer; host and short-lived config loading share the resolver. Plugin `package.loaded` entries are not cleared. When a config module is absent, ordinary Lua `require` remains the fallback, so its search paths and global cache still apply and are not isolated by project trust. Doctor and pkg both use the short-lived loader; end-to-end command coverage remains separate. |
| WezTerm-style failed reload | WezTerm loads a new config and Lua context, retains the old config on failure, publishes a successful new context to the main thread, and keeps old contexts alive for outstanding futures (`config/src/lib.rs`, `ConfigInner::reload` and `LuaConfigState`). Mare's live VM owns plugin services, callbacks and mutable UI state. Copying the label “atomic” onto rollback is unsafe: a yielding `init.lua`, concurrent callbacks, cancellation, plugin apply failure, or direct UI mutation can expose or leave partial state. Use explicit staging and a commit boundary for managed registrations; test failed evaluation, concurrent reads and outstanding work. Arbitrary file writes, processes and network operations cannot be rolled back. |
| Detect changed callbacks by Lua bytecode | Bytecode distinguishes a changed function body but omits captured values and mutable external state. Yazi explicitly rejects captured locals when it transfers a blocking callback to a separate VM (`yazi-plugin/src/scope_ext.rs`); that restriction is evidence that serializing code is not serializing a closure. Mare fingerprints function bytecode and inspectable captured values; cycles, repeated references, opaque handles and values outside the comparison limits conservatively force a reload. This is a change-detection rule, not proof of general behavioral equivalence: external resources and shared global state can change independently. |
| Yazi-style background Lua work | Yazi creates a fresh Lua VM for runner jobs, has scope cancellation and a hook for executing Lua, and only transfers restricted callbacks and sendable values (`yazi-runner/src/entry/entry.rs`, `yazi-runner/src/runner.rs`, `yazi-plugin/src/scope_ext.rs`). Mare cannot move its current live closures, services, permission state or UI handles to a worker merely by changing an `await`. Measure user-visible latency first; any worker API needs explicit data ownership, cancellation, policy propagation, and lifecycle rules. |
| Background missing-package installation | A first frame is not readiness. Accepting input early must not allow a request with incomplete permissions, tools, providers, or context. Define states for loading, ready, failure and cancellation; apply the barrier to interactive, headless, RPC, ACP, queued prompts and child-agent paths as applicable. A locally simulated blocked installer must show a frame before completion and prove no model request begins before all required registrations succeed. Failure and timeout must be visible and must not silently omit required plugins. |
| Redaction of configuration | Field-name heuristics cannot identify every secret and generic header or query names carry arbitrary values. Redact before encoding or truncating in every `/config` view, conservatively hide header/query maps, and let plugins mark custom paths. Do not claim arbitrary plugin output, errors, URLs in all forms, or logs are comprehensively sanitized without testing those separate channels. Avoid printing sensitive values while editing. |
| Directory trust | Hashing only `.mare/init.lua` does not cover modules, symlinks, plugin code, or other code loaded later. Preserve directory-based semantics and explain that trust covers later changes; content-pinned trust, if desired, requires a separate complete dependency and identity design. |

## Current evidence and remaining work

- The local regression test covers syntax and execution errors, recovery of existing options,
  sources, event subscriptions, keymaps, registered renderers and status children, followed by a
  successful retry. This is **failure recovery for the tested registrations**, not an atomic
  transaction: current evaluation still mutates live state and can yield. Direct UI method/style
  overrides, `keymap.del`, concurrent readers and arbitrary effects are not covered by this guarantee.
  Cancellation during config evaluation is covered for the same managed registrations.
- The same-line callback-body and captured-value regressions are covered. Plain captured tables are
  compared by content; cyclic, aliased or otherwise opaque captures conservatively force a reload even if
  the file is unchanged. An environment holding the configuration module loader is also currently
  opaque, so a callback that captures it can cause a plugin to reload on an unchanged configuration.
  Unchanged comparable configuration is checked for unnecessary reloads. Retired callback mappings are weak so running callbacks can keep their functions alive without
  the registry retaining every historical config forever.
- The `/config` test uses fake sentinels and exercises full and filtered command views. It does not
  establish redaction for unrelated logs or diagnostic channels.
- For a missing remote package the interactive frontend shows a provisional input frame before
  installation. Nothing typed there is queued or sent (user decision, after pi
  `interactive-mode.ts` `handleStartupSubmit`; Codex's queue-until-configured is not followed):
  Enter leaves the text in the input box and the status line says startup is still in progress;
  once the host, trust decision and `app/ready` complete, nothing is sent until Enter is pressed
  again. Enabled
  packages that cannot be loaded or whose plugins fail prevent startup in the tested Host modes.
  A PTY test uses a delayed local Git wrapper and the faux provider (Enter during the install
  sends nothing, nothing is sent after it, a later Enter sends). This is not proof of all
  provider, direct MCP, project-context or replacement-plugin readiness paths; those remain to be
  verified. Terminal capability probing is currently skipped when the provisional input reader is
  already active.
- Compare release builds on the target platform before choosing an optimization: startup first frame,
  input and request-ready times; p95/p99 stream frames and slow callbacks; and long-session restore,
  compaction, tree latency and memory. No release benchmark result is asserted here.
