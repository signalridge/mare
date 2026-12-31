# Local WebSocket and HTTP listener

mare includes an authenticated host HTTP/WebSocket listener (`--web` / `webserver`) that exposes mare RPC protocol 3.3 (JSON-RPC 2.0 envelope) over WebSocket, plugin HTTP routes, and declarative static web assets (`web = { dir }`). The `mare` binary does not embed a frontend app itself; instead, when you launch `--web` or `--web-listen` and no web UI plugin mounting `/` or `/ui` is already configured or installed, mare automatically installs `signalridge/mare-web` (`webserver.ui_package`) unless you pass `--no-web-ui`, set `webserver.auto_install = false`, or set `MARE_OFFLINE=1` (when not already cloned). When no web UI plugin is mounted at `/` or `/ui`, `GET`/`HEAD` on `/`, `/ui`, and `/ui/` serve a built-in recovery page directly with `200 OK` (`/` only returns `303 See Other` to `/ui/` when a web UI plugin mounts `/ui` without mounting `/`).

To sign in and work from the browser, see [Web UI](web-ui.md).

## Starting the listener

In an interactive terminal, `--web`, `--web-listen`, `webserver.enabled = true` (in a trusted `init.lua`), and `/web on` start the listener inside the TUI session as **view-only**. Browser clients can watch the transcript, streaming output, widgets, status, working line, live editor text and cursor (synced from the TUI editor), and info overlays, while the terminal keeps control: responder leases, approvals, prompts, steering, cancellation, option changes, and other mutating RPC methods are refused server-side. Terminal title, terminal dialogs (such as approvals and selections), and local-path image contents are not shown to viewers. Registered plugin routes serve only `GET` and `HEAD` on a view-only listener; other methods return `403`. `/web on` does not install the web UI package automatically — pass `--web` at startup or install the package if `/ui/` is not yet present. Run `/web` to check the address and viewer count, `/web off` to stop the listener and close connected viewers, or `mare web url` to obtain the authenticated login link. If the configured port is already in use, the TUI reports the error and continues normally.

When you run `mare --web` / `mare --web-listen` without an interactive terminal (for example piped stdin/stdout), or pass `--rpc` / `--mode rpc`, mare runs in RPC mode where authenticated browser clients have full control:

```sh
mare --web                          # TUI viewer in a TTY, or RPC server when non-interactive (127.0.0.1:0)
mare --web --no-web-ui              # skip automatic signalridge/mare-web installation
MARE_OFFLINE=1 mare --web           # skip cloning when offline; serves /ui/ recovery page
mare --web-listen 127.0.0.1:7432    # binds an explicit HOST:PORT
mare --web-listen "[::1]:7432"      # wrap IPv6 hosts in [...]
mare --rpc                          # RPC mode (starts the listener when webserver.enabled = true)
```

`--web-listen` requires `[HOST]:PORT` bracket syntax for IPv6 literals (unbracketed IPv6 addresses exit `2`).

```lua
-- ~/.config/mare/init.lua
mare.setup {
  webserver = {
    enabled = true,
    auto_install = true,            -- set false to disable automatic mare-web bootstrap
    host = "127.0.0.1",
    port = 7432,
  },
}
```

In RPC mode, when the listener starts, mare prints the listening URL, the `/readyz` probe URL, the WebSocket RPC URL (`ws://.../rpc` or `wss://.../rpc`), and the host token file path — never the raw token or a `?token=` URL. In TUI mode nothing is printed to stderr and the listener address and token are never written to `mare.log`, the session file, or `/report`. To print the authenticated login link for the running listener, run:

```sh
mare web url
```

Opening that `?token=...` URL in a browser exchanges it for a session cookie and redirects to remove `?token=` from the address bar, while the host token itself stays reusable until rotated.

## Built-in endpoints

| Path | Auth required | Purpose |
|---|---|---|
| `/readyz`, `/healthz` | No | Health check: `GET` returns `{"status":"ready"}`, `HEAD` returns status `200` with an empty body |
| `/rpc`, `/` (WebSocket upgrade) | Yes | Bidirectional mare RPC protocol 3.3 stream using JSON-RPC 2.0 envelopes (`one JSON object per text frame`, max `64 MiB` message size; binary frames close with `1003`). Closing or dropping the socket cancels pending callbacks and releases connection-owned subscriptions and registrations |
| Plugin routes (`webserver.register_route`) | Yes | Dynamic HTTP handlers registered by Lua plugins or RPC (`GET`, `POST`, `PUT`, `PATCH`, `DELETE`, `HEAD`, `ANY`; max 256 routes, `16 MiB` default max request body) |
| Static assets (`web = { dir }`) | Yes | Static files mounted by plugins or `webserver.register_assets` (max 64 mounts, `32 MiB` max per file) |
| `/`, `/ui`, `/ui/` recovery page | Yes | Built-in setup/recovery page served directly (`200 OK`) when no web UI plugin mounts `/` or `/ui` (when a plugin mounts `/ui` without `/`, `/` redirects with `303` to `/ui/`) |

Plugin routes cannot override `/readyz`, `/healthz`, or `/rpc`. Image resources and prompt image attachments are capped at `8 MiB` per image (`32 MiB` image cache).

## Authentication and token rotation

Every request other than `/readyz` and `/healthz` requires authentication:

1. **Host token**: By default, mare generates a 32-byte OS-CSPRNG token stored in `~/.local/state/mare/host/token` (`0600` on Unix, restricted ACL on Windows). You can also set a static `webserver.token` string in `init.lua`; `webserver.token = false` is refused.
2. **Browser cookie exchange**: Opening `GET <url>/?token=<token>` sets an `HttpOnly; SameSite=Strict` session cookie (with `Secure` when TLS is active) and redirects (`303`) to strip `?token=` from the browser URL. This hides the token from the address bar; it does not make the token single-use.
3. **API / WebSocket clients**: Pass `Authorization: Bearer <token>`, `X-Mare-Token: <token>`, the session cookie, or `?token=<token>` on WebSocket upgrade.

Rotate the runtime host token file from the shell:

```sh
mare token rotate
```

`mare token rotate` updates `~/.local/state/mare/host/token` and invalidates the previous file token immediately. Active WebSocket connections authenticated with that file token close with WebSocket close code `4001` on their next revocation check. Listeners configured with a static `webserver.token` string continue using that string and are unaffected by file rotation.

### Startup and rotation check (`fs_host_protect`)

When starting the listener or running `mare token rotate`, mare verifies that the active sandbox backend can hide `<state>/host/` and `<state>/web/` from sandboxed commands (`fs_host_protect`). If the backend cannot protect them (for example on Linux without `bubblewrap`, or Windows without enhanced sandbox setup), startup fails with `SANDBOX_INSUFFICIENT` before creating the files or starting the listener.

To resolve that refusal, install `bwrap` (Linux) or run `mare sandbox setup` (Windows), switch to a static token if appropriate, or explicitly accept the missing protection:

```lua
mare.setup {
  webserver = { accept_partial = { "fs_host_protect" } },
}
```

```sh
mare token rotate --accept-partial fs_host_protect
```

## Host, Origin, and TLS checks

`Host` and `Origin` headers are checked before authentication:

- Non-loopback TLS / plain HTTP: Non-loopback binds (including wildcards such as `0.0.0.0`, `[::]`, or `*`, and hostnames) require `tls_cert` and `tls_key` unless you set `plain_http = true`. Loopback binds (`127.0.0.1`, `[::1]`, `localhost`) do not require TLS or `plain_http = true`. For wildcard binds, `mare web url` prints the local loopback URL (`127.0.0.1` or `[::1]`).
- `Host` check: Loopback binds accept loopback `Host` headers. Concrete non-loopback binds trust their bound IP and port automatically; list reverse-proxied, wildcard-accessed, or custom hostnames in `trusted_hosts`.
- `Origin` check: `Sec-Fetch-Site: cross-site` returns `403` before `allowed_origins` is checked. Other cross-origin browser requests require an entry in `allowed_origins`.

### Containers and public deployment

- **Containers**: Pass `--web-listen` (or `webserver.host`) with TLS or `plain_http = true` (for example `0.0.0.0:7432` or a specific container IP):

```sh
mare --web-listen 0.0.0.0:7432 --set webserver.plain_http=true
```

- **Public deployment**: Do not expose the listener directly to the public internet. Keep mare bound to loopback (`127.0.0.1`) or a private interface and reach it through an SSH tunnel (for example `ssh -L 7432:127.0.0.1:7432 user@host`) or a private mesh network (such as Tailscale or WireGuard), or place TLS in front of a concrete interface bind with explicit `trusted_hosts` and `allowed_origins`.

```lua
mare.setup {
  webserver = {
    enabled = true,
    host = "192.168.1.20",
    port = 8443,
    tls_cert = "/etc/mare/cert.pem",
    tls_key = "/etc/mare/key.pem",
    trusted_hosts = { "mare.internal:8443" },
    allowed_origins = { "https://mare.internal:8443" },
  },
}
```

## Serving plugin assets and routes

Plugins can mount static directories, a verified `build_manifest` (such as `web-build.json`), and declarative `panels` on their plugin definition table (or under `[web]` in `mare-plugin.toml`), or register dynamic handlers through the `webserver` service:

```lua
return {
  name = "my-panel",
  web = {
    dir = "dist",
    prefix = "/panel",
    index = "index.html",
    fallback = "index.html",
    build_manifest = "web-build.json",
    panels = {
      {
        panel_id = "overview",
        title = "Overview",
        slot = "sidebar",
        entry = "panels/overview.html",
        scope = "session",
      },
    },
  },
  inject = { "webserver" },
  apply = function(ctx)
    ctx.webserver:register_route("/api/ping", {
      method = "GET",
      handle = function()
        return { status = 200, headers = { ["content-type"] = "application/json" }, body = '{"ok":true}' }
      end,
    })
  end,
}
```

- **Verified asset index (`web-build.json`) and caching**: Mounts with a valid `build_manifest` (`schema_version = 1`, canonical `mare-dist-v1` `dist_digest`) are verified into an immutable snapshot index and served under `/_mare/assets/v1/<dist-hex>/<path>`. Non-HTML files on `/_mare/assets/v1/` send `Cache-Control: private, max-age=31536000, immutable`; HTML files, declared panel entries, and SPA fallbacks always send `Cache-Control: no-store`. Conflicting normalized panel specs for the same active source and asset root emit `webserver.panel_conflict` and stop publishing the conflicting panel.
- **Provenance tracking (`provenance_status`)**: `webserver.list_assets` exposes each mount's `dist_digest`, `asset_epoch`, `content_hash_status` (`matched` | `mismatch` | `skipped` | `absent`), and `provenance_status` (`release_verified` | `commit_pin` | `local_dev` | `unverified` | `mismatch`). Any mount whose `web-build.json` verification fails refuses to serve static files.
- **Reserved namespace**: Dynamic routes and asset `prefix` mounts cannot register under `/_mare`.

Active mounts and routes stay registered across the `HostManager` and are cleaned up automatically when the owning plugin or session disposes.

## Related

- [mare RPC protocol 3.3](../integrate/rpc.md) for the protocol spoken over `/rpc`
- [Options](../configure/options.md) for every `webserver` field and default
- [Plugins](../extend/plugins.md) for plugin lifecycle and `web` definitions
