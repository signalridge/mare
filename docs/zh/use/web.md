# 本地 WebSocket 与 HTTP 监听

mare 内置了带鉴权的宿主 HTTP/WebSocket 监听服务（`--web` / `webserver`），用来暴露基于 WebSocket 的 mare RPC 协议 3.3（JSON-RPC 2.0 信封）、插件注册的 HTTP 路由，以及插件声明的静态资源（`web = { dir }`）。`mare` 二进制本身不内嵌前端界面；当以 `--web` 或 `--web-listen` 启动且未检测到已挂载 `/` 或 `/ui` 的 Web UI 插件时，会自动安装 `signalridge/mare-web`（`webserver.ui_package`），除非传入 `--no-web-ui`、设置 `webserver.auto_install = false`，或在尚未克隆时设置了 `MARE_OFFLINE=1`。当 `/` 和 `/ui` 均未挂载 Web UI 插件时，对 `/`、`/ui` 与 `/ui/` 的 `GET`/`HEAD` 请求会直接以 `200 OK` 返回内置恢复指引页面（仅当插件挂载了 `/ui` 而未挂载 `/` 时，`/` 才会返回 `303 See Other` 重定向到 `/ui/`）。

在浏览器中登录和使用，见 [Web 界面](web-ui.md)。

## 启动监听服务

在交互式终端中，`--web`、`--web-listen`、可信 `init.lua` 中的 `webserver.enabled = true` 以及 `/web on` 会在 TUI 会话内启动**只读**监听服务。浏览器客户端可以观看对话记录、流式输出、组件、状态栏、工作指示、与终端同步的实时输入框文本与光标位置以及信息浮层，控制权始终留在终端：响应权（responder）、审批、提问、插话（steer）、取消、选项修改及其他写操作都会在服务端被拒绝。终端标题、终端弹窗（如审批与选择对话框）以及本地路径图片内容不会显示给查看器。只读监听服务上，插件注册的路由仅响应 `GET` 和 `HEAD`，其他方法返回 `403`。`/web on` 不会自动安装 Web UI 包；若尚未安装，请在启动时传入 `--web` 或手动安装。执行 `/web` 可查看地址和观看人数，`/web off` 会停止监听并断开已连接的查看器，`mare web url` 可获取带令牌的登录链接。如果端口已被占用，TUI 会给出提示并继续运行。

在非交互式终端（例如 stdin/stdout 被管道重定向）运行 `mare --web` / `mare --web-listen`，或显式传入 `--rpc` / `--mode rpc` 时，mare 会以 RPC 模式运行，浏览器客户端拥有完整控制权：

```sh
mare --web                          # TTY 中以 TUI 只读查看模式启动；非交互环境以 RPC 模式启动（127.0.0.1:0）
mare --web --no-web-ui              # 跳过自动安装 signalridge/mare-web
MARE_OFFLINE=1 mare --web           # 离线时跳过克隆；提供 /ui/ 恢复页面
mare --web-listen 127.0.0.1:7432    # 绑定指定的 HOST:PORT
mare --web-listen "[::1]:7432"      # IPv6 字面地址须用 [...] 括起
mare --rpc                          # RPC 模式（webserver.enabled = true 时同时启动监听）
```

`--web-listen` 传入 IPv6 字面地址时必须写成 `[HOST]:PORT` 形式（未加方括号的 IPv6 地址会以退出码 `2` 报错）。

```lua
-- ~/.config/mare/init.lua
mare.setup {
  webserver = {
    enabled = true,
    auto_install = true,            -- 设为 false 可关闭自动拉取 mare-web
    host = "127.0.0.1",
    port = 7432,
  },
}
```

RPC 模式下启动后，mare 会打印监听地址、`/readyz` 探针地址、WebSocket RPC 地址（`ws://.../rpc` 或 `wss://.../rpc`），以及宿主令牌文件路径，绝不直接打印原始令牌或 `?token=` 链接。TUI 模式下不会向 stderr 输出，监听地址和令牌也不会写入 `mare.log`、会话文件或 `/report`。需要获取当前运行中监听服务的带令牌登录链接时，执行：

```sh
mare web url
```

在浏览器打开该 `?token=...` 链接会换取会话 Cookie 并重定向去掉地址栏里的 `?token=`，但宿主令牌本身并非一次性，在轮换前一直有效，请勿当作一次性链接分享。

## 内置端点

| 路径 | 需要鉴权 | 作用 |
|---|---|---|
| `/readyz`、`/healthz` | 否 | 健康检查：`GET` 返回 `{"status":"ready"}`，`HEAD` 返回 `200` 且响应体为空 |
| `/rpc`、`/`（WebSocket 升级） | 是 | 双向 mare RPC 协议 3.3 流，使用 JSON-RPC 2.0 信封（每个文本帧一个 JSON 对象，单条消息上限 `64 MiB`；二进制帧以 `1003` 关闭）。连接关闭或断开时会自动取消未完成回调并释放该连接持有的订阅与注册项 |
| 插件路由（`webserver.register_route`） | 是 | Lua 插件或 RPC 注册的动态 HTTP 路由（支持 `GET`、`POST`、`PUT`、`PATCH`、`DELETE`、`HEAD`、`ANY`，最多 256 条，默认请求体上限 `16 MiB`） |
| 静态资源（`web = { dir }`） | 是 | 插件声明或 `webserver.register_assets` 挂载的静态目录（最多 64 个挂载，单文件上限 `32 MiB`） |
| `/`、`/ui`、`/ui/` 恢复页面 | 是 | `/` 与 `/ui` 均未挂载前端插件时直接返回（`200 OK`）的内置安装/恢复指引页（当插件挂载了 `/ui` 而未挂载 `/` 时，`/` 返回 `303` 重定向到 `/ui/`） |

插件路由不能覆盖 `/readyz`、`/healthz` 和 `/rpc`。图片资源与提示词图片附件单张上限为 `8 MiB`（图片缓存上限 `32 MiB`）。

## 鉴权与令牌轮换

除 `/readyz` 和 `/healthz` 之外的所有请求都必须通过鉴权：

1. **宿主令牌**：默认生成 32 字节 OS-CSPRNG 随机令牌，保存在 `~/.local/state/mare/host/token`（Unix 下权限 `0600`，Windows 下使用受限 ACL）。也可以在 `init.lua` 设置静态 `webserver.token` 字符串；`webserver.token = false` 会被拒绝启动。
2. **浏览器 Cookie 交换**：用浏览器打开 `GET <url>/?token=<token>` 时，服务会下发 `HttpOnly; SameSite=Strict` 会话 Cookie（启用 TLS 时附带 `Secure`），并返回 `303` 重定向以抹掉地址栏里的 `?token=`。该重定向只隐藏地址栏参数，不会使宿主令牌失效。
3. **API 与 WebSocket 客户端**：通过 `Authorization: Bearer <token>`、`X-Mare-Token: <token>` 请求头、会话 Cookie，或在 WebSocket 握手时附带 `?token=<token>` 鉴权。

在命令行轮换运行时令牌文件：

```sh
mare token rotate
```

`mare token rotate` 会更新 `~/.local/state/mare/host/token` 并立即使旧文件令牌失效；使用旧文件令牌建立的活跃 WebSocket 连接会在撤销检查时收到关闭码 `4001` 并断开。如果监听器配置的是静态字符串 `webserver.token`，它将继续使用该静态字符串，不受文件轮换影响。

### 启动与轮换前置检查（`fs_host_protect`）

监听启动和 `mare token rotate` 都会检查当前沙箱后端是否支持 `fs_host_protect`（防止沙箱内命令读取 `<state>/host/` 与 `<state>/web/`）。如果后端不支持（例如 Linux 未安装 `bubblewrap`，或 Windows 未完成增强沙箱安装），服务会在创建文件或启动监听前直接报 `SANDBOX_INSUFFICIENT` 并拒绝启动。

可以按需安装 `bwrap`（Linux）或执行 `mare sandbox setup`（Windows），改用静态令牌，或显式接受该缺口：

```lua
mare.setup {
  webserver = { accept_partial = { "fs_host_protect" } },
}
```

```sh
mare token rotate --accept-partial fs_host_protect
```

## Host、Origin 与 TLS 校验

鉴权前先校验 `Host` 与 `Origin` 请求头：

- 非环回 TLS / 明文 HTTP：非环回绑定（包括 `0.0.0.0`、`[::]`、`*` 等通配地址及主机名）必须配置 `tls_cert` 与 `tls_key`，或显式设置 `plain_http = true`；环回绑定（`127.0.0.1`、`[::1]`、`localhost`）无需 TLS 或 `plain_http = true`。通配绑定时，`mare web url` 会输出本机环回链接（`127.0.0.1` 或 `[::1]`）。
- `Host` 校验：环回绑定接受环回 `Host`；非环回具体绑定自动信任所绑定的 IP 与端口，反代、通配访问或自定义域名须写入 `trusted_hosts`。
- `Origin` 校验：带 `Sec-Fetch-Site: cross-site` 的请求先于 `allowed_origins` 直接返回 `403`；其余跨源浏览器请求须在 `allowed_origins` 白名单内。

### 容器用法与公开部署

- **容器内绑定**：通过 `--web-listen`（或 `webserver.host`）绑定监听地址，并配合 TLS 或 `plain_http = true`（例如 `0.0.0.0:7432` 或具体网卡 IP）：

```sh
mare --web-listen 0.0.0.0:7432 --set webserver.plain_http=true
```

- **公开部署**：不要将监听服务直接暴露到公网。请保持监听在环回地址（`127.0.0.1`）或私网网卡上，通过 SSH 隧道（例如 `ssh -L 7432:127.0.0.1:7432 user@host`）或私有 mesh 网络（如 Tailscale、WireGuard）访问，或在具体网卡绑定前配置 TLS 并显式填写 `trusted_hosts` 与 `allowed_origins`。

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

## 挂载插件资源与路由

插件可以在定义表的 `web` 字段（或 `mare-plugin.toml` 的 `[web]`）中声明静态目录、`build_manifest`（如 `web-build.json`）以及声明式 `panels`，也可以通过 `webserver` 服务注册动态接口：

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

- **不可变资源索引（`web-build.json`）与缓存策略**：通过 `build_manifest`（`schema_version = 1`、规范摘要 `mare-dist-v1`）校验的资源会在内存建立只读快照索引，并通过 `/_mare/assets/v1/<dist-hex>/<path>` 提供不可变访问。该路径下的非 HTML 资源返回 `Cache-Control: private, max-age=31536000, immutable`，而 HTML、面板入口页及 SPA 回退页统一返回 `Cache-Control: no-store`。同一来源与资源根目录下若存在规格冲突的同名面板，会报告 `webserver.panel_conflict` 并停止发布该冲突面板。
- **来源状态（`provenance_status`）**：`webserver.list_assets` 会报告每个挂载的 `dist_digest`、`asset_epoch`、`content_hash_status`（`matched` / `mismatch` / `skipped` / `absent`）和 `provenance_status`（`release_verified` / `commit_pin` / `local_dev` / `unverified` / `mismatch`）。`web-build.json` 校验失败时将拒绝提供文件服务。
- **保留前缀**：动态路由和资源挂载 `prefix` 均禁止注册在 `/_mare` 命名空间下。

静态挂载和路由由 `HostManager` 跨会话统一维护，在所属插件或会话销毁时自动撤销。

## 相关页面

- [mare RPC 协议 3.3](../integrate/rpc.md)：`/rpc` 端点使用的完整协议
- [选项](../configure/options.md)：`webserver` 全部字段与默认值
- [插件](../extend/plugins.md)：插件生命周期与 `web` 声明字段
