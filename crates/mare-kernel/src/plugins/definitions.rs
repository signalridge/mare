//! Evaluating plugin files into definitions (top-level guard) and keeping the definition set.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};

use mlua::{Lua, Table, Value};
use sha2::Digest as _;

static NEXT_PLUGIN_DEF_REVISION: AtomicU64 = AtomicU64::new(1);

use crate::plugins::overrides;
use crate::{Declared, Kernel, Origin, OverrideRefusal, PluginDef, PluginSource, ServiceContract};

/// What a plugin file's top level may read: the
/// pure standard library, enough for constant tables built from other constants.
const TOP_LEVEL_GLOBALS: &[&str] = &[
    "assert",
    "error",
    "getmetatable",
    "ipairs",
    "math",
    "next",
    "pairs",
    "pcall",
    "rawequal",
    "rawget",
    "rawlen",
    "select",
    "setmetatable",
    "string",
    "table",
    "tonumber",
    "tostring",
    "type",
    "utf8",
    "xpcall",
];

/// The metatable a plugin's env carries while its file's top level runs ([`Kernel::load_def`]):
/// reads outside [`TOP_LEVEL_GLOBALS`] and every global write raise. Built once per Lua state.
fn top_level_guard(lua: &Lua) -> mlua::Result<Table> {
    const KEY: &str = "mare.top_level_guard";
    if let Ok(t) = lua.named_registry_value::<Table>(KEY) {
        return Ok(t);
    }
    let allowed = lua.create_table()?;
    for n in TOP_LEVEL_GLOBALS {
        allowed.set(*n, true)?;
    }
    let meta: Table = lua
        .load(
            r#"local allowed, G = ...
            local msg = "the top level of a plugin file may only `return { ... }` (it %s `%s`); "
                .. "do that work in `apply`"
            return {
                __index = function(_, k)
                    if allowed[k] then
                        return G[k]
                    end
                    error(msg:format("reads", tostring(k)), 2)
                end,
                __newindex = function(_, k)
                    error(msg:format("sets", tostring(k)), 2)
                end,
            }"#,
        )
        .set_name("=mare top-level guard")
        .call((allowed, lua.globals()))?;
    lua.set_named_registry_value(KEY, &meta)?;
    Ok(meta)
}

fn lua_array_len(ctx: &str, tbl: &Table) -> anyhow::Result<usize> {
    let len = tbl.raw_len();
    let mut count = 0usize;
    for pair in tbl.pairs::<Value, Value>() {
        let (k, _) = pair?;
        let Value::Integer(idx) = k else {
            anyhow::bail!("{ctx}: expected an array table, found non-integer key");
        };
        if idx < 1 || usize::try_from(idx).ok().is_none_or(|i| i > len) {
            anyhow::bail!("{ctx}: array indices must be contiguous 1..={len}");
        }
        count += 1;
    }
    if count != len {
        anyhow::bail!("{ctx}: array must not have holes");
    }
    Ok(len)
}

fn parse_lua_string_list(ctx: &str, value: Value) -> anyhow::Result<Vec<String>> {
    match value {
        Value::Nil => Ok(Vec::new()),
        Value::Table(tbl) => {
            let len = lua_array_len(ctx, &tbl)?;
            let mut out = Vec::with_capacity(len);
            for i in 1..=len {
                match tbl.raw_get::<Value>(i)? {
                    Value::String(s) => out.push(s.to_str()?.to_string()),
                    other => anyhow::bail!("{ctx}[{i}]: expected string, got {}", other.type_name()),
                }
            }
            Ok(out)
        }
        other => anyhow::bail!("{ctx}: expected table array, got {}", other.type_name()),
    }
}

fn parse_lua_panel_services(
    ctx: &str,
    value: Value,
) -> anyhow::Result<Vec<mare_shared::web_panel::PanelServiceRequirement>> {
    use mare_shared::web_panel::{MAX_SERVICES_PER_PANEL, PanelServiceRequirement};
    match value {
        Value::Nil => Ok(Vec::new()),
        Value::Table(tbl) => {
            let len = lua_array_len(ctx, &tbl)?;
            if len > MAX_SERVICES_PER_PANEL {
                anyhow::bail!("{ctx}: exceeds maximum of {MAX_SERVICES_PER_PANEL} service requirements");
            }
            let mut out = Vec::with_capacity(len);
            for i in 1..=len {
                let item = match tbl.raw_get::<Value>(i)? {
                    Value::Table(t) => t,
                    other => anyhow::bail!("{ctx}[{i}]: expected table, got {}", other.type_name()),
                };
                for pair in item.pairs::<Value, Value>() {
                    let (k, _) = pair?;
                    let Value::String(ks) = k else {
                        anyhow::bail!("{ctx}[{i}]: keys must be strings");
                    };
                    let key = ks.to_str()?;
                    if !matches!(&*key, "service" | "methods" | "optional_methods" | "capabilities") {
                        anyhow::bail!("{ctx}[{i}]: unknown field `{key}`");
                    }
                }
                let service = match item.raw_get::<Value>("service")? {
                    Value::String(s) => s.to_str()?.to_string(),
                    other => anyhow::bail!("{ctx}[{i}].service: expected string, got {}", other.type_name()),
                };
                let methods = parse_lua_string_list(&format!("{ctx}[{i}].methods"), item.raw_get("methods")?)?;
                let optional_methods =
                    parse_lua_string_list(&format!("{ctx}[{i}].optional_methods"), item.raw_get("optional_methods")?)?;
                let capabilities =
                    parse_lua_string_list(&format!("{ctx}[{i}].capabilities"), item.raw_get("capabilities")?)?;
                out.push(PanelServiceRequirement { service, methods, optional_methods, capabilities });
            }
            Ok(out)
        }
        other => anyhow::bail!("{ctx}: expected table array, got {}", other.type_name()),
    }
}

fn parse_lua_panels(plugin_name: &str, value: Value) -> anyhow::Result<Vec<mare_shared::web_panel::PanelSpecV1>> {
    use mare_shared::web_panel::{MAX_PANELS_PER_PLUGIN, PanelScope, PanelSpecV1, validate_panel_list};
    match value {
        Value::Nil => Ok(Vec::new()),
        Value::Table(tbl) => {
            let ctx = format!("plugin `{plugin_name}`: `web.panels`");
            let len = lua_array_len(&ctx, &tbl)?;
            if len > MAX_PANELS_PER_PLUGIN {
                anyhow::bail!("{ctx} exceeds maximum of {MAX_PANELS_PER_PLUGIN} panels");
            }
            let mut out = Vec::with_capacity(len);
            for i in 1..=len {
                let entry_tbl = match tbl.raw_get::<Value>(i)? {
                    Value::Table(t) => t,
                    other => anyhow::bail!(
                        "plugin `{plugin_name}`: `web.panels[{i}]` must be a table, got {}",
                        other.type_name()
                    ),
                };
                if !matches!(entry_tbl.raw_get::<Value>("plugin")?, Value::Nil) {
                    anyhow::bail!(
                        "plugin `{plugin_name}`: `web.panels[{i}]` must not specify `plugin`; plugin identity is derived by the host"
                    );
                }
                for pair in entry_tbl.pairs::<Value, Value>() {
                    let (k, _) = pair?;
                    let Value::String(ks) = k else {
                        anyhow::bail!("plugin `{plugin_name}`: `web.panels[{i}]` keys must be strings");
                    };
                    let key = ks.to_str()?;
                    if !matches!(
                        &*key,
                        "panel_id" | "title" | "icon" | "slot" | "entry" | "scope" | "requires_services" | "order"
                    ) {
                        anyhow::bail!("plugin `{plugin_name}`: `web.panels[{i}]` has unknown field `{key}`");
                    }
                }
                let req_str = |field: &str| -> anyhow::Result<String> {
                    match entry_tbl.raw_get::<Value>(field)? {
                        Value::String(s) => Ok(s.to_str()?.to_string()),
                        other => anyhow::bail!(
                            "plugin `{plugin_name}`: `web.panels[{i}].{field}` must be a string, got {}",
                            other.type_name()
                        ),
                    }
                };
                let icon = match entry_tbl.raw_get::<Value>("icon")? {
                    Value::Nil => None,
                    Value::String(s) => Some(s.to_str()?.to_string()),
                    other => anyhow::bail!(
                        "plugin `{plugin_name}`: `web.panels[{i}].icon` must be a string, got {}",
                        other.type_name()
                    ),
                };
                let scope = match entry_tbl.raw_get::<Value>("scope")? {
                    Value::Nil => PanelScope::Session,
                    Value::String(s) => {
                        let raw = s.to_str()?;
                        PanelScope::parse(&raw).ok_or_else(|| {
                            anyhow::anyhow!(
                                "plugin `{plugin_name}`: `web.panels[{i}].scope` must be \"session\" or \"host\", got `{raw}`"
                            )
                        })?
                    }
                    other => anyhow::bail!(
                        "plugin `{plugin_name}`: `web.panels[{i}].scope` must be a string, got {}",
                        other.type_name()
                    ),
                };
                let requires_services = parse_lua_panel_services(
                    &format!("plugin `{plugin_name}`: web.panels[{i}].requires_services"),
                    entry_tbl.raw_get("requires_services")?,
                )?;
                let order = match entry_tbl.raw_get::<Value>("order")? {
                    Value::Nil => 0,
                    Value::Integer(n) => i32::try_from(n).map_err(|_| {
                        anyhow::anyhow!("plugin `{plugin_name}`: `web.panels[{i}].order` out of i32 range: {n}")
                    })?,
                    other => anyhow::bail!(
                        "plugin `{plugin_name}`: `web.panels[{i}].order` must be an integer, got {}",
                        other.type_name()
                    ),
                };
                out.push(PanelSpecV1 {
                    panel_id: req_str("panel_id")?,
                    title: req_str("title")?,
                    icon,
                    slot: req_str("slot")?,
                    entry: req_str("entry")?,
                    scope,
                    requires_services,
                    order,
                });
            }
            validate_panel_list(out).map_err(|e| anyhow::anyhow!("plugin `{plugin_name}`: {e}"))
        }
        other => anyhow::bail!("plugin `{plugin_name}`: `web.panels` must be a table, got {}", other.type_name()),
    }
}

fn parse_web_def(plugin_name: &str, value: Value) -> anyhow::Result<Option<crate::WebPluginDef>> {
    match value {
        Value::Nil => Ok(None),
        Value::Table(t) => {
            for pair in t.pairs::<Value, Value>() {
                let (k, _) = pair?;
                let Value::String(ks) = k else {
                    anyhow::bail!("plugin `{plugin_name}`: `web` keys must be strings");
                };
                let key = ks.to_str()?;
                if !matches!(&*key, "dir" | "prefix" | "index" | "fallback" | "build_manifest" | "panels") {
                    anyhow::bail!("plugin `{plugin_name}`: `web` has unknown field `{key}`");
                }
            }
            let dir = t
                .get::<Option<String>>("dir")?
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .ok_or_else(|| anyhow::anyhow!("plugin `{plugin_name}`: `web.dir` must be a non-empty string"))?;
            let opt_str = |k: &str| -> anyhow::Result<Option<String>> {
                Ok(t.get::<Option<String>>(k)?.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()))
            };
            let build_manifest = match t.raw_get::<Value>("build_manifest")? {
                Value::Nil => None,
                Value::String(s) => {
                    let raw = s.to_str()?;
                    Some(
                        mare_shared::web_panel::validate_normalized_relative_path(&raw)
                            .map_err(|e| anyhow::anyhow!("plugin `{plugin_name}`: `web.build_manifest`: {e}"))?,
                    )
                }
                other => anyhow::bail!(
                    "plugin `{plugin_name}`: `web.build_manifest` must be a string, got {}",
                    other.type_name()
                ),
            };
            let panels = parse_lua_panels(plugin_name, t.raw_get("panels")?)?;
            Ok(Some(crate::WebPluginDef {
                dir,
                prefix: opt_str("prefix")?,
                index: opt_str("index")?,
                fallback: opt_str("fallback")?,
                build_manifest,
                panels,
            }))
        }
        other => anyhow::bail!("plugin `{plugin_name}`: `web` must be a table, got {}", other.type_name()),
    }
}

fn parse_flags(plugin_name: &str, value: Value) -> anyhow::Result<Vec<mare_shared::flags::FlagSpec>> {
    use mare_shared::flags::{FlagSpec, FlagType, FlagValue};
    match value {
        Value::Nil => Ok(vec![]),
        Value::Table(t) => {
            let mut out = vec![];
            for pair in t.pairs::<Value, Value>() {
                let (k, v) = pair?;
                let Value::String(ks) = k else {
                    anyhow::bail!("plugin `{plugin_name}`: `flags` keys must be strings");
                };
                let flag_name = ks.to_str()?.to_string();
                let Value::Table(opts) = v else {
                    anyhow::bail!("plugin `{plugin_name}`: flag `{flag_name}` entry must be a table");
                };
                let ty_str: String = opts
                    .get("type")
                    .map_err(|_| anyhow::anyhow!("plugin `{plugin_name}`: flag `{flag_name}` requires `type`"))?;
                let flag_type = FlagType::parse(&ty_str)
                    .map_err(|e| anyhow::anyhow!("plugin `{plugin_name}`: flag `{flag_name}`: {e}"))?;
                let description: Option<String> = opts.get("description")?;
                let default = match opts.get::<Value>("default")? {
                    Value::Nil => None,
                    dv => Some(
                        FlagValue::from_lua(dv, flag_type)
                            .map_err(|e| anyhow::anyhow!("plugin `{plugin_name}`: flag `{flag_name}` default: {e}"))?,
                    ),
                };
                let spec = FlagSpec {
                    name: flag_name.clone(),
                    flag_type,
                    description,
                    default,
                    source: Some(format!("plugin:{plugin_name}")),
                };
                spec.validate().map_err(|e| anyhow::anyhow!("plugin `{plugin_name}`: {e}"))?;
                out.push(spec);
            }
            out.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(out)
        }
        other => anyhow::bail!("plugin `{plugin_name}`: `flags` must be a table, got {}", other.type_name()),
    }
}

/// Host built-in services registered via `cordis.Service` before user plugins load
/// (`mare_kernel/boot.lua`): never admitted through `mare.Service`, so a plugin declaring them
/// would trigger contract-admission refusal during host boot.
const HOST_BUILTIN_SERVICES: &[&str] = &["task", "bus", "rpc", "contracts", "loader"];

/// The fields a definition has: what the loader, the rows and config_load read (`mare.PluginDef` in
/// preset/types/mare/services/ctx.lua).
const DEF_FIELDS: &[&str] = &[
    "name",
    "inject",
    "provide",
    "contracts",
    "tags",
    "wires",
    "providers",
    "flags",
    mare_shared::WEB_ASSETS_DEF_FIELD,
    "required",
    "override",
    "config_api",
    "config_schema",
    "apply",
];

fn record_config_warnings(lua: &Lua, warnings: Vec<String>) -> anyhow::Result<()> {
    if warnings.is_empty() {
        return Ok(());
    }
    let Ok(Value::Table(_)) = lua.globals().raw_get::<Value>("mare") else { return Ok(()) };
    let list = mare_shared::lua::core::config::ensure_warnings_table(lua)?;
    // a definition is loaded more than once per evaluation (config discovery, rows, a reload's
    // prepare): each warning once
    let seen: Vec<String> = list.sequence_values::<String>().filter_map(Result::ok).collect();
    for warning in warnings {
        if !seen.contains(&warning) {
            tracing::warn!("{warning}");
            list.raw_push(warning)?;
        }
    }
    Ok(())
}

/// An unknown field is ignored, and said so the way an unknown option is: on the config
/// warning list (`mare._warnings`: stderr in headless / RPC / ACP, an error under `--strict-config`,
/// listed by /config and doctor).
fn warn_unread_fields(lua: &Lua, table: &Table, name: &str, file: &str) -> anyhow::Result<()> {
    let mut warnings = vec![];
    for pair in table.pairs::<Value, Value>() {
        let (key, _) = pair?;
        let Value::String(key) = key else { continue };
        let key = key.to_str()?.to_string();
        if DEF_FIELDS.contains(&key.as_str()) {
            continue;
        }
        warnings.push(format!(
            "plugin `{name}` ({file}): unknown field `{key}` is ignored{}",
            mare_shared::layout::closest_match(&key, DEF_FIELDS)
                .map(|near| format!(" — did you mean `{near}`?"))
                .unwrap_or_default()
        ));
    }
    warnings.sort();
    record_config_warnings(lua, warnings)
}

impl Kernel {
    /// Current monotonic plugin-definition revision counter across the process.
    pub fn current_def_revision() -> u64 {
        NEXT_PLUGIN_DEF_REVISION.load(Ordering::Relaxed)
    }

    /// Evaluate a plugin source into a definition.
    pub fn load_def(&self, src: &PluginSource) -> anyhow::Result<PluginDef> {
        let lua = self.lua();
        // every plugin runs in its own environment table (globals isolated, reads fall back to _G)
        let env = mare_shared::lua::isolated_env(lua)?;
        let chunk_name = src.chunk_name();
        let file = chunk_name.trim_start_matches('@');
        let source_hash = match src.file() {
            Some(path) => std::fs::read(&path).ok().map(|bytes| sha2::Sha256::digest(&bytes).into()),
            None => src.code.map(|code| sha2::Sha256::digest(code).into()),
        };
        let chunk = src
            .load_chunk(lua, env.clone())
            .map_err(|e| anyhow::anyhow!("loading plugin {} ({file}): {e}", src.name_hint))?;
        // a plugin file's top level may only `return { ... }`; the work goes
        // in `apply`. While the chunk runs its env answers only pure standard-library names and
        // refuses every other read (`mare`, `require`, io, ...) and every global write; the
        // normal metatable comes back before anything in the returned table runs.
        let normal = env.metatable();
        env.set_metatable(Some(top_level_guard(lua)?))?;
        let value = chunk.call::<Value>(());
        env.set_metatable(normal)?;
        let table = match value.map_err(|e| anyhow::anyhow!("loading plugin {} ({file}): {e}", src.name_hint))? {
            Value::Table(t) => t,
            other => anyhow::bail!(
                "loading plugin {} ({file}): a plugin file must end in `return {{ ... }}` (it returned {})",
                src.name_hint,
                other.type_name()
            ),
        };
        let name: String = match table.get::<Option<String>>("name")? {
            Some(s) => {
                let trimmed = s.trim();
                if trimmed.is_empty() {
                    anyhow::bail!(
                        "loading plugin {} ({file}): plugin `name` must be a non-empty string",
                        src.name_hint
                    );
                }
                trimmed.to_owned()
            }
            None => {
                table.raw_set("name", src.name_hint.as_str())?;
                src.name_hint.clone()
            }
        };
        // Bind `require` directly on the plugin's isolated environment table (caller identity
        // comes from the closure's owner, never from chunk names or call-stack inspection).
        env.raw_set("require", self.make_require(&name)?)?;
        self.parse_def_table(table, src, env, name, file, source_hash)
    }

    fn parse_def_table(
        &self,
        table: Table,
        src: &PluginSource,
        env: Table,
        name: String,
        file: &str,
        source_hash: Option<[u8; 32]>,
    ) -> anyhow::Result<PluginDef> {
        let lua = self.lua();
        // one declaration, no alias for the old pair
        let old: Vec<&str> = ["config", "config_types"]
            .into_iter()
            .filter(|k| !matches!(table.raw_get::<Value>(*k), Ok(Value::Nil)))
            .collect();
        if !old.is_empty() {
            anyhow::bail!(
                "loading plugin {name} ({file}): `{}` replaced by `config_schema` (one entry per option: \
                 `{{ type, default, desc, ... }}`); declare the options there",
                old.join("` and `")
            );
        }
        warn_unread_fields(lua, &table, &name, file)?;
        match table.raw_get::<Value>("config_schema")? {
            Value::Nil => {}
            Value::Table(schema) => {
                if let Err(err) = mare_shared::config_schema::validate(&schema) {
                    let msg = format!("plugin `{name}` ({file}): {err}");
                    let _ = record_config_warnings(lua, vec![msg.clone()]);
                    anyhow::bail!("{msg}");
                }
            }
            other => {
                let msg =
                    format!("plugin `{name}` ({file}): `config_schema` must be a table, got {}", other.type_name());
                let _ = record_config_warnings(lua, vec![msg.clone()]);
                anyhow::bail!("{msg}");
            }
        }
        let list = |key: &str| -> anyhow::Result<Vec<String>> {
            Ok(match table.get::<Value>(key)? {
                Value::Table(t) => t.sequence_values::<String>().collect::<mlua::Result<Vec<_>>>()?,
                Value::String(s) => vec![s.to_str()?.to_string()],
                _ => vec![],
            })
        };
        let inject = list("inject")?;
        let contracts = match table.get::<Value>("contracts")? {
            Value::Nil => Default::default(),
            value => crate::dispatch::services::parse_contracts(&self.0.lua, value)?,
        };
        let is_third_party = src.origin != Origin::Builtin;
        {
            let st = self.st();
            for (service, contract) in &contracts {
                if HOST_BUILTIN_SERVICES.contains(&service.as_str()) {
                    anyhow::bail!("plugin `{name}` cannot declare reserved host service `{service}` in `contracts`");
                }
                if st.contracts.contains_key(service) {
                    anyhow::bail!("plugin `{name}` cannot redeclare the built-in service contract `{service}`");
                }
                if contract.essential {
                    anyhow::bail!("plugin `{name}` cannot declare essential service `{service}`");
                }
                if contract.methods.values().any(crate::dispatch::contracts::MethodSpec::is_host) {
                    anyhow::bail!(
                        "plugin `{name}` cannot declare host-provided methods (`provider = \"host\"`) in service `{service}`"
                    );
                }
                if !contract.events.is_empty()
                    && crate::dispatch::contracts::is_protocol_reserved_event_root(
                        service,
                        contract.owner.as_deref().unwrap_or(service),
                        false,
                        is_third_party,
                    )
                {
                    anyhow::bail!("plugin `{name}` cannot declare events under protocol-reserved root `{service}`");
                }
                for event_name in contract.events.values().map(|e| &e.name) {
                    if st.contracts.values().flat_map(|c| c.events.values()).any(|e| &e.name == event_name) {
                        anyhow::bail!("plugin `{name}` event `{event_name}` conflicts with built-in contract event");
                    }
                    if let Some(other) = st.defs.iter().find(|d| {
                        d.name != name
                            && d.contracts.values().flat_map(|c| c.events.values()).any(|e| &e.name == event_name)
                    }) {
                        anyhow::bail!("plugin `{name}` event `{event_name}` conflicts with plugin `{}`", other.name);
                    }
                }
            }
        }
        let provide = list("provide")?;
        for service in &provide {
            if HOST_BUILTIN_SERVICES.contains(&service.as_str()) {
                anyhow::bail!("plugin `{name}` cannot provide reserved host service `{service}`");
            }
        }
        let flags = parse_flags(&name, table.get::<Value>("flags")?)?;
        let web = parse_web_def(&name, table.get::<Value>(mare_shared::WEB_ASSETS_DEF_FIELD)?)?;
        let tags = list("tags")?;
        let wires = list("wires")?;
        let providers = list("providers")?;
        Ok(PluginDef {
            name,
            source: src.clone(),
            table,
            env,
            inject,
            contracts,
            provide,
            flags,
            web,
            tags,
            wires,
            providers,
            replaced: None,
            replaced_provide: vec![],
            def_revision: NEXT_PLUGIN_DEF_REVISION.fetch_add(1, Ordering::Relaxed),
            source_hash,
        })
    }

    /// Insert or replace a [`PluginDef`] inside an isolated test kernel and refresh its event catalog
    /// without mutating VM-global CLI flags.
    pub fn upsert_test_def(&self, def: PluginDef) {
        let config = self.config();
        {
            let mut st = self.st();
            let state = &mut *st;
            if let Some(slot) = state.defs.iter_mut().find(|d| d.name == def.name) {
                *slot = def;
            } else {
                state.defs.push(def);
            }
            Self::strip_conflicting_events(&state.contracts, &mut state.defs, &mut state.problems, &config);
            Self::rebuild_event_catalog_locked(state, &config);
        }
        crate::dispatch::policy_prims::sync_points(self);
        self.sync_event_log_contracts();
    }

    /// Validate and register an inline Lua plugin definition table inside an isolated test kernel.
    pub fn register_test_def_table(&self, table: Table) -> mlua::Result<String> {
        let name: String = table
            .get::<Option<String>>("name")?
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| mlua::Error::runtime("plugin definition must have a non-empty string `name`"))?;
        let env = mare_shared::lua::isolated_env(self.lua())?;
        env.raw_set("require", self.make_require(&name)?)?;
        let src = PluginSource { name_hint: name.clone(), origin: Origin::User, path: None, code: None };
        let def = self
            .parse_def_table(table, &src, env, name.clone(), "<test>", None)
            .map_err(|e| mlua::Error::runtime(e.to_string()))?;
        self.upsert_test_def(def);
        Ok(name)
    }

    /// Synchronize declarative `PluginDef.flags` into the VM's shared [`mare_shared::flags::FlagStore`].
    pub fn sync_plugin_flags(&self) {
        let store = mare_shared::flags::FlagStore::of(self.lua());
        store.clear_source_prefix("plugin:");
        let specs: Vec<_> = self.st().defs.iter().flat_map(|d| d.flags.iter().cloned()).collect();
        for spec in specs {
            if let Ok(Some(warn)) = store.register(spec) {
                self.add_problem(warn);
            }
        }
    }

    /// Synchronize derived policy points, event log contracts, and plugin flags after `state.defs` changes.
    pub(crate) fn sync_defs_state(&self) {
        let config = self.config();
        {
            let mut st = self.st();
            let state = &mut *st;
            Self::strip_conflicting_events(&state.contracts, &mut state.defs, &mut state.problems, &config);
            Self::rebuild_event_catalog_locked(state, &config);
        }
        crate::dispatch::policy_prims::sync_points(self);
        self.sync_event_log_contracts();
        self.sync_plugin_flags();
    }

    /// Register definitions. A higher-origin definition with the same name replaces an earlier
    /// one; same-origin duplicates and reserved names ([`OverrideRefusal`]) are recorded as
    /// problems and returned (a warning, not an essential-plugin failure).
    pub fn set_defs(&self, defs: Vec<PluginDef>) -> Vec<OverrideRefusal> {
        let mut out: Vec<PluginDef> = Vec::new();
        let (_, refused) = overrides::merge(&mut out, defs);
        {
            let mut st = self.st();
            st.defs = out;
            push_unique_refusals(&mut st.override_refusals, &refused);
            st.problems.extend(refused.iter().map(OverrideRefusal::message));
        }
        self.sync_defs_state();
        refused
    }

    /// Add definitions to the running set (same-name rule as [`Self::set_defs`]). Returns the
    /// names that replaced a definition (the caller reloads those, [`Self::reload`], and starts
    /// the new ones, [`Self::start`] skips active plugins) and the refusals. Used when a project
    /// becomes trusted mid-session.
    #[cfg(any(test, feature = "test-support"))]
    pub fn merge_defs(&self, defs: Vec<PluginDef>) -> (Vec<String>, Vec<OverrideRefusal>) {
        let (replaced, refused) = {
            let mut st = self.st();
            let state = &mut *st;
            let (replaced, refused) = overrides::merge(&mut state.defs, defs);
            push_unique_refusals(&mut state.override_refusals, &refused);
            state.problems.extend(refused.iter().map(OverrideRefusal::message));
            (replaced, refused)
        };
        self.sync_defs_state();
        (replaced, refused)
    }

    fn strip_conflicting_events(
        builtin: &std::collections::BTreeMap<String, std::sync::Arc<ServiceContract>>,
        defs: &mut [PluginDef],
        problems: &mut Vec<String>,
        config: &serde_json::Value,
    ) {
        let mut owners: HashMap<String, String> = HashMap::new();
        for (svc, contract) in builtin {
            for spec in contract.events.values() {
                owners.insert(spec.name.clone(), format!("built-in contract `{svc}`"));
            }
        }
        let enabled = crate::dispatch::services::compute_enabled_provider_indices(defs, config);
        for idx in enabled {
            let def = &mut defs[idx];
            let plugin_name = def.name.clone();
            for contract in def.contracts.values_mut() {
                contract.events.retain(|_, spec| {
                    if let Some(existing) = owners.get(&spec.name) {
                        problems
                            .push(format!("plugin `{plugin_name}` event `{}` conflicts with {existing}", spec.name));
                        false
                    } else {
                        owners.insert(spec.name.clone(), format!("plugin `{plugin_name}`"));
                        true
                    }
                });
            }
        }
    }

    pub fn def_names(&self) -> Vec<String> {
        self.st().defs.iter().map(|d| d.name.clone()).collect()
    }

    /// All loaded plugin definitions currently registered on this kernel.
    pub fn plugin_defs(&self) -> Vec<PluginDef> {
        self.st().defs.clone()
    }

    /// The registered definition named `name` (the one that runs or would run).
    pub fn def(&self, name: &str) -> Option<PluginDef> {
        self.st().defs.iter().find(|d| d.name == name).cloned()
    }

    /// Records what every definition read for the current config declares (the host calls it
    /// with all of them, before leaving out the turned-off ones).
    pub fn set_declared(&self, declared: Vec<Declared>) {
        let config = self.config();
        {
            let mut st = self.st();
            st.declared = declared;
            Self::rebuild_event_catalog_locked(&mut st, &config);
        }
        crate::dispatch::policy_prims::sync_points(self);
        self.sync_event_log_contracts();
    }

    /// Records the host's same-origin duplicate and reserved-name refusals for `refused_definitions`.
    pub fn set_override_refusals(&self, refusals: Vec<OverrideRefusal>) {
        self.st().override_refusals = refusals;
    }

    /// What plugin `name` declares: its registered definition, else the last definition read
    /// under that name (one turned off by the config).
    /// Every definition read under `name` for the current config, in precedence order (lowest
    /// source first), whatever the config or the same-name rule made of it.
    pub fn declared_sources(&self, name: &str) -> Vec<Declared> {
        self.st().declared.iter().filter(|d| d.name == name).cloned().collect()
    }

    /// All effective definitions picked by the same-name rule (turned-off slots included).
    pub fn effective_declared(&self) -> Vec<Declared> {
        self.st().declared.iter().filter(|d| d.effective).cloned().collect()
    }

    pub fn declared(&self, name: &str) -> Option<Declared> {
        let st = self.st();
        st.defs
            .iter()
            .find(|d| d.name == name)
            .map(PluginDef::declared)
            .or_else(|| st.declared.iter().rev().find(|d| d.name == name && d.effective).cloned())
    }

    /// The plugins whose definition declares `value` in `field` (`"tags"`, `"wires"`, or
    /// `"providers"`): registered definitions in definition order, then the turned-off ones.
    pub fn declaring(&self, field: &str, value: &str) -> Vec<String> {
        let has = |d: &Declared| match field {
            "tags" => d.tags.iter().any(|t| t == value),
            "wires" => d.wires.iter().any(|w| w == value),
            "providers" => d.providers.iter().any(|p| p == value),
            _ => false,
        };
        let st = self.st();
        let mut out: Vec<String> = st.defs.iter().map(PluginDef::declared).filter(&has).map(|d| d.name).collect();
        // a turned-off name counts by its effective definition (the one that would have run)
        let mut seen: Vec<&str> = st.defs.iter().map(|d| d.name.as_str()).collect();
        for d in st.declared.iter().rev().filter(|d| d.effective) {
            if !seen.contains(&d.name.as_str()) {
                seen.push(&d.name);
                if has(d) {
                    out.push(d.name.clone());
                }
            }
        }
        out
    }

    /// The plugins that replaced a same-name definition (`override = true`): (name, the origin
    /// they replaced), for `/plugins` and `mare doctor`.
    pub fn plugin_overrides(&self) -> Vec<(String, Origin)> {
        self.st().defs.iter().filter_map(|d| d.replaced.map(|o| (d.name.clone(), o))).collect()
    }

    /// Plugin list with status, for `/plugins`.
    pub fn plugin_status(&self) -> Vec<(String, String, bool)> {
        self.plugin_status_in(&self.plugin_tree().unwrap_or_default())
    }

    /// [`Self::plugin_status`] over a tree snapshot the caller already took (one dump for
    /// several readings).
    pub fn plugin_status_in(&self, tree: &[crate::PluginTreeRow]) -> Vec<(String, String, bool)> {
        let active = |name: &str| Self::active_in(tree, name);
        self.st().defs.iter().map(|d| (d.name.clone(), d.source.origin.as_str().to_string(), active(&d.name))).collect()
    }
}

pub(crate) fn push_unique_refusals(dst: &mut Vec<OverrideRefusal>, src: &[OverrideRefusal]) {
    for r in src {
        if !dst.iter().any(|x| x.name == r.name && x.source.origin == r.source.origin && x.source.path == r.source.path)
        {
            dst.push(r.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_origin_plugin_definition_cannot_declare_essential_contract() {
        let k = Kernel::new(mlua::Lua::new(), serde_json::json!({})).unwrap();
        let src = PluginSource {
            name_hint: "demo-builtin".into(),
            origin: Origin::Builtin,
            path: None,
            code: Some(
                br#"return {
                    name = "demo-builtin",
                    contracts = {
                        demo_svc = {
                            essential = true,
                            methods = {
                                ping = { doc = "ping", result = { type = "boolean" } },
                            },
                        },
                    },
                    apply = function() end,
                }"#,
            ),
        };
        let err = k.load_def(&src).err().expect("essential plugin contract must be rejected regardless of origin");
        assert!(err.to_string().contains("cannot declare essential service `demo_svc`"), "{err}");
    }

    #[test]
    fn lua_web_panels_and_build_manifest_parse_normalize_and_reject_forgery() {
        let k = Kernel::new(mlua::Lua::new(), serde_json::json!({})).unwrap();
        let src = PluginSource {
            name_hint: "usage-ui".into(),
            origin: Origin::User,
            path: None,
            code: Some(
                br#"return {
                    name = "usage-ui",
                    web = {
                        dir = "dist",
                        build_manifest = "web-build.json",
                        panels = {
                            {
                                panel_id = "overview",
                                title = "Session Usage",
                                icon = "chart",
                                slot = "sidebar",
                                entry = "panels/overview.html",
                                scope = "session",
                                requires_services = {
                                    { service = "usage", methods = { "list", "get" }, optional_methods = { "reset" } },
                                },
                                order = 20,
                            },
                            {
                                panel_id = "host_info",
                                title = "Host Info",
                                slot = "future_slot",
                                entry = "panels/host.htm",
                                scope = "host",
                            },
                        },
                    },
                    apply = function() end,
                }"#,
            ),
        };
        let def = k.load_def(&src).unwrap();
        let web = def.web.expect("web def parsed");
        assert_eq!(web.dir, "dist");
        assert_eq!(web.build_manifest.as_deref(), Some("web-build.json"));
        assert_eq!(web.panels.len(), 2);
        assert_eq!(web.panels[0].panel_id, "overview");
        // Methods are normalized (sorted)
        assert_eq!(web.panels[0].requires_services[0].methods, vec!["get", "list"]);
        assert_eq!(web.panels[0].requires_services[0].optional_methods, vec!["reset"]);
        // Defaults on second panel
        assert_eq!(web.panels[1].slot, "future_slot");
        assert_eq!(web.panels[1].scope, mare_shared::web_panel::PanelScope::Host);
        assert_eq!(web.panels[1].order, 0);

        // Plugin forgery, invalid entry, wildcards, and unknown fields are rejected
        for bad_lua in [
            r#"return { name = "x", web = { dir = "dist", panels = { { plugin = "forged", panel_id = "a", title = "A", slot = "main", entry = "a.html" } } } }"#,
            r#"return { name = "x", web = { dir = "dist", panels = { { panel_id = "a", title = "A", slot = "main", entry = "../a.html" } } } }"#,
            r#"return { name = "x", web = { dir = "dist", panels = { { panel_id = "a", title = "A", slot = "main", entry = "a.html?x=1" } } } }"#,
            r#"return { name = "x", web = { dir = "dist", panels = { { panel_id = "a", title = "A", slot = "main", entry = "a.html", requires_services = { { service = "usage", methods = { "*" } } } } } } }"#,
            r#"return { name = "x", web = { dir = "dist", build_manifest = "../escape.json" } }"#,
        ] {
            let bad_src = PluginSource {
                name_hint: "bad".into(),
                origin: Origin::User,
                path: None,
                code: Some(bad_lua.as_bytes().to_vec().leak()),
            };
            assert!(k.load_def(&bad_src).is_err(), "expected failure for: {bad_lua}");
        }
    }

    #[test]
    fn plugin_omitting_name_defaults_table_name_and_empty_or_bad_on_invalid_fail() {
        let k = Kernel::new(mlua::Lua::new(), serde_json::json!({})).unwrap();
        let src = PluginSource {
            name_hint: "noname".into(),
            origin: Origin::User,
            path: None,
            code: Some(br#"return { apply = function() end }"#),
        };
        let def = k.load_def(&src).expect("omitted `name` must default to name_hint");
        assert_eq!(def.name, "noname");
        assert_eq!(def.table.get::<String>("name").unwrap(), "noname");

        let empty_src = PluginSource {
            name_hint: "empty".into(),
            origin: Origin::User,
            path: None,
            code: Some(br#"return { name = "  ", apply = function() end }"#),
        };
        assert!(k.load_def(&empty_src).is_err(), "empty plugin `name` must be rejected");

        let bad_on_invalid = PluginSource {
            name_hint: "bad-schema".into(),
            origin: Origin::User,
            path: None,
            code: Some(
                br#"return {
                    name = "bad-schema",
                    config_schema = {
                        nested = {
                            type = "object",
                            fields = { x = { type = "integer", default = 1, on_invalid = "bogus_mode" } },
                        },
                    },
                    apply = function() end,
                }"#,
            ),
        };
        let err = k.load_def(&bad_on_invalid).err().expect("unknown `on_invalid` must be rejected");
        assert!(err.to_string().contains("bogus_mode"), "{err}");
    }
}
