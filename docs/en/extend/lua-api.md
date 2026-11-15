# Lua API

The public `mare.*` functions, taken from the LuaLS definitions that ship with mare. Run `mare init` to get completion and inline documentation for all of them in your editor.

> This page is generated from the code by `scripts/gen_docs.py`. Do not edit it by hand.

## mare

Defined in `types/mare.lua`, `types/mare/config.lua`, `types/mare/loader.lua`.

| | |
|---|---|
| `mare.setup(opts)` | Layers, lowest first: defaults &lt; state.json &lt; user init.lua &lt; project .mare/init.lua &lt; env `MARE_<NAME>` &lt; CLI `--set name=value`. Unknown names / wrong types only warn (did-you-mean), they never fail; `/config` shows each value with its source and file:line. |
| `mare.plugin(name, overrides)` | Override a plugin's default config (lazy.nvim merge: tables merge recursively, lists replace). |
| `mare.config_sensitive(path)` | Hide a configuration path and all its descendants in `/config` diagnostics (for example, `plugins.myplugin.private_value`). This does not encrypt the configuration or redact arbitrary plugin output. Marks are retained during config reloads. |
| `mare.config_sensitive_paths()` |  |
| `mare.config_is_sensitive(path)` | Whether a dotted configuration path is sensitive (via `mare.config_sensitive`, `mare.options[k].sensitive`, or sensitive key/segment names such as `api_key`, `headers`, `query`). |
| `mare.config_redact(path, value, opts)` | Redact sensitive values in a configuration value at `path` (shared by `/config` and RPC `options.get`). |
| `mare.on(event, fn)` | Subscribe to a kernel event from init.lua, e.g. `mare.on("model/changed", function(e) ... end)`. Handlers are dropped and re-registered on `/reload config`. |
| `mare.on_local(event, fn)` | Subscribe to a process-local channel (excludes frontend event taps). |
| `mare.packages(list)` | A package declaration (SPEC §3.3, lazy.nvim spec). `"owner/repo"`, `"owner/repo:subdir"` or a table; with no version field the newest semver tag is used, else the default branch. A package declared more than once is merged: the last write wins for single values and `opts` (deep merge); `dependencies` and `only` are merged; any `enabled = false` disables it (and the dependencies only it needs); a package only declared `optional = true` is dropped. |
| `mare.model(def)` | a provider with several routes (opencode-go): this model's route, above every other layer Anthropic route: replay unsigned thinking within the current tool loop (overrides the route) this model's parameters: a definition (mare.ParamDef) adds or changes one, a plain value is its default (or, with `alias`, the value the alias pins) Add a model or override fields of a built-in one. |
| `mare.params(rule)` | a route some plugin provides: a registered wire's `describe.route`, a provider's route, or one a plugin's own rules map (a third-party wire's route included); another one never matches and `/doctor` names it Model parameters and their wire mappings (SPEC §3.3.2 模型参数). Layers, low → high: built-in &lt; provider &lt; model &lt; user (init.lua; provider &lt; route &lt; family/glob &lt; one model; state.json's remembered values below init.lua's) &lt; trusted project (.mare/init.lua) &lt; agent &lt; session (/model, /effort, keys) &lt; request. Function mappings run with the trust of provider/request hooks; from project scope they can't write authorization / x-api-key. |
| `mare.provider(name, opts)` | "ENV_NAME", a literal key, or a key helper: a command whose stdout is the key (or JSON {key\|token, expires_at}); run one at a time, cached until `refresh_interval_ms` / `expires_at`, and run again after a 401 Configure a provider (endpoint / credentials). |
| `mare.config_origin()` | The currently executing config layer and its root file. An unrelated coroutine or ordinary plugin/runtime call returns {layer="runtime"}, even while init.lua yields. Host-owned, detached metadata; changing this table cannot change config provenance. |
| `mare.config_sources()` | Where each effective config value came from: `{ [key] = {layer, where?} }`. |
| `mare.config_describe(keys, opts)` | Describe configuration options and dotted paths with redacted effective/default values and provenance. |
| `mare.config_warnings()` | Config warnings (unknown names, wrong types) with file:line. |
| `mare.reload_config()` | Re-run init.lua and reload plugins whose options changed (`/reload config`). |
| `mare.reload()` | plugins started, plugins of removed packages disposed, everything else reloaded (a plugin whose new definition fails keeps the old one), packages' config() again. Also emitted as `reload/done`. |
| `mare.request_lease()` | The request gate (SPEC §3.6 part five): a model request holds this lease from assembly through streaming, so no `/reload` or `/reload config` replaces plugins under it. Refused while a reload is running or incomplete, while startup blocks requests, or while another request holds it — returns nil and the reason. Hold it in a `<close>` variable: `local lease <close> = assert(mare.request_lease())`. Tools run after it is released. |
| `mare.reload_version()` | The host's reload state as an opaque string: it changes with every config or plugin reload (and while one is running or incomplete). Compare it with an earlier value to tell whether a cached decision (e.g. a tool approval) predates a reload. `"closed"` once the host is gone. |
| `mare.deprecate(old, new, version)` | Mark an API deprecated (Neovim `vim.deprecate`): call it from the old function; warns once per call site, naming the caller. Returns the message, or nil when already shown. |
| `mare.log(level, msg)` |  |
| `mare.date(fmt, ms)` |  |

## mare.activity

Defined in `types/mare/services/agent.lua`.

| | |
|---|---|
| `mare.activity.capture(provider)` | Synchronously invoke a provider and return its isolated JSON value; raises on yield, cycles, non-JSON values or resource limits. Used by activity registries, public to any plugin. |

## mare.agent

Defined in `types/mare/agent.lua`.

| | |
|---|---|
| `mare.agent.spawn(opts)` | Run an independent agent loop in a new VM + thread. Root config `agents.max_active` (default 16) bounds all live descendant threads, including startup/shutdown; `agents.max_depth` (default 4) bounds edges from the root (zero disables children). Descendants cannot override these limits. Admission errors contain `agent_capacity_limit`, `agent_depth_limit`, or `agent_tree_closed`. cancel() cancels this child and its descendants. Host shutdown closes admission and waits for all descendant cleanup; cancellation is cooperative, not forced OS-thread termination. The sub-agent's prompt (SPEC §5.5, its VM's agent layer): `persona` replaces the identity (interpolated), `sections` adds or shadows sections ({name, order, text, tag?, raw?, interpolate?, complete?}, text a string) for this sub-agent only, `system` is the whole prompt (verbatim). `params` are the sub-agent's model-parameter selections (its agent layer, above its config and below its own session): on the parent's current model it starts with the parent session's values, `effort` = `params.effort`, `params` wins. The parent's parameter rules (`mare.params{}`, `mare.model{ params = }`) reach it with their Lua functions. In a saved, writable parent session, the host creates and writes a child transcript and assigns its identity. This is a message transcript, not a recoverable tool-state journal: child mode retains its no durable-start/ack gate and no crash-recovery semantics. `run_id` and `seq` are optional grouping metadata, not binding credentials. An ephemeral or read-only parent does not record a child transcript. A direct tool call against an as-yet-unsaved writable parent fails; an ordinary agent turn saves the parent before it starts its tools. |
| `mare.agent.list()` | List all subagents spawned in this host. |
| `mare.agent.get(id)` | Get a subagent by id ("agent-1"), numeric id ("1"), name, or child_session_id. |
| `mare.agent.wait(id, opts)` | Wait for a subagent to finish (non-consuming; timeout/cancel does not cancel the child). |
| `mare.agent.steer(id, text)` | Steer a running subagent. |
| `mare.agent.cancel(id)` | Cancel a subagent by id or name. |
| `mare.agent.identity(id)` | A host-owned binding, if the child has a transcript. For display association only. |
| `mare.agent.uncarried(value)` | What of a config value would not reach a sub-agent's VM: "&lt;function site&gt;: &lt;reason&gt;" for each function inside it that can't be carried (it captures a userdata, a thread or a built-in the globals don't reach). `mare doctor` uses it for the parameter rules. |
| `mare.agent.take_rule(token)` | The sub-agent rule the parent's approval dialog showed and the user chose to remember, once, by the `rule_token` of its `tool/approval-result` (the permissions plugin persists it). |
| `mare.agent.rule_lift(call, info)` | In a sub-agent sharing its parent's permission configuration (the tools service calls it): lift the inherited ceiling for this allowed call when the parent's rules allow it too. |
| `mare.agent.permission_lift(call)` | Apply host-owned scoped grants to a frozen call's ceiling. No caller-supplied grant is trusted. |
| `mare.agent.permission_commit(call, permissions, scope)` | Commit the intersection of a pending host approval and the effective permissions. No matching pending approval means no grant; turn/session lifetime remains host-owned. |

## mare.builtins

Defined in `types/mare/config.lua`.

| | |
|---|---|
| `mare.builtins.disable(names)` | Don't load these built-in plugins (a user plugin of the same name may replace them). |
| `mare.builtins.enable(names)` |  |

## mare.clipboard

Defined in `types/mare/ui.lua`.

| | |
|---|---|
| `mare.clipboard.copy(text)` |  |

## mare.command

Defined in `types/mare/config.lua`.

| | |
|---|---|
| `mare.command.alias(short, target)` | `/short` runs `/target ...`. |

## mare.crash

Defined in `types/mare/store.lua`.

| | |
|---|---|
| `mare.crash.begin(fingerprint)` | Durably mark a request in flight (persisted before it returns); a mark a dead process left counts as one crash. The fingerprint is the stable request id (`llm` uses `"req:" .. id`). |
| `mare.crash.finish(fingerprint)` | The attempt ended normally: the entry ends (kept, evictable) and its count is cleared. |
| `mare.crash.release(fingerprint)` | The request was refused, not sent (crash limit): the entry ends (evictable) but keeps its count, so the same request stays refused and the refusal is not counted as another crash. |

## mare.crypto

Defined in `types/mare/text.lua`.

| | |
|---|---|
| `mare.crypto.sha256(s)` |  |
| `mare.crypto.random_bytes(n)` |  |
| `mare.crypto.random_hex(n)` |  |
| `mare.crypto.uuid()` |  |
| `mare.crypto.pkce()` |  |
| `mare.crypto.base64_encode(s)` |  |
| `mare.crypto.base64_decode(s)` |  |
| `mare.crypto.base64url_encode(s)` |  |
| `mare.crypto.base64url_decode(s)` |  |

## mare.env

Defined in `types/mare.lua`.

| | |
|---|---|
| `mare.env.get(name)` |  |
| `mare.env.hostname()` |  |

## mare.exec

Defined in `types/mare/proc.lua`.

| | |
|---|---|
| `mare.exec.run(ctx, fn, ...)` | Run `fn(...)` tagged with `ctx` (an outer context is never replaced: a nested run belongs to the outer call). While a session journal (`mare.store.open`) is open, a new call is admitted only on its durable start — a journal write with `ack = ctx.call_id` (SPEC §3.6); otherwise it raises `EXEC_NOT_DURABLE: <reason>` and `fn` never runs. Each ack admits once. `approval_key` names the frozen call (tools service): in a sub-agent, a call the parent approved is matched by it and escapes the inherited ceiling (SPEC §5.9 part six). lifetime="ephemeral-read-only" skips journal admission only with an explicit confined read-only sandbox blocking all network. Unknown or unsafe lifetimes fail before fn runs. |
| `mare.exec.current()` | A detached, read-only view of the calling code's context (nil outside tool calls). `denials` lists refusals so far; changing this view cannot change the active policy. |
| `mare.exec.check(op, target)` | Raise if `op` ("write"\|"read"\|"network") on `target` is refused for the calling code. |
| `mare.exec.check_mutation(operation)` | Refuse a host-state mutation inside ephemeral-read-only execution. Called before changing options or service state; filesystem/network/process operations also enforce their policies. |
| `mare.exec.refuse_unconfinable(what)` | Raise if `what` cannot be confined while a sandbox policy is active. |

## mare.flags

Defined in `types/mare/flags.lua`.

| | |
|---|---|
| `mare.flags.register(name, opts)` | Register a CLI flag (`--<name>` / `--<name>=<val>`). |
| `mare.flags.get(name)` | Read a registered CLI flag value (CLI override -&gt; default -&gt; nil; nil if unregistered). |
| `mare.flags.list()` | List all registered CLI flags and their resolved values. |

## mare.fs

Defined in `types/mare/fs.lua`.

| | |
|---|---|
| `mare.fs.resolve(p)` |  |
| `mare.fs.relative(p)` | `p` without the working directory in front when it lies below it, else `p` as given (Windows: separators, case and `\\?\` folded; canonical forms compared as a fallback). |
| `mare.fs.read(p, opts)` |  |
| `mare.fs.read_window(p, opts)` | Read a 1-based line slice of `p`, returning `{lines, total, size, hash}` or `nil, err`. |
| `mare.fs.write(p, data, opts)` | `sync_boundary`: for atomic writes, also sync ancestor entries up to this vouched durable directory. `atomic`: temp file + fsync + rename (keeps an existing file's permissions); `create_new`: fail if the path exists (with atomic: hard-linked into place, never clobbers). |
| `mare.fs.realpath(p)` | Canonical path (symlinks resolved), or the absolute path when it doesn't exist yet. |
| `mare.fs.exists(p)` |  |
| `mare.fs.stat(p)` |  |
| `mare.fs.identity(p)` | Stable cross-platform file identity (`dev:ino` on Unix; volume/index on Windows) when `p` exists. |
| `mare.fs.sniff(p)` | Async bounded content sniff for `p` (`binary`, `"text"`/`"empty"`/`"image"`/`"pdf"`/`"binary"`, and byte `size`). |
| `mare.fs.mkdir(p)` |  |
| `mare.fs.remove(p, recursive)` |  |
| `mare.fs.rename(a, b)` |  |
| `mare.fs.list(p, opts)` |  |
| `mare.fs.walk(dir, opts)` |  |
| `mare.fs.index(dir, opts)` | An incrementally maintained, gitignore-aware file list (the `@` completion index). |

## mare.http

Defined in `types/mare/net.lua`.

| | |
|---|---|
| `mare.http.request(opts)` | Failures read `transport: …` (retryable), `malformed_response: …` (an unparseable stream, including invalid UTF-8) or `aborted` (cancelled). `idle_timeout_ms`: no bytes at all for this long fails the read (heartbeat comments count as activity); `header_timeout_ms`: wait for the response headers; `fresh`: a new connection instead of a pooled one. Proxies come from HTTP(S)_PROXY / ALL_PROXY / NO_PROXY (SOCKS and PAC are a clear error); custom CAs from MARE_CA_CERTIFICATE, else SSL_CERT_FILE plus SSL_CERT_DIR (a directory of PEM / .crt files). `proxy`: this request's own HTTP(S) proxy (NO_PROXY still applies); `connect_timeout_ms`: its connect timeout (default 30 s). `sse_max_line_bytes` / `sse_max_event_bytes`: `next_event` fails with `malformed_response` once one SSE line, or one event's lines together, exceed this many bytes (default 16 MiB each). `redirect`: `"follow"` (default), `"manual"` (return 3xx without following), or `"same-origin"`. `max_redirects`: maximum redirects allowed (default 10). |
| `mare.http.retry_after(headers)` | `retry-after-ms`, or `Retry-After` in seconds or as an HTTP date, in milliseconds. |
| `mare.http.listen_once(opts)` | `ports`: the first free one is used; `on_bound(port)` runs once listening (build the redirect URL). |
| `mare.http.url_encode(s)` |  |
| `mare.http.build_url(base, query)` |  |
| `mare.http.websocket(opts)` |  |
| `mare.http.serve(opts)` | Start a loopback-only HTTP/1.1 + SSE + WebSocket server. Defaults to `127.0.0.1` and ephemeral port `0`. Rejects non-loopback `host` binds and validates incoming `Host` headers against loopback names/IPs (DNS rebinding protection). `max_concurrency` and `max_connections` must be at least 1 and are clamped to Tokio's `Semaphore::MAX_PERMITS`. `close_grace_ms` sets the WebSocket close grace period in milliseconds (default `5000`, non-negative) before aborting a non-draining handler. |

## mare.image

Defined in `types/mare/ui.lua`.

| | |
|---|---|
| `mare.image.load(path, opts)` | Load, downscale (longest side ≤ max_dim) and encode an image file. |
| `mare.image.clipboard(opts)` |  |
| `mare.image.is_image(path)` |  |

## mare.json

Defined in `types/mare/text.lua`.

| | |
|---|---|
| `mare.json.encode(v, opts)` |  |
| `mare.json.decode(s)` |  |
| `mare.json.decode_unique(s)` | Decode JSON and reject duplicate object members at every depth (after key unescaping). |
| `mare.json.decode_lossless(s)` | Preserve null and empty containers from the serde_json parsed value; reject further Lua conversion loss. Raw number precision and duplicate keys may already be lost during parsing. |
| `mare.json.encode_strict(v)` | Encode a JSON value; reject functions, non-finite numbers, cycles, sparse arrays and unsupported metatables. |
| `mare.json.array(t)` |  |
| `mare.json.is_array(t)` | Whether a table carries the JSON array marker (including an empty array). |

## mare.keymap

Defined in `types/mare/keymap.lua`.

| | |
|---|---|
| `mare.keymap.set(mode, key, action, opts)` | Bind a key (Neovim `vim.keymap.set`). mode: "editor" (or a list of modes). key: "&lt;C-t&gt;", "&lt;M-CR&gt;", "ctrl+t", ... `unique = true` raises when the key is already bound in that mode. `when`: the binding takes the key only while these hold, otherwise the key goes on to the binding below it (then the editor). The handle undoes the binding (`handle:remove()`). |
| `mare.keymap.del(mode, key)` | Remove the topmost binding of `key` in `mode`; the one below comes back. |
| `mare.keymap.list()` | The topmost binding of each key in each mode. |
| `mare.keymap.keys_for(action, mode)` | The keys that run `action` in `mode` (default "editor"), newest binding first (for hints). |
| `mare.keymap.action(name, fn, opts)` | A named Lua action, bound by name: `mare.keymap.set("editor", "<M-c>", "copy.last")`. Built-in ones: "copy.last" (copy), "agents" (/agents; bound to ← with `when = "editor_empty"`), "agents.back" / "agents.prev" / "agents.next" (Esc, Alt+←/→ in a sub-agent's view; they decline in views the agents plugin didn't open). `fn(ev)` runs as the key is handled, up to its first yield: returning exactly `false` declines (the key goes on to the binding below, then the editor), anything else takes the key; decide before waiting on anything. An error takes the key and shows a notice. The handle removes it (`ctx.ui:action` does that when the plugin is disposed). |
| `mare.keymap.remove(handle)` | Remove a specific binding returned by `set`. |
| `mare.keymap.callback(id)` | The Lua function bound under an action id (from `set`), or nil. |

## mare.loader

Defined in `types/mare/loader.lua`.

| | |
|---|---|
| `mare.loader.reset(path)` | Drop the whole cache, or one source file's entry. Returns how many entries were removed. |
| `mare.loader.prune()` | Drop entries for another mare version or a changed / missing source (also done at most daily on startup). |

## mare.lock

Defined in `types/mare/fs.lua`.

| | |
|---|---|
| `mare.lock.file(path, opts)` | Exclusive lock on `path` (created if missing); `cancel` / `timeout_ms` only end the wait. |

## mare.mcp

Defined in `types/mare/mcp.lua`.

| | |
|---|---|
| `mare.mcp.connect(spec)` |  |
| `mare.mcp.oauth_begin(url, key, opts)` |  |
| `mare.mcp.logout(key, url)` |  |
| `mare.mcp.has_credentials(key, url)` |  |
| `mare.mcp.spill(data, ext)` |  |
| `mare.mcp.log(server, level, msg)` |  |
| `mare.mcp.redact(s)` |  |

## mare.net.unix

Defined in `types/mare/net.lua`.

| | |
|---|---|
| `mare.net.unix.connect(path, opts)` |  |
| `mare.net.unix.request(path, line, opts)` | One connection, one line out, one line back; `timeout_ms` bounds the whole exchange. |
| `mare.net.unix.listen(path, handler, opts)` | Listen on a Unix socket: `handler(conn)` runs (async) once per accepted connection, so several clients can be connected at once. A stale socket file is replaced; one that still answers is refused ("already in use"). The file mode defaults to 0600. |

## mare.peers

Defined in `types/mare/net.lua`.

| | |
|---|---|
| `mare.peers.publish(namespace, fields)` | Put `fields` (JSON-serialisable, named) into this process's registry entry as `plugins.<namespace>`, replacing what that namespace held; `nil` removes it. Other namespaces and the core fields are never touched. `namespace`: lowercase letters, digits, `.`, `_`, `-` — by convention the publishing plugin's name (one owner per namespace). Written with the next registry rewrite (at most every 200 ms); kept, unwritten, while the session isn't registered. |
| `mare.peers.list()` | Registered sessions on this machine (this one included); dead ones are pruned. |
| `mare.peers.self()` | This session's entry, or nil when it isn't registered (headless/--rpc without --peer, or `peer = false`). |
| `mare.peers.dir()` | The registry directory. |
| `mare.peers.connect(ctx, target, opts)` | Open a registered peer, owned by ctx. Disposal and session replacement close resources; default peer privileges never allow arbitrary control. No arbitrary socket path is accepted. |

## mare.pkg

Defined in `types/mare/pkg.lua`.

| | |
|---|---|
| `mare.pkg.status()` |  |
| `mare.pkg.run(action, name, opts)` |  |
| `mare.pkg.install(name, opts)` | Install missing declared packages (`sync`). |
| `mare.pkg.update(name, opts)` | Update declared packages to their newest allowed revision (`upgrade`). |
| `mare.pkg.remove(name, opts)` | Remove disabled or undeclared package checkouts (`clean`). |
| `mare.pkg.manifest(name)` | Read `mare-pkg.toml` for an installed, enabled package. |
| `mare.pkg.extras()` | The extras catalog with `enabled` / `recommended` for this project (LazyVim extras). |
| `mare.pkg.doctor()` | `mare doctor` checks: git and its version, the lock, plugin names defined twice. |
| `mare.pkg.watched()` | Files whose change means "/reload to apply" (init.lua, extras.json, a trusted .mare/init.lua). |
| `mare.pkg.set_extra(name, on)` |  |
| `mare.pkg.fetch_catalog()` |  |
| `mare.pkg.mare_news()` |  |
| `mare.pkg.dirs(kind)` | The installed packages' `skills/`, `extensions/`, `prompts/`, `themes/` or `types/` directories (or custom paths declared in `mare-pkg.toml`, or package roots when `kind` is omitted), in load order (SPEC §3.3 part two; context reads skills and prompts, theme-default themes). Empty under `--no-user-plugins` (`mare.no_user_plugins`): no package loads, nor its content. |

## mare.plugins

Defined in `types/mare/plugins.lua`.

| | |
|---|---|
| `mare.plugins.status(name)` | The state of plugin `name`; an unknown name gives `defined = false`. |
| `mare.plugins.list()` | Every defined plugin, in definition order. |
| `mare.plugins.failures()` | What failed at startup or in the latest full /reload: plugins (also those whose definition could not be read) and config files. |
| `mare.plugins.declaring(field, value)` | The plugins whose definition declares `value` in `field` ("tags" or "wires"): the defined ones in definition order, then the ones turned off by the config (`enabled = false`, `mare.builtins`). Read from the definitions, so a plugin that is off or failed still counts. |

## mare.proc

Defined in `types/mare/proc.lua`.

| | |
|---|---|
| `mare.proc.shell(opts)` | Resolve the shell for commands. Unix: `shell_path`, $SHELL (bash/zsh), /bin/bash, bash, sh. Windows (pi's order): `shell_path` → %ProgramFiles%\Git\bin\bash.exe → %ProgramFiles(x86)%\Git\bin\bash.exe → bash.exe on PATH; the error lists every location checked. `model = true`: the default for model commands under the current sandbox — PowerShell inside the Windows default-tier sandbox (Git Bash cannot start there) unless `shell_path` is set. |
| `mare.proc.powershell()` | PowerShell 7 (pwsh) or Windows PowerShell with `-NoProfile -NonInteractive -ExecutionPolicy Bypass -Command`; Windows only. |
| `mare.proc.wsl_path(p)` | `C:\x\y` → `/mnt/c/x/y` (default WSL mount root only); nil for other paths. |
| `mare.proc.windows_path(p)` | `/mnt/c/x/y` → `C:\x\y`; nil outside `/mnt/<drive>`. |
| `mare.proc.alive(pid)` | Whether a process with `pid` currently exists. |
| `mare.proc.spill_write(path, data, append)` | Write or append to a mare-managed spill file (`<state>/spill/...`). |
| `mare.proc.spill_remove(path)` | Remove a mare-managed spill file (`<state>/spill/...`). |
| `mare.proc.env(opts)` | Scrubbed parent environment inherited by spawned children. |
| `mare.proc.spawn(opts)` |  |
| `mare.proc.run(opts)` | `sandbox_failed`/`sandbox_marker` "[sandbox: failed to start (...)]" = the sandbox itself could not start (not a denial); `sandbox_denied`/`denial`/`sandbox_marker` = the sandbox refused the command. |
| `mare.proc.start(opts)` | Start a long-running process whose output goes to a bounded ring buffer (SPEC §5.7). `spill` additionally receives the complete output. |
| `mare.proc.open(url)` |  |
| `mare.proc.which(name)` |  |

## mare.proc.sandbox

Defined in `types/mare/proc.lua`.

| | |
|---|---|
| `mare.proc.sandbox.check(op, target, policy, cwd)` | Same rules as a sandboxed spawn. Inside a tool call core already enforces the current policy on mare.fs/proc/http/net (SPEC §3.6); this is for asking ahead. |
| `mare.proc.sandbox.policy(spec, cwd)` | Normalized policy (resolved roots), nil when the spec means unsandboxed. |
| `mare.proc.sandbox.current()` | The session's current policy (enforced inside tool calls), nil = unconfined. |
| `mare.proc.sandbox.snapshot_current()` | Capture the current session policy after enforcing the inherited ceiling, revalidating roots and omitting only roots that have disappeared. Refused inside a tool call. |
| `mare.proc.sandbox.snapshot_policy(spec)` | Normalize and capture a policy against the host workspace and inherited ceiling, without applying it. Missing roots are reported separately; other validation errors are refused. Refused inside a tool call. |
| `mare.proc.sandbox.restore_snapshot(snapshot)` | Restore a captured native snapshot through the host setter. Revalidates the policy and inherited ceiling, reporting only genuinely missing roots; bypasses replaceable Lua setters. Also accepts a normal policy spec with the same normalization as set_current. Refused inside a tool call. The returned snapshot captures the applied policy. |
| `mare.proc.sandbox.root_missing(path)` | True only for a genuinely absent root. Permission errors and invalid roots are false; callers must not silently omit them. Refused inside a tool call. |
| `mare.proc.sandbox.preflight_protection(spec, cwd)` | Check whether per-workspace protected mounts can be prepared; may briefly create an owned empty mount point. |
| `mare.proc.sandbox.generation()` | Changes whenever the current policy changes (approvals are bound to it). |
| `mare.proc.sandbox.set_current(spec, cwd)` | Replace the current policy (takes effect from the next call); errors on an invalid spec. Prefer `ctx.session:set_sandbox_mode(spec)`, which also logs it in the session. |
| `mare.proc.sandbox.intersect(a, b, cwd)` | Per-dimension intersection of two policies (nil = the current policy): each dimension keeps only what both allow. An approval answer narrows the requested policy with this. |
| `mare.proc.sandbox.within(path, roots, opts)` | Whether `path` (resolved; a dangling symlink counts as outside) lies under one of `roots`. |
| `mare.proc.sandbox.escalate(current, sandbox_permissions, justification)` | Judge a one-call escalation (`sandbox_permissions` + `justification`): repeating the current level passes; only strictly wider levels are valid and they need the user's approval. |
| `mare.proc.sandbox.marker(level)` | "[sandbox: file access denied under &lt;level&gt; mode]" |
| `mare.proc.sandbox.msys_failure(o)` | SPEC §5.9: a sandboxed command that is an MSYS2/Cygwin program (Git Bash) and died with 0xC0000142 under a Windows mechanism: "SANDBOX_MSYS_UNSUPPORTED: …"; nil otherwise. |
| `mare.proc.sandbox.capabilities(cwd)` |  |

## mare.prompt

Defined in `types/mare/config.lua`.

| | |
|---|---|
| `mare.prompt.section(def)` | Add (or replace) a system-prompt section. |
| `mare.prompt.remove(name)` | Remove a system-prompt section by name (global and agent-specific variants). |

## mare.pty

Defined in `types/mare/proc.lua`.

| | |
|---|---|
| `mare.pty.capabilities()` | Discover enforced transport budgets and optional platform foreground capabilities. |
| `mare.pty.spawn(opts)` | Run a program in a pseudo-terminal (interactive tools). Per-call policy elevations are refused because their authority must not escape into later input calls. While a PTY tree is alive, sandbox policy changes raise PTY_POLICY_BUSY; close/stop terminals before switching policy. Inside a confined tool call (or with `sandbox`) the program is confined like `mare.proc`: Seatbelt / bubblewrap wrap it inside the PTY; Landlock (and bubblewrap's Unix-socket filter) apply in the terminal child before exec; on Windows the sandbox runner owns the ConPTY and bridges it. |

## mare.sandbox

Defined in `types/mare/sandbox.lua`.

| | |
|---|---|
| `mare.sandbox.complete()` | Return the opaque host-callback sentinel that ends the current sandbox run successfully. |
| `mare.sandbox.new(opts)` | Create a bounded Lua capability VM backed by a dedicated worker process. |
| `mare.sandbox.output_ledger(max_bytes)` | Create a bounded JSON output ledger with an exact `max_bytes` budget (4..16777216). |

## mare.schema

Defined in `types/mare/schema.lua`.

| | |
|---|---|
| `mare.schema.compile(schema)` | Compile an object-root JSON Schema into a reusable tool argument validator. |
| `mare.schema.compile_output(schema)` | Compile a tool output JSON Schema (or clone an existing `OutputSchema`). |
| `mare.schema.compile_value(schema)` | Canonical outputs may be any JSON type; does not relax argument-schema validation. |

## mare.snapshot

Defined in `types/mare/fs.lua`.

| | |
|---|---|
| `mare.snapshot.configure(opts)` |  |
| `mare.snapshot.begin_turn(id)` |  |
| `mare.snapshot.turns()` |  |
| `mare.snapshot.content(hash)` |  |
| `mare.snapshot.restore(turn, opts)` | Restore files touched in `turn` or later to their content before it. Files changed outside mare since are `conflicts` (left alone unless `force`); links now are `refused`; trimmed backups are `missing`. |

## mare.spill

Defined in `types/mare/spill.lua`.

| | |
|---|---|
| `mare.spill.save(session_id, text, opts)` |  |
| `mare.spill.read(session_id, handle, opts)` | Bounded UTF-8 pagination (max 2000 lines/50KiB). next_byte continues a giant line exactly. |
| `mare.spill.remove(session_id, handle)` |  |
| `mare.spill.save_bytes(session_id, bytes, opts)` | Persist raw bytes (including NUL/non-UTF-8); at most 8 MiB per call. Same handles, owner checks, permission policy, cancellation cleanup and explicit remove as text save. |
| `mare.spill.read_bytes(session_id, handle, opts)` | Read a byte page without text decoding. Cursor is zero-based, beyond EOF is refused. Default limit 1 MiB, maximum 8 MiB. EOF returns empty bytes, more=false. Text read still rejects non-UTF-8; byte read works for both text and binary output. No image/MIME inference. |
| `mare.spill.new_local(opts)` | Construct an owned local backend, using the same text/binary I/O and permissions. Relative root resolves against the host session cwd, fixed at construction. cleanup_period_days defaults to 30; integer 0 disables cleanup. A one-shot background sweep removes only strictly expired managed private regular files, never follows links, preserves active directories and reports failures as warnings without blocking saves. Maintenance freezes its originating policy and optional cancellation token; it never reads a later wider global policy. Supply the operation token when constructing inside cancelable work; an available execution-context cancel token is inherited by default. Reads never start maintenance. Call dispose from the owning context's on_dispose; cached methods then reject calls. Reconstructing the same root permits reading its surviving session-owned handles. |

## mare.state

Defined in `types/mare/state.lua`.

| | |
|---|---|
| `mare.state.read()` | The whole state (`{}` when missing); nil + error when the file is corrupt. |
| `mare.state.update(fn)` | `fn(state)` edits the table in place or returns a replacement; must not yield. |
| `mare.state.set(key, value)` | Set (nil removes) one key. |
| `mare.state.snapshot(request)` | Read one isolated private namespace under &lt;state&gt;/domains, without modifying legacy state.json. Namespace names are 1..128 ASCII letters/digits/._-, first character alphanumeric, never paths or authority. Null and empty object/array identities are preserved; malformed/unknown versions reject. No callbacks, resources or handles survive this call. Caller read restrictions still apply. |
| `mare.state.compare_exchange(request, options)` | Atomically replace a namespace at its exact revision, with temp fsync + rename + directory fsync. Conflict performs no write. Deletion requires value=mare.json.null and retains a revision tombstone. Values are strict JSON; functions, arbitrary userdata/metatables, cycles and unsafe numbers reject. Ephemeral-read-only mutation and deny_read contexts reject; no namespace grants permissions. Cancellation/drop during lock wait or before publication rejects; the final check after temp fsync admits the irreversible publication phase (CAS visibility linearizes at rename). After it, cancellation cannot promise rollback. unknown_state means publication may have happened: reread/reopen and reconcile before continuing, never pretend the old value is intact. Plugin unload aborts the owner future; the worker retains only detached JSON and a child cancel token. |

## mare.status

Defined in `types/mare/events.lua`.

| | |
|---|---|
| `mare.status.hook(def)` | Run a command when the unified state changes ("status"), on session start/resume/fork/switch ("session") and on exit ("exit", awaited with a timeout). The state goes to stdin as JSON and into MARE_STATE, MARE_MESSAGE, MARE_SESSION_ID, MARE_SESSION_PATH, MARE_CWD, MARE_SESSION_MODEL. "status" runs are coalesced (at most one per throttle_ms, latest state wins) and skipped when state and message are unchanged; a run is killed after timeout_ms; failures are only logged. |

## mare.store

Defined in `types/mare/store.lua`.

| | |
|---|---|
| `mare.store.open(path, opts)` | Open a session for writing (SPEC §3.6): a non-blocking flock on `<path>.lock` (re-checked against the inode at that path) first, then strict validation of the current format — all under the lock. Unsupported versions are refused unchanged. Fails with "session locked by another process", "session is already open in this process" (a second open here is refused until the first handle is closed) or "session file is corrupt" (file untouched). A torn final entry is cut before the first append. With a resume checkpoint in the session index (length + mtime), only the part after it is validated when it still holds — an optimization that assumes only mare appends; `mare doctor` parses every session in full. Appends are plain writes; `sync = true` (semantic boundaries) fsyncs, and a failed write or fsync truncates back to before it. `append_batch` writes several entries at once; `checkpoint()` records a checkpoint (also done on close); `close()` invalidates the handle immediately. An active snapshot read retains the session lock until that read and any deferred cleanup finish. `existing = true` (resume): a missing file fails with "session file not found" and nothing is created — a stale path never becomes a new, headerless session. The first ordinary handle becomes the active journal; after opening another ordinary handle, `activate()` selects it when the session switches. Switching or closing the active journal discards its pending acknowledgements; with ordinary handles open but none active, the gate refuses calls. Open unrelated/child transcripts with `auxiliary = true`: they neither activate nor gate execution and cannot acknowledge a call. On the active journal, `append(entry, { ack = call_id })` (also supported by `append_batch`) requires a matching entry with `type = "tool_state"`, `state = "started"`, and `call_id = call_id`; it implies `sync`. The host admits that call into `mare.exec.run` once after the write and fsync succeed. `defer_activation = true` opens an ordinary journal without activating it, even when it is the first. `create_new = true` refuses an existing path and creates atomically. |
| `mare.store.read_bound(path, lenient)` | Read a path-bound snapshot (optionally lenient), retaining the identity of the observed source rather than reopening it after selection. Refused inside a tool call. |
| `mare.store.read_fork_snapshot(path, expected_id)` | Read a strict fork snapshot independent of the source writer/lock, optionally requiring the observed session header identity. Refused inside a tool call. |
| `mare.store.read_snapshot(file, revision)` | Read through an independently opened handle verified against the locked writer. An optional revision must belong to this handle and still match its stamp/generation. The native read retains the session lock through deferred cleanup. Refused in tool calls. |
| `mare.store.read_tail_snapshot(file)` | Capture a stable tail and revision from the same locked writer observation. A subsequent full read can use its revision to reject source mutation. Refused inside a tool call. |
| `mare.store.snapshot_matches(file, revision)` | Check both the exact handle identity and its current journal generation/file stamp. A revision from another file returns false. Refused inside a tool call. |
| `mare.store.reserve_staging_attachments(path)` | Exclusively reserve the attachment directory for an unpublished session path. The stage owns cleanup until its owner and every pending write release it. Refused in tool calls and ephemeral read-only sessions. No existing directory is reused or overwritten. |
| `mare.store.read(path, opts)` | Read all entries, lock-free, up to the end as of the call; an unterminated final entry (still being written, or torn) never counts. Strict: any other unparseable line is an error ("session file is corrupt"). `lenient = true` (read-only views of a damaged file) skips bad lines and returns how many. Never migrates or rewrites the file. The file is stat'ed (inode, length, mtime) before and after; if it changed it is read once more — `stable = false` means it still changed, so the result may be incomplete. |
| `mare.store.list(dir)` |  |
| `mare.store.files(path)` | Every file of a session: the session file, its lock file, migration backup, attachments, snapshot journal and sub-agent sessions (`<dir>/agents/<run>/` naming it as parent). |
| `mare.store.delete(path)` | Delete a session and everything in `files(path)` under its lock: refused ("session locked by another process" / "already open in this process") while it is open. The index is the caller's: `index_append({id = id, path = path, deleted = true})` (never rebuild it). |
| `mare.store.dir(cwd)` |  |
| `mare.store.read_from_compaction(path)` | Reverse read back to the latest compaction (and the message it keeps from). Strict and read-only like `read`. |
| `mare.store.read_tail(path, n)` |  |
| `mare.store.search(path, query)` |  |
| `mare.store.index_append(entry)` | After appending to a session file, bring its index row up to date with the file: every field is derived from the file (a catch-up parses only what was appended), `cwd` records where a live writer runs. The row moves to the top when it gained messages; a `name`, `label` or `archive` entry changes its column only. `{id, path, deleted = true}`: the session was deleted, drop its row (and its sub-agents'). Multi-process safe. |
| `mare.store.index_read(opts)` | Sessions from the index, newest first (by `seq`); built from the session files on first use. When the index can't be opened the session files are scanned instead (slower, logged). `scope`: "all" (default), "cwd" (`cwd`, default `mare.cwd`), "project" (the same `project_root`); `archived`: false (default), true, "any"; `kind`: "session" (default: main sessions and forks), "main", "fork", "agent", "any"; `nonempty`: only sessions with messages; `id`, `id_prefix`, `parent`: exact filters; `limit`, `offset`: one page. Returns the page and how many rows match in all. |
| `mare.store.index_warn_unsupported(paths)` |  |
| `mare.store.index_reconcile()` | Make the index agree with the session files: unchanged files are only stat'ed, changed ones caught up, unknown ones added, rows of deleted files dropped (the session plugin runs it in the background at startup). |
| `mare.store.index_rebuild()` | Re-derive every row from the session files in one transaction (order and resume checkpoints kept). Returns the row count. |
| `mare.store.index_notice()` | Why the index had to be rebuilt in this process (a damaged file or a schema version change), once; nil when it wasn't or the reason was handed out. |
| `mare.store.file_contains(path, query)` |  |
| `mare.store.search_sessions(opts, execution)` | Cwd-scoped policy-bound history, ONLY in tool execution context. Cwd comes from the call. Directory and each candidate must satisfy frozen read policy; denied metadata is omitted. No host index. Native session/agents-run containers only, never attachments or links. At most 10000 readable files/directories, nesting 32; headers &lt;=64 KiB. Selected raw snapshots &lt;=32 MiB total / 8 MiB each. Exceeding a budget is QUERY_BUDGET_EXCEEDED, never silent omission. Session/time filters run on authorized headers first, so a narrowed retry can fit the budget. Message text literal FTS5 phrase (unicode61), 1..512 chars (or title_query); query syntax remains inert data. Match-count descending, text-length ascending, time descending, stable id/seq tiebreaks; each session returns its strongest event. Each page has &lt;=20 hits. Opaque cursor binds corpus generation, query and filters; any observed corpus change rejects old cursors as stale. incomplete marks skipped sources. |
| `mare.store.search_events(opts, execution)` | Same authority/bounds/generation as search_sessions; all matching events in one session. seq is the zero-based position in the strict complete-entry snapshot (header is zero). text_offset is a Unicode character offset in the original flattened message text. |
| `mare.store.read_event(opts, execution)` | Exact raw event at an opaque event_id from a hit, plus bounded neighbor summaries. before/after each 0..10. Single event &gt;64 KiB is refused inline (QUERY_EVENT_TOO_LARGE); pass offset/max_bytes for UTF-8 bounded chunked reads. Generation changes reject old event ids; missing/other-cwd/unreadable targets share errors. Does not load or switch sessions. No child-agent traversal. No persistent query cache. |
| `mare.store.trace_session(opts, execution)` | Genuine persisted/live lineage from authorized V2 header.parent_session, never directory inference. Only visible headers enter the projection. An unavailable parent is an anonymous boundary, no hidden parent id/title/path. complete describes the known parent chain, not a global corpus. Max 1000 nodes / descendant depth 32; over-budget/cycles/source changes fail explicitly. |
| `mare.store.trace_event(opts, execution)` | Event surface projection and lineage trace (compaction replacement chains, branch summaries, tool call/result links) for one event by event_id or (session_id, seq). |

## mare.stream

Defined in `types/mare/stream.lua`.

| | |
|---|---|
| `mare.stream.buffer()` |  |
| `mare.stream.coalescer()` |  |

## mare.task

Defined in `types/mare/task.lua`.

| | |
|---|---|
| `mare.task.spawn(fn, ...)` |  |
| `mare.task.sleep(ms, cancel)` |  |
| `mare.task.channel()` |  |
| `mare.task.token()` |  |
| `mare.task.select(...)` | Run functions concurrently; abort losing branches and wait for their Lua tasks to finish before returning the first branch's index and results. Cancelling select requests abort of every branch. A losing branch's cancellation or closing error does not replace the winner. Synchronous code and closing hooks can delay cleanup; separately spawned tasks, blocking work, processes and remote side effects may continue after the Lua task ends. |
| `mare.task.timeout(ms, fn, ...)` | On timeout, closes the callback's Lua scope before returning false, including in a tool context. Independently spawned work and blocking operations can still outlive the callback. |
| `mare.task.now()` |  |
| `mare.task.call_sync(fn, ...)` | Synchronous call in the same execution context; yielding is an error. |
| `mare.task.publish(fn, ...)` | Host-only synchronous publication. A thrown error or yield poisons readiness before returning. Does not roll back callbacks/IO; prepare everything before publishing. |
| `mare.task.fail_session(reason)` | Host-only unrecoverable publication diagnostic; blocks future admission until rebuilt. |
| `mare.task.session_error()` | Current unrecoverable session publication diagnostic, or nil when healthy. |
| `mare.task.spawn_completion(ctx, fn)` | Start a completion task owned by ctx. Registration failure poisons the Host synchronously. Refused in tool contexts, including full-access/inherited tools. |
| `mare.task.clock()` |  |
| `mare.task.is_token(value)` |  |
| `mare.task.yield()` |  |

## mare.text

Defined in `types/mare/text.lua`.

| | |
|---|---|
| `mare.text.redact(value)` | Redact credential-looking strings and sensitive keys in tables recursively. |
| `mare.text.regex(pattern)` |  |
| `mare.text.truncate(s, opts)` |  |
| `mare.text.cut(s, n, opts)` | The first (`keep = "head"`, default) or last `n` units of `s`, never splitting a UTF-8 sequence. `unit = "bytes"` (default): at most `n` bytes, the cut moved inward to a character boundary; `unit = "chars"`: `n` code points (raw bytes when `s` isn't valid UTF-8). |
| `mare.text.tokens(s)` | The one token estimate (compaction, /context, providers): a string is bytes / 4; a table is its JSON size with each inline image counted as `image_tokens`, not its base64 payload. |
| `mare.text.yaml(s)` | Parse the first document of a YAML 1.2 stream (yaml-rust2) into Lua values. |
| `mare.text.frontmatter(text)` | A leading `---` YAML block (SKILL.md, prompt templates). BOM and CRLF are normalised; a block that isn't valid YAML is read as `key: value` lines and `warning` says why. |
| `mare.text.width(s)` |  |
| `mare.text.trunc_width(s, w)` |  |
| `mare.text.sanitize(s)` |  |
| `mare.text.fuzzy(query, items, limit)` |  |
| `mare.text.replace(content, old, new, all)` |  |
| `mare.text.apply_patch(patch, opts)` |  |
| `mare.text.diff(old, new, opts)` | Unified diff of two texts (`context` lines around each hunk, default 3; `a/<path>` and `b/<path>` headers), with the added and removed line counts (as `diff_stats`) and the longer side's line count (`ui.Diff{unified=, lines=}`) from the same diff. |
| `mare.text.diff_stats(old, new)` |  |
| `mare.text.split_lines(s, from, to)` | Lines of `s` (`\n` or `\r\n` ends one; a final line break adds no empty line) and their count. With `from` only lines from..to (1-based, inclusive, `to` default the last) are returned, so a window of a big text builds only its own strings; `total` counts all. |
| `mare.text.is_utf8(s)` | Whether `s` is valid UTF-8 (what strict `utf8.len` accepts), checked in Rust. |
| `mare.text.shell_split(cmd)` | POSIX-shell word splitting (nil when quoting is malformed) and whether the command uses compound syntax outside quotes (`;` `&` `\|` `<` `>` newline, `$(…)`, backticks). Command rules must never match a compound command by its first words. |
| `mare.text.shell_parse(cmd, opts)` | Parse a shell command into plain-word segments joined by `&&` `\|\|` `;` `\|` (SPEC §5.9 part five). `analyzable = false` (with `reason`) for substitutions, expansions, subshells, redirections other than fixed sinks (`/dev/null`, `2>&1`), `eval`, nested shells beyond one `bash -c '…'` level, syntax errors, unknown syntax or an exhausted budget. `script` is the inner script of a `bash -lc '…'` / `pwsh -Command '…'` wrapper. PowerShell uses a conservative lexer (plain words, `\|`, `;` only). `safe_sinks`: extra fixed redirect targets that keep a command analyzable (e.g. "/dev/stderr"). Each segment's `unwrapped` is for conservative denial/prompt matching, never allow rules. |
| `mare.text.dangerous(cmd, opts)` | Built-in dangerous-command rules (Codex command_safety; SPEC §5.9 part 5.5): the rule a command hits ("forced_rm": rm -f/--force or find -delete anywhere, through sudo/env/trap/ bash -c/heredocs/command/exec/nohup/timeout/xargs/find -exec; a script too long to parse or with a syntax error falls back to a plain word scan, so it fails closed; "windows_force_delete": Remove-Item -Force, del /f, rd /s /q — on Windows or for PowerShell), or nil; plus every literal command in the script (argv lists) so plugins can add their own. |
| `mare.text.retain(s, opts)` | UTF-8 safe head/tail preview; suffix is kept intact inside both budgets. Errors if it cannot fit. |

## mare.tool

Defined in `types/mare/config.lua`.

| | |
|---|---|
| `mare.tool.command(def)` | Register a tool that runs a command template (SPEC §5.6). |
| `mare.tool.describe(name, text)` | Override the model-facing description of a tool. |

## mare.tools

Defined in `types/mare/config.lua`.

| | |
|---|---|
| `mare.tools.disable(names)` |  |

## mare.workspace

Defined in `types/mare/workspace.lua`.

| | |
|---|---|
| `mare.workspace.dirs()` | Return the active workspace directories (primary root first). |
| `mare.workspace.add(dir)` | Add a workspace directory (resolved via `mare.fs.resolve`); returns true if newly added. |
| `mare.workspace.remove(dir)` | Remove an added workspace directory (the primary root cannot be removed). |
| `mare.workspace.contains(p)` | Whether path `p` lies inside any active workspace directory. |
