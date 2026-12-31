//! Default web UI package detection and optional injection when `--web` / `--web-listen` is used.

fn is_shell_ui_prefix(prefix: &str) -> bool {
    let trimmed = prefix.trim();
    !trimmed.is_empty() && matches!(trimmed.trim_end_matches('/'), "" | "/ui")
}

fn manifest_has_shell_ui(m: &mare_plugin_manager::Manifest) -> bool {
    m.web.as_ref().is_some_and(|w| w.prefix.as_deref().is_some_and(is_shell_ui_prefix))
}

fn plugin_enabled(config: &serde_json::Value, name: &str) -> bool {
    config
        .get("plugins")
        .and_then(|v| v.as_object())
        .and_then(|m| m.get(name))
        .and_then(|v| v.get("enabled"))
        .and_then(|v| v.as_bool())
        != Some(false)
}

fn new_web_inspect_lua() -> Option<mlua::Lua> {
    let lua = mlua::Lua::new_with(
        mlua::StdLib::TABLE | mlua::StdLib::STRING | mlua::StdLib::MATH | mlua::StdLib::UTF8,
        mlua::LuaOptions::default(),
    )
    .ok()?;
    lua.set_hook(mlua::HookTriggers::new().every_nth_instruction(50_000), |_, _| {
        Err(mlua::Error::runtime("web UI inspection instruction limit exceeded"))
    })
    .ok()?;
    Some(lua)
}

fn lua_plugin_web_meta(lua: &mlua::Lua, path: &std::path::Path) -> Option<(Option<String>, Option<String>)> {
    let bytes = std::fs::read(path).ok()?;
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    let env = lua.create_table().ok()?;
    let guard = lua.create_table().ok()?;
    let allow =
        mare_shared::lua::reg::internal_sync_fn(lua, |lua, (_, key): (mlua::Value, String)| match key.as_str() {
            "assert" | "error" | "ipairs" | "math" | "next" | "pairs" | "pcall" | "select" | "string" | "table"
            | "tonumber" | "tostring" | "type" | "utf8" | "xpcall" => lua.globals().get::<mlua::Value>(key),
            other => Err(mlua::Error::runtime(format!("forbidden top-level global `{other}`"))),
        })
        .ok()?;
    guard.set("__index", allow).ok()?;
    guard
        .set(
            "__newindex",
            mare_shared::lua::reg::internal_sync_fn(lua, |_, _: mlua::MultiValue| -> mlua::Result<()> {
                Err(mlua::Error::runtime("forbidden top-level global write"))
            })
            .ok()?,
        )
        .ok()?;
    env.set_metatable(Some(guard)).ok()?;
    let val =
        lua.load(bytes).set_name(format!("@{}", path.display())).set_environment(env).eval::<mlua::Value>().ok()?;
    let mlua::Value::Table(tbl) = val else {
        return None;
    };
    let name = tbl.get::<Option<String>>("name").ok().flatten();
    let prefix = tbl
        .get::<Option<mlua::Table>>(mare_shared::WEB_ASSETS_DEF_FIELD)
        .ok()
        .flatten()
        .and_then(|w| w.get::<Option<String>>("prefix").ok().flatten());
    Some((name, prefix))
}

fn dir_has_web_plugin(dir: &std::path::Path, lua: &mlua::Lua, config: &serde_json::Value) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_file() && p.extension().is_some_and(|e| e == "lua") {
            let fallback = p.file_stem().and_then(|s| s.to_str()).unwrap_or_default();
            if let Some((name_opt, Some(prefix))) = lua_plugin_web_meta(lua, &p)
                && is_shell_ui_prefix(&prefix)
                && plugin_enabled(config, name_opt.as_deref().unwrap_or(fallback))
            {
                return true;
            }
        } else if p.is_dir() {
            let fallback = p.file_name().and_then(|s| s.to_str()).unwrap_or_default();
            if let Ok(Some(manifest)) = mare_plugin_manager::manifest(&p)
                && manifest_has_shell_ui(&manifest)
                && plugin_enabled(config, manifest.name.as_deref().unwrap_or(fallback))
            {
                return true;
            }
            let init = p.join("init.lua");
            if init.is_file()
                && let Some((name_opt, Some(prefix))) = lua_plugin_web_meta(lua, &init)
                && is_shell_ui_prefix(&prefix)
                && plugin_enabled(config, name_opt.as_deref().unwrap_or(fallback))
            {
                return true;
            }
        }
    }
    false
}

fn default_web_ui_package(lua: &mlua::Lua, mare: &mlua::Table, config: &serde_json::Value) -> Option<String> {
    match config.pointer("/webserver/ui_package") {
        Some(serde_json::Value::String(s)) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        }
        Some(serde_json::Value::Null) | None => {
            let _ = lua;
            mare.get::<mlua::Table>("o")
                .ok()
                .and_then(|o| o.get::<mlua::Table>("webserver").ok())
                .and_then(|ws| ws.get::<Option<String>>("ui_package").ok().flatten())
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        }
        Some(_) => None,
    }
}

pub(super) fn maybe_inject_default_web_ui(
    lua: &mlua::Lua,
    mare: &mlua::Table,
    config: &mut serde_json::Value,
    cwd: &std::path::Path,
    project_trusted: bool,
) {
    if config.pointer("/webserver/auto_install").and_then(|v| v.as_bool()) == Some(false) {
        return;
    }
    let Some(ui_pkg) = default_web_ui_package(lua, mare, config) else {
        return;
    };
    let Some(inspect_lua) = new_web_inspect_lua() else {
        return;
    };
    if let Some(arr) = config.get("packages").and_then(|v| v.as_array()) {
        for item in arr {
            let name = item.get("name").and_then(|v| v.as_str()).unwrap_or_default();
            if name == ui_pkg {
                return;
            }
            if let Some(dir) = item.get("dir").and_then(|v| v.as_str()) {
                let p = std::path::Path::new(dir);
                if dir_has_web_plugin(&p.join("plugins"), &inspect_lua, config)
                    || mare_plugin_manager::manifest(p).ok().flatten().is_some_and(|m| manifest_has_shell_ui(&m))
                    || p.join("init.lua")
                        .is_file()
                        .then(|| lua_plugin_web_meta(&inspect_lua, &p.join("init.lua")))
                        .flatten()
                        .is_some_and(|(n, pre)| {
                            pre.as_deref().is_some_and(is_shell_ui_prefix)
                                && plugin_enabled(config, n.as_deref().unwrap_or(name))
                        })
                {
                    return;
                }
            }
        }
    }
    if dir_has_web_plugin(&mare_shared::paths::user_plugins_dir(), &inspect_lua, config) {
        return;
    }
    if project_trusted
        && let Some(mare_dir) = mare_shared::project::resource_root(cwd).mare_dir()
        && dir_has_web_plugin(&mare_dir.join("plugins"), &inspect_lua, config)
    {
        return;
    }
    if mare_plugin_manager::installed(config).into_iter().any(|pkg| {
        dir_has_web_plugin(&pkg.dir.join("plugins"), &inspect_lua, config)
            || mare_plugin_manager::manifest(&pkg.dir).ok().flatten().is_some_and(|m| manifest_has_shell_ui(&m))
    }) {
        return;
    }
    let url_format = config
        .pointer("/plugins/url_format")
        .and_then(|v| v.as_str())
        .unwrap_or(mare_plugin_manager::DEFAULT_URL_FORMAT);
    let url = mare_plugin_manager::source::expand(&ui_pkg, url_format);
    let already_cloned = mare_plugin_manager::checkout_dir(&url).join(".git").exists();
    if !already_cloned && mare_shared::env::is_offline_env() {
        eprintln!("mare: MARE_OFFLINE is set; skipping automatic {ui_pkg} install (recovery page active at /ui/)");
        return;
    }
    if !already_cloned {
        eprintln!(
            "mare: no web UI plugin detected; installing {ui_pkg} (pass --no-web-ui or set webserver.auto_install = false to skip)..."
        );
    }
    if let Some(obj) = config.as_object_mut() {
        let pkgs = obj.entry("packages").or_insert_with(|| serde_json::Value::Array(Vec::new()));
        if let Some(arr) = pkgs.as_array_mut() {
            arr.push(serde_json::json!({ "name": ui_pkg, "lock_scope": "user" }));
        }
    }
}
