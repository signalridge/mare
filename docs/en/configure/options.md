# Options

Core options set with `mare.setup { ... }` in `init.lua`, `MARE_<NAME>` in the environment, or `--set name=value` on the command line.

> This page is generated from the code by `scripts/gen_docs.py`. Do not edit it by hand.

Plugin options are set with `mare.plugin("name", { ... })`; `/config` shows every value in a running session together with the layer and the file and line it came from.

| Option | Type | Default | Description |
|---|---|---|---|
| `agents` | table | `{ max_active = 16, max_depth = 4 }` | root-shared subagent limits: non-negative integers max_active (all live descendant threads) and max_depth (edges from root); zero disables delegation |
| `border` | string | `"rounded"` | panel/popup borders: rounded\|single\|double\|thick\|hidden |
| `cache_retention` | string | `"short"` | prompt cache retention tier: none\|short\|long (default short) |
| `char_widths` | table |  | display width overrides { { from = 0x2600, to = 0x26FF, width = 2 }, { char = "⚡", width = 1 }, … } |
| `copy` | table |  | /copy (SPEC §6.5.2): { always_full = true } skips the code-block picker and copies the whole response |
| `editor` | string |  | editor for Ctrl+G (default $VISUAL / $EDITOR) |
| `effort` | string |  | **Invocation only.** invocation-only model effort override |
| `fallback_models` | table |  | up to 3 models (provider/id or alias) tried in order when the current one is overloaded, missing or out of quota |
| `favorite_models` | table |  | models (provider/id or alias) the model-cycle key steps through; without it, the recently used models |
| `flavor` | string | `"auto"` | theme flavor: auto (OSC 11 background query)\|dark\|light\|installed name |
| `flavor_dark` | string | `"dark"` | flavor selected by auto on a dark or unknown terminal background |
| `flavor_light` | string | `"light"` | flavor selected by auto on a light terminal background |
| `icons` | string |  | icon set: nerd\|unicode\|ascii (default: auto-detect) |
| `images_protocol` | string |  | terminal image protocol: kitty\|iterm2\|sixel\|none (default: detected) |
| `key_conflicts` | table |  | extra known key conflicts { { key = "ctrl+tab", terminal = "ghostty"\|"any", by = "…", fix = "…" }, … } (appended to the built-in table) |
| `keys` | table |  | key -&gt; action shorthand |
| `logo` | boolean or string |  | startup logo on a new session: true (pixel logo) \| false \| "compact" (one line) |
| `lua_memory_mb` | number | `512` | Lua VM memory limit in MiB (0 disables the limit) |
| `markdown` | table |  | Markdown rendering: { glyphs = { bullet1 = "•", rule = "─", … }, code_line_numbers = false } |
| `model` | string |  | model as provider/id |
| `models` | table |  | per-model overrides |
| `net` | table | `{ fake_ip = "off" }` | network authorization: { fake_ip = "off"\|"auto" } ("off" default; "auto" recognizes fake-IP 198.18.0.0/15 resolution shape and relaxes non-public checks for it) |
| `news` | boolean | `true` | after mare or an enabled extra is upgraded, show its NEWS.md once in the scrollback |
| `paste_burst` | boolean |  | treat a fast stream of keys as a paste (an Enter inside it inserts a newline); default on Windows only, where pastes aren't bracketed |
| `peer` | boolean or table |  | peer socket + registry (SPEC §5.11): false disables; { name = "...", allow = { "prompt", "events", ... } } names the session and opens methods beyond the peer defaults; inbound messages always wait for the user |
| `perf` | table |  | cache sizes (entries, SPEC §6.7) { highlight_cache = 256, markdown_cache = 128, wrap_cache = 1024, preview_cache = 256 } |
| `permission` | string |  | permission preset: read-only\|auto\|full-access (default: the permissions plugin's `preset`) |
| `pkg` | table | `{ allow_insecure = false, concurrency = 8, timeout = 120, url_format = "https://github.com/%s.git" }` | packages (SPEC §3.3): { url_format = "https://github.com/%s.git" (short names), allow_insecure = false (http://, git://), timeout = 120 (seconds per git operation), concurrency = 8 (parallel fetches), extras_sources = { "owner/repo", … } (more extras catalogs) } |
| `policy_timeout_ms` | number | `30000` | default timeout for policy/rewrite listeners without explicit timeout_ms (ms) |
| `prompt` | string | `"❯"` | input prompt symbol |
| `providers` | table |  | providers (mare.provider): { base_url, api_key, headers, query_params, retries, stream_idle_timeout_ms, connect_timeout_ms, wire_api, login_hint, proxy, supports_web_search, web_search, web_search_config, cache_retention, supports_long_cache_retention, supports_prompt_cache_key } |
| `reduce_motion` | boolean | `false` | no spinner animation or other motion: static status text instead (SPEC §6.5) |
| `shutdown_grace_ms` | number | `4000` | grace period (ms) for cooperative tasks during host shutdown before process-tree termination |
| `slow_callback_ms` | number | `2` | Lua callback busy-time threshold in ms for slow-callback warnings and /profile callback timing aggregation |
| `slow_callback_record_ms` | number | `1000` | Lua callback busy-time threshold in ms above which individual slow callbacks are recorded in /profile |
| `slow_callback_table_rows` | number | `100` | maximum number of (plugin, event) rows shown in the /profile callback timing table |
| `spinner` | table |  | spinner glyphs: a list { "a", "b", … } or { frames = {…}, still = "•" } (still: the marker under reduce_motion); default braille |
| `terminal` | table | `{ ambiwidth = "single", color = "auto", probe = { background = true, enabled = true } }` | terminal capability, probing, and ambiwidth configuration (`terminal.{ambiwidth,color,probe.{enabled,background}}`) |
| `terminal_caps` | table |  | terminal capability overrides { { match = { TERM_PROGRAM = "…" }, caps = { sync = false, … } }, … }; ui/caps listeners may also adjust them |
| `theme` | table |  | named style overrides { MareX = spec } |
| `trust_default` | string | `"ask"` | project trust for a folder with no saved decision (after --approve/--no-approve and trust/resolve plugins): ask\|trust\|distrust |
| `ui` | table | `{ layout = { regions = {  } }, working = { glyph = "swell", preset = "combined" } }` | UI configuration: { layout = { ... }, working = ... } |
| `update_check` | boolean | `true` | check GitHub releases for a newer mare (at most daily, interactive sessions; nothing else is sent) |
| `watchdog_ms` | number | `10000` | **Invocation only.** per-callback limit for Lua that never yields (ms). CLI/env only: --set watchdog_ms=… or MARE_WATCHDOG_MS (the watchdog starts before init.lua, so a value written in init.lua has no effect) |
| `webserver` | table | `{ accept_partial = {  }, allowed_origins = {  }, enabled = false, header_read_timeout_ms = 30000, host = "127.0.0.1", max_connections = 256, plain_http = false, port = 0, remote_admin = false, trusted_hosts = {  }, ws_max_frame_bytes = 16777216, ws_max_message_bytes = 67108864, ws_ping_interval_ms = 15000, ws_pong_timeout_ms = 10000 }` | Host HTTP/WebSocket RPC listener (SPEC §5.13): { enabled, host, port, token?, trusted_hosts, allowed_origins, remote_admin, tls_cert?, tls_key?, plain_http?, max_connections, header_read_timeout_ms, ws_max_message_bytes, ws_max_frame_bytes, ws_ping_interval_ms, ws_pong_timeout_ms, accept_partial } |
| `working_indicator` | string or table |  | alias for `ui.working`: a preset (spinner \| codex \| cc \| kimi \| combined \| shimmer \| pulse \| dots \| wave \| foam \| sail \| sea) or override table |
