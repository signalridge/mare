//! Run init.lua in a short-lived VM (for `mare pkg` / `mare doctor`) and install the config
//! functions plugins declare in `config_api`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use mare_config::Config;
use serde_json::{Map, Value};

/// Evaluate plugin definitions (builtin, user, trusted project) and install the config functions
/// they declare in `config_api`, so init.lua can call e.g. `mare.tool.command{...}`.
pub fn install_plugin_config_apis(
    lua: &mlua::Lua,
    mare: &mlua::Table,
    c: &mlua::Table,
    cwd: &Path,
    project_trusted: bool,
    config_view: Option<&mlua::Table>,
) -> Result<()> {
    let no_user = mare.get::<bool>("no_user_plugins").unwrap_or(false);
    let t_discover = std::time::Instant::now();
    let sources = crate::loader::discover(&Value::Object(Map::new()), cwd, project_trusted, no_user);
    mare_shared::profile::record("config: discover plugin APIs", t_discover.elapsed());
    let t_definitions = std::time::Instant::now();
    let apis = declare_plugins(lua, mare, sources, config_view)?;
    mare_shared::profile::record("config: evaluate plugin APIs", t_definitions.elapsed());
    lua.load(mare_config::PLUGIN_CONFIG_API).set_name("@core/plugin_config_api").call::<()>((
        mare.clone(),
        c.clone(),
        apis,
    ))?;
    Ok(())
}

fn slot_entry(lua: &mlua::Lua, origin: &str, tags: &[String]) -> mlua::Result<mlua::Table> {
    let entry = lua.create_table()?;
    entry.set("builtin", origin == "builtin")?;
    entry.set("origin", origin)?;
    let list = lua.create_table()?;
    for t in tags {
        list.push(t.as_str())?;
    }
    entry.set("tags", list)?;
    Ok(entry)
}

fn loaded_table(lua: &mlua::Lua) -> mlua::Result<Option<mlua::Table>> {
    let Ok(pkg) = lua.globals().get::<mlua::Table>("package") else { return Ok(None) };
    let Ok(loaded) = pkg.get::<mlua::Table>("loaded") else { return Ok(None) };
    Ok(Some(loaded))
}

fn ensure_slots_table(lua: &mlua::Lua) -> mlua::Result<mlua::Table> {
    if let Some(loaded) = loaded_table(lua)? {
        if let Ok(mlua::Value::Table(t)) = loaded.get::<mlua::Value>("mare.plugin_slots") {
            return Ok(t);
        }
        let t = lua.create_table()?;
        loaded.set("mare.plugin_slots", t.clone())?;
        return Ok(t);
    }
    lua.create_table()
}

/// Build/refresh `package.loaded["mare.plugin_slots"]` from effective §3.2 slot definitions.
/// Every discovered slot gets `{ builtin, origin, tags }` so introspection registers
/// `plugins.<name>.enabled` and `plugins.preset = "minimal"` expansion (SPEC §5.8.2).
pub fn sync_plugin_slots(lua: &mlua::Lua, declared: &[mare_kernel::Declared]) -> mlua::Result<()> {
    let slots = lua.create_table()?;
    for d in declared.iter().filter(|d| d.effective) {
        slots.set(d.name.as_str(), slot_entry(lua, &d.origin, &d.tags)?)?;
    }
    if let Some(loaded) = loaded_table(lua)? {
        loaded.set("mare.plugin_slots", slots)?;
    }
    Ok(())
}

fn origin_rank(origin: &str) -> u8 {
    match origin {
        "builtin" => 0,
        "package" => 1,
        "user" => 2,
        "project" => 3,
        _ => 0,
    }
}

/// Evaluate plugin definitions and record what config_api.lua checks a plugin's values against:
/// their declared defaults and `config_schema`, plus `mare._plugin_slots` per SPEC §3.2.
/// Returns the `config_api` tables they declare.
fn declare_plugins(
    lua: &mlua::Lua,
    mare: &mlua::Table,
    sources: Vec<mare_kernel::PluginSource>,
    config_view: Option<&mlua::Table>,
) -> Result<mlua::Table> {
    let apis = lua.create_table()?;
    let ensure_table = |key: &str| -> mlua::Result<mlua::Table> {
        match mare.get::<mlua::Value>(key)? {
            mlua::Value::Table(t) => Ok(t),
            _ => {
                let t = lua.create_table()?;
                mare.set(key, t.clone())?;
                Ok(t)
            }
        }
    };
    // plugin default opts, for typo / type warnings in mare.plugin(name, opts) (SPEC §9.1)
    let defaults = ensure_table("_plugin_defaults")?;
    // declarations (`config_schema`): what config_api.lua checks a plugin's values against
    let schemas = ensure_table("_plugin_schemas")?;
    // slot metadata (`{ builtin, origin, tags }`) for `plugins.<name>.enabled` & `plugins.preset`
    let slots = ensure_slots_table(lua)?;

    struct Parsed {
        origin: mare_kernel::Origin,
        name: String,
        overrides: bool,
        tags: Vec<String>,
        schema: Option<mlua::Table>,
        opts: mlua::Table,
        api: Option<mlua::Table>,
    }

    let mut parsed = Vec::new();
    for src in sources {
        let Ok(code) = src.bytes(lua) else { continue };
        let mode =
            if code.starts_with(b"\x1bLua") { mlua::chunk::ChunkMode::Binary } else { mlua::chunk::ChunkMode::Text };
        let env = mare_shared::lua::isolated_env(lua)?;
        if let Some(view) = config_view {
            env.set("mare", view.clone())?;
        }
        let def: mlua::Result<mlua::Table> =
            lua.load(&code[..]).set_mode(mode).set_name(src.chunk_name()).set_environment(env).eval();
        let Ok(def) = def else { continue };
        let name: String = def.get::<Option<String>>("name").ok().flatten().unwrap_or_else(|| src.name_hint.clone());
        // `preset` is a reserved field of the `plugins` table, never a plugin slot
        if name == "preset" {
            continue;
        }
        let overrides = def.get::<Option<bool>>("override").ok().flatten().unwrap_or(false);
        let tags: Vec<String> = match def.get::<mlua::Value>("tags") {
            Ok(mlua::Value::Table(t)) => t.sequence_values::<String>().filter_map(|v| v.ok()).collect(),
            _ => vec![],
        };
        let schema = match def.get::<mlua::Value>("config_schema") {
            Ok(mlua::Value::Table(t)) => Some(t),
            _ => None,
        };
        let opts = match &schema {
            Some(schema) => mare_shared::config_schema::defaults(lua, schema)?,
            None => lua.create_table()?,
        };
        let api = match def.get::<mlua::Value>("config_api") {
            Ok(mlua::Value::Table(api)) => Some(api),
            _ => None,
        };
        parsed.push(Parsed { origin: src.origin, name, overrides, tags, schema, opts, api });
    }

    // §3.2: same-name definitions from one source are twins and neither participates.
    let mut counts: std::collections::HashMap<(&'static str, String), usize> = std::collections::HashMap::new();
    for p in &parsed {
        *counts.entry((p.origin.as_str(), p.name.clone())).or_insert(0) += 1;
    }
    let mut picks: Vec<Parsed> = Vec::new();
    for p in parsed {
        if counts.get(&(p.origin.as_str(), p.name.clone())).copied().unwrap_or(0) > 1 {
            continue;
        }
        match picks.iter_mut().find(|cur| cur.name == p.name) {
            Some(cur) if p.origin > cur.origin && p.overrides => *cur = p,
            Some(_) => {}
            None => picks.push(p),
        }
    }

    for p in picks {
        // When `merge_package_opts` passes package sources after initial discovery, do not let
        // a lower-origin or non-overriding source replace an existing effective slot.
        if let Ok(mlua::Value::Table(existing)) = slots.get::<mlua::Value>(p.name.as_str()) {
            let cur_origin: String = existing.get("origin").unwrap_or_default();
            let cur_rank = origin_rank(&cur_origin);
            let new_rank = origin_rank(p.origin.as_str());
            if !(new_rank > cur_rank && p.overrides) {
                continue;
            }
        }
        schemas.set(p.name.clone(), p.schema)?;
        defaults.set(p.name.clone(), p.opts)?;
        slots.set(p.name, slot_entry(lua, p.origin.as_str(), &p.tags)?)?;
        if let Some(api) = p.api {
            apis.push(api)?;
        }
    }
    Ok(apis)
}

/// Merge the package declarations the config files made (`mare.packages`, SPEC §3.3) into
/// `config.packages`: once per evaluation, after every config file ran. Their `opts` follow through
/// [`merge_package_opts`] once the whole configuration (state, environment, command line) is known.
pub fn finalize_packages(mare: &mlua::Table) -> Result<()> {
    if let Ok(f) = mare.get::<mlua::Function>("_finalize_packages") {
        f.call::<()>(())?;
    }
    Ok(())
}

/// Put the enabled packages' `opts` under `plugins` in `config`, the final configuration (config
/// files, state, environment and command line merged), as its lowest layer: a value any of those
/// set wins. The packages are located with this same configuration (`pkg.url_format`, …), as the
/// runtime locates them, so the plugins they ship declare their defaults and `config_schema` first
/// and each package's opts are checked against them like every other entry point.
pub fn merge_package_opts(
    lua: &mlua::Lua,
    mare: &mlua::Table,
    config: &mut Value,
    config_view: Option<&mlua::Table>,
) -> Result<()> {
    let sources = crate::loader::package_sources(config);
    if !sources.is_empty() {
        declare_plugins(lua, mare, sources, config_view)?;
    }
    if let Ok(check) = mare.get::<mlua::Function>("_check_config") {
        let arg = match config.get("plugins").filter(|v| v.is_object()) {
            Some(v) => mare_shared::lua::config_to_lua(lua, v)?,
            None => mlua::Value::Nil,
        };
        if let mlua::Value::Table(checked) = check.call::<mlua::Value>((arg, mlua::Value::Nil, true))?
            && let Some(root) = config.as_object_mut()
        {
            let json = mare_shared::lua::config_to_json(lua, mlua::Value::Table(checked))?;
            root.insert("plugins".to_string(), json);
        }
    }
    let Ok(merge) = mare.get::<mlua::Function>("_merge_package_opts") else { return Ok(()) };
    let layer = match merge.call::<mlua::Value>(())? {
        mlua::Value::Table(t) => mare_shared::lua::config_to_json(lua, mlua::Value::Table(t))?,
        _ => return Ok(()),
    };
    let Value::Object(layer) = layer else { return Ok(()) };
    let Some(root) = config.as_object_mut() else { return Ok(()) };
    let plugins = root.entry("plugins").or_insert_with(|| Value::Object(Map::new()));
    let Some(plugins) = plugins.as_object_mut() else { return Ok(()) };
    for (name, mut base) in layer {
        if let Some(own) = plugins.remove(&name) {
            mare_config::merge_json(&mut base, own);
        }
        plugins.insert(name, base);
    }
    Ok(())
}

/// The config modules (`<config>/lua/…`, `.mare/lua/…`) the last config evaluation in this VM
/// actually `require`d — together with the init files, the set whose change means "/reload to
/// apply" (`mare.pkg.watched()`); other files under `lua/` are not part of the config.
type Used = std::rc::Rc<std::cell::RefCell<Vec<PathBuf>>>;

#[derive(Default, Clone)]
pub struct ConfigModules(pub Vec<PathBuf>);

/// Execute config layers with private module caches. Config modules do not enter the shared
/// `package.loaded`, whose entries belong to plugins and the Lua runtime. The module files that
/// were loaded are recorded as [`ConfigModules`] in the VM's app data (even when a layer fails:
/// fixing that module is what the user does next).
///
/// `errors`: collect each file's failure (Neovim's "Error detected while processing <file>")
/// and go on with the next file, keeping what the failed one set before its error —
/// startup then runs on the built-in defaults plus that (SPEC §3.6). Without it the first
/// failure is returned (a reload keeps its last good configuration).
pub async fn run_init_files(
    lua: &mlua::Lua,
    mare: &mlua::Table,
    cwd: &Path,
    files: &[(PathBuf, &str)],
    config_view: Option<&mlua::Table>,
    errors: Option<&mut Vec<(PathBuf, String)>>,
) -> Result<()> {
    let used = Used::default();
    let r = run_init_layers(lua, mare, cwd, files, config_view, &used, errors).await;
    let mut modules = used.take();
    modules.sort();
    modules.dedup();
    lua.set_app_data(ConfigModules(modules));
    r
}

async fn run_init_layers(
    lua: &mlua::Lua,
    mare: &mlua::Table,
    cwd: &Path,
    files: &[(PathBuf, &str)],
    config_view: Option<&mlua::Table>,
    used: &Used,
    mut errors: Option<&mut Vec<(PathBuf, String)>>,
) -> Result<()> {
    fn resolver(lua: &mlua::Lua, root: Option<PathBuf>, used: Used) -> mlua::Result<mlua::Function> {
        lua.create_function(move |lua, name: String| {
            let Some(ref root) = root else {
                return Ok((None, None));
            };
            let mut relative = PathBuf::new();
            for segment in name.split('.') {
                if segment.is_empty() || !segment.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-') {
                    return Ok((None, None));
                }
                relative.push(segment);
            }
            let candidates = [root.join(&relative).with_extension("lua"), root.join(&relative).join("init.lua")];
            for path in candidates {
                match std::fs::metadata(&path) {
                    Ok(metadata) if metadata.is_file() => {
                        let code = std::fs::read(&path)
                            .map_err(|e| mlua::Error::external(format!("{}: {e}", path.display())))?;
                        used.borrow_mut().push(path.clone());
                        return Ok((Some(lua.create_string(&code)?), Some(path.to_string_lossy().into_owned())));
                    }
                    Ok(_) => continue,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(mlua::Error::external(format!("{}: {error}", path.display()))),
                }
            }
            Ok((None, None))
        })
    }
    let user_root = mare_config::user_init().parent().unwrap_or_else(|| Path::new(".")).join("lua");
    let project_root = mare_shared::project::resource_root(cwd).mare_dir().map(|m| m.join("lua"));
    let user_modules = user_root.is_dir();
    let project_modules = project_root.as_ref().is_some_and(|r| r.is_dir());
    let (user_require, project_require): (mlua::Function, mlua::Function) = lua
        .load(
            r#"
        local user_resolve, project_resolve, config_mare = ...
        local default_require = require
        local function loader(resolve, fallback)
          local loaded, loading = {}, {}
          local require_config
          require_config = function(name)
            local cached = loaded[name]
            if cached ~= nil and cached ~= false then return cached end
            local code, path = resolve(name)
            if code == nil then return fallback(name) end
            if loading[name] then error('config module import cycle: ' .. name, 2) end
            local env = setmetatable({}, { __index = _G })
            env._G, env.require = env, require_config
            if config_mare then env.mare = config_mare end
            local chunk, err = load(code, '@' .. path, 't', env)
            if not chunk then error(err, 0) end
            loading[name] = true
            local ok, value = pcall(chunk, name, path)
            loading[name] = nil
            if not ok then error(value, 0) end
            if value == nil then value = true end
            loaded[name] = value
            return value
          end
          return require_config
        end
        local user = loader(user_resolve, default_require)
        return user, loader(project_resolve, user)
    "#,
        )
        .set_name("@core/config_require")
        .call((
            resolver(lua, Some(user_root), used.clone())?,
            resolver(lua, project_root, used.clone())?,
            config_view.cloned(),
        ))?;
    for (f, layer) in files.iter().filter(|(f, _)| f.exists()) {
        mare.set("_layer", *layer)?;
        let run = async {
            let code = std::fs::read(f).with_context(|| format!("reading {}", f.display()))?;
            let env = mare_shared::lua::isolated_env(lua)?;
            if let Some(view) = config_view {
                env.set("mare", view.clone())?;
            }
            if *layer == "project" && project_modules {
                env.set("require", project_require.clone())?;
            } else if user_modules {
                env.set("require", user_require.clone())?;
            }
            let chunk = lua
                .load(&code)
                .set_mode(mlua::chunk::ChunkMode::Text)
                .set_name(format!("@{}", f.display()))
                .set_environment(env)
                .into_function()?;
            let thread = lua.create_thread(chunk)?;
            let _origin = crate::config_origin::Scope::enter(lua, mare, &thread, layer, f)?;
            thread.into_async::<()>(())?.await?;
            anyhow::Ok(())
        };
        if let Err(e) = run.await {
            match errors.as_deref_mut() {
                Some(errors) => errors.push((f.clone(), format!("{e:#}"))),
                None => anyhow::bail!("{}: {e:#}", f.display()),
            }
        }
    }
    Ok(())
}

/// Run `init.lua` (and the trusted project's `.mare/init.lua`) and collect the settings.
pub async fn load(cwd: &Path, project_trusted: bool) -> Result<Config> {
    let mut files = vec![mare_config::user_init()];
    if project_trusted && let Some(mare_dir) = mare_shared::project::resource_root(cwd).mare_dir() {
        files.push(mare_dir.join("init.lua"));
    }
    load_files(cwd, &files).await
}

pub async fn load_files(cwd: &Path, files: &[PathBuf]) -> Result<Config> {
    let lua = crate::new_lua()?;
    let env = crate::Env {
        cwd: cwd.to_path_buf(),
        mode: crate::Mode::Child,
        ui: mare_shared::ui::UiShared::new(),
        config: Value::Object(Map::new()),
        args: Value::Null,
    };
    let mare = crate::install(&lua, &env)?;
    let trusted = files.len() > 1;
    install_plugin_config_apis(&lua, &mare, &mare.get::<mlua::Table>("config")?, cwd, trusted, None)?;
    let layers: Vec<_> =
        files.iter().enumerate().map(|(i, f)| (f.clone(), if i == 0 { "user" } else { "project" })).collect();
    mare.set("_in_config", true)?;
    let run_res = run_init_files(&lua, &mare, cwd, &layers, None, None).await;
    mare.set("_in_config", false)?;
    run_res?;
    finalize_packages(&mare)?;
    let c: mlua::Value = mare.get("config")?;
    let value = mare_shared::lua::lua_to_json(&lua, c)?;
    let mut cfg = Config { value: if value.is_object() { value } else { Value::Object(Map::new()) }, warnings: vec![] };
    cfg.apply_state_defaults();
    let check: mlua::Function = mare.get("_check_config")?;
    for (k, v) in mare_config::env_overrides() {
        let values = serde_json::json!({ k.clone(): v.clone() });
        check
            .call::<()>((mare_shared::lua::config_to_lua(&lua, &values)?, format!("env MARE_{}", k.to_uppercase())))?;
        cfg.set_dotted(&k, v);
    }
    merge_package_opts(&lua, &mare, &mut cfg.value, None)?;
    let mut warnings = mare_config::env_warnings();
    warnings.extend(mare.get::<Option<Vec<String>>>("_warnings")?.unwrap_or_default());
    cfg.warnings = warnings;
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    #[test]
    fn preset_choices_match_loader_presets() {
        let lua = crate::new_lua().unwrap();
        let env = crate::Env {
            cwd: std::env::temp_dir(),
            mode: crate::Mode::Child,
            ui: mare_shared::ui::UiShared::new(),
            config: serde_json::json!({}),
            args: serde_json::Value::Null,
        };
        crate::install(&lua, &env).unwrap();
        let pkg: mlua::Table = lua.globals().get("package").unwrap();
        let loaded: mlua::Table = pkg.get("loaded").unwrap();
        let entry: mlua::Table = loaded.get("mare.plugin_preset_entry").unwrap();
        let choices: Vec<String> = entry.get("choices").unwrap();
        let expected: Vec<&str> = crate::loader::PLUGIN_PRESETS.to_vec();
        assert_eq!(choices.iter().map(String::as_str).collect::<Vec<_>>(), expected);
    }
}
