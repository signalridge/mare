//! Keymap inspection, mutation, and action invocation helpers exposed to RPC (`C9-6a`).

use std::collections::BTreeSet;

use mlua::{Function, Lua, Table, Value};
use serde_json::{Value as J, json};

use mare_shared::bindings::{CORE_ACTIONS, is_printable_key_name, is_reserved, key_label};
use mare_shared::lua::strict_lua_to_json;
use mare_shared::ui::UiShared;

/// Build a structured runtime keymap snapshot for external frontends (`contexts`, `actions`,
/// `bindings`, and missing/unbound essential diagnostics).
pub fn snapshot(lua: &Lua, shared: &UiShared, filter_context: Option<&str>) -> mlua::Result<J> {
    let km = shared.keymap.read().unwrap().clone();
    if let Some(ctx) = filter_context
        && let Err(e) = km.chain_for(ctx)
    {
        return Err(mlua::Error::runtime(e));
    }

    let mare: Table = lua.globals().get("mare")?;
    let keymap_tbl: Table = mare.get("keymap")?;
    let actions_fn: Function = keymap_tbl.get("actions")?;
    let lua_actions_val: Value = actions_fn.call(())?;
    let lua_actions_json = strict_lua_to_json(lua, lua_actions_val)?;

    let maps_tbl: Table = keymap_tbl.get("_maps")?;
    let mut binding_entries = Vec::new();
    let mut active_by_ctx_key: BTreeSet<(String, String)> = BTreeSet::new();

    for pair in maps_tbl.pairs::<String, Table>() {
        let (key, stack) = pair?;
        let mut raw_stack: Vec<Table> = Vec::new();
        for entry in stack.sequence_values::<Table>() {
            raw_stack.push(entry?);
        }
        // Walk from top to bottom so `active` marks the topmost unmasked entry per context.
        let mut seen_ctx: BTreeSet<String> = BTreeSet::new();
        for entry in raw_stack.into_iter().rev() {
            let context: String = entry.get("context")?;
            if let Some(filter) = filter_context
                && let Ok(chain) = km.chain_for(filter)
                && !chain.contains(&context.as_str())
            {
                continue;
            }
            let action_val: Value = entry.get("action")?;
            let unbound = matches!(action_val, Value::Boolean(false));
            let action = match action_val {
                Value::Boolean(false) => J::Bool(false),
                Value::String(s) => J::String(s.to_str()?.to_string()),
                _ => J::Null,
            };
            let desc: Option<String> = entry.get("desc")?;
            let rank_num: u8 = entry.get::<Option<u8>>("rank")?.unwrap_or(1);
            let rank = match rank_num {
                3 => "project",
                2 => "user",
                _ => "runtime",
            };
            let when_val: Value = entry.get("when")?;
            let when: Vec<String> = match when_val {
                Value::String(s) => vec![s.to_str()?.to_string()],
                Value::Table(t) => t.sequence_values::<String>().collect::<mlua::Result<_>>()?,
                _ => Vec::new(),
            };
            let seq: u64 = entry.get::<Option<u64>>("seq")?.unwrap_or(0);
            let declines = if unbound {
                false
            } else if let J::String(ref act) = action {
                km.stack(&context, &key).iter().find(|e| e.action == *act && e.seq == seq).is_some_and(|e| e.declines)
            } else {
                false
            };
            let top = seen_ctx.insert(context.clone());
            if top && !unbound {
                active_by_ctx_key.insert((context.clone(), key.clone()));
            }
            binding_entries.push(json!({
                "context": context,
                "key": key,
                "keyLabel": key_label(&key),
                "action": action,
                "unbound": unbound,
                "when": when,
                "declines": declines,
                "rank": rank,
                "desc": desc,
                "active": top && !unbound,
            }));
        }
    }
    binding_entries.sort_by(|a, b| {
        a["context"].as_str().cmp(&b["context"].as_str()).then_with(|| a["key"].as_str().cmp(&b["key"].as_str()))
    });

    let mut ctx_names: Vec<String> = if let Some(filter) = filter_context {
        km.chain_for(filter).map_err(mlua::Error::runtime)?.into_iter().map(str::to_string).collect()
    } else {
        km.bindable_contexts().into_iter().map(str::to_string).collect()
    };
    ctx_names.sort();
    ctx_names.dedup();
    let contexts: Vec<J> = ctx_names
        .iter()
        .filter_map(|name| {
            let def = km.context_def(name)?;
            let chain = km.chain_for(name).ok()?;
            Some(json!({
                "name": name,
                "parents": def.parents,
                "core": def.core,
                "bindable": def.bindable,
                "chain": chain,
            }))
        })
        .collect();

    let mut actions = Vec::new();
    let default_ctx = filter_context.unwrap_or("editor");
    let hint_chain = km.chain_for(default_ctx).unwrap_or_else(|_| vec!["editor", "global"]);
    if let J::Array(items) = lua_actions_json {
        for item in items {
            let name = item["name"].as_str().unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            let keys: Vec<String> = km.hint(name, &hint_chain).into_iter().map(str::to_string).collect();
            let mut row = item.clone();
            if let Some(obj) = row.as_object_mut() {
                obj.insert("keys".into(), J::Array(keys.into_iter().map(J::String).collect()));
            }
            actions.push(row);
        }
    }

    let missing_essential: Vec<J> = km
        .missing_essential()
        .into_iter()
        .map(|(action, context)| json!({ "action": action, "context": context }))
        .collect();
    let unbound_essential: Vec<J> = km
        .unbound_essential_actions()
        .into_iter()
        .map(|(context, action)| json!({ "action": action, "context": context }))
        .collect();

    Ok(json!({
        "contexts": contexts,
        "actions": actions,
        "bindings": binding_entries,
        "conflicts": {
            "missingEssential": missing_essential,
            "unboundEssential": unbound_essential,
        },
    }))
}

/// Arguments for [`set_binding`].
pub struct BindingSpec<'a> {
    pub context: &'a str,
    pub key: &'a str,
    pub action: &'a J,
    pub when: Option<&'a [String]>,
    pub unique: Option<bool>,
    pub desc: Option<&'a str>,
}

/// Resolution result for [`resolve_key_candidates`].
pub struct KeyResolution {
    pub key: String,
    pub candidates: Vec<(String, String)>,
    pub masked: bool,
}

/// Bind or mask `spec.key` in `spec.context` through `mare.keymap.set`, rejecting reserved keys (`ctrl+c`).
pub fn set_binding(lua: &Lua, shared: &UiShared, spec: BindingSpec<'_>) -> mlua::Result<(Table, String)> {
    let norm = shared.normalize_key(spec.key);
    if is_reserved(&norm) {
        return Err(mlua::Error::runtime(format!("mare.keymap.set: {norm} is reserved by the core")));
    }
    let lua_action = match spec.action {
        J::Bool(false) => Value::Boolean(false),
        J::String(s) => Value::String(lua.create_string(s)?),
        _ => return Err(mlua::Error::runtime("keymap.set: action must be a string or false")),
    };
    let opts = lua.create_table()?;
    if let Some(when_list) = spec.when {
        let wt = lua.create_table()?;
        for (i, w) in when_list.iter().enumerate() {
            wt.set(i + 1, w.as_str())?;
        }
        opts.set("when", wt)?;
    }
    if let Some(u) = spec.unique {
        opts.set("unique", u)?;
    }
    if let Some(d) = spec.desc {
        opts.set("desc", d)?;
    }
    let mare: Table = lua.globals().get("mare")?;
    let set_fn: Function = mare.get::<Table>("keymap")?.get("set")?;
    let handle: Table = set_fn.call((spec.context, spec.key, lua_action, opts))?;
    let normalized_key: String = handle.get("key")?;
    Ok((handle, normalized_key))
}

/// Remove a specific keymap handle previously returned by [`set_binding`].
pub fn remove_handle(lua: &Lua, handle: Table) -> mlua::Result<()> {
    let mare: Table = lua.globals().get("mare")?;
    let rem_fn: Function = mare.get::<Table>("keymap")?.get("remove")?;
    rem_fn.call::<()>(handle)
}

/// Delete the topmost runtime binding of `key` in `context` (`mare.keymap.del`).
pub fn del_binding(lua: &Lua, context: &str, key: &str) -> mlua::Result<String> {
    let mare: Table = lua.globals().get("mare")?;
    let keymap: Table = mare.get("keymap")?;
    let ui: Table = mare.get("ui")?;
    let norm_fn: Function = ui.get("normalize_key")?;
    let norm: String = norm_fn.call(key)?;
    let del_fn: Function = keymap.get("del")?;
    del_fn.call::<()>((context, key))?;
    Ok(norm)
}

/// Resolve candidate `(context, action)` pairs for `key` on `context` given current predicate bits.
pub fn resolve_key_candidates(
    shared: &UiShared,
    context: &str,
    key: &str,
    state_bits: u8,
) -> std::result::Result<KeyResolution, String> {
    let km = shared.keymap.read().unwrap();
    let chain = km.chain_for(context)?;
    let norm = shared.normalize_key(key);
    let printable = is_printable_key_name(&norm);
    let (raw, masked) = km.chain_resolve(&chain, &norm, state_bits, printable);
    let candidates = raw.into_iter().map(|(c, a)| (c.to_string(), a.to_string())).collect();
    Ok(KeyResolution { key: norm, candidates, masked })
}

/// Invoke `mare.keymap._invoke(action, ev)` synchronously up to its first yield.
/// Returns `Ok(None)` when `action` is not a registered Lua action/fn (so caller checks core actions).
pub async fn invoke_lua_action(
    lua: &Lua,
    action: &str,
    key: Option<&str>,
    context: Option<&str>,
) -> mlua::Result<Option<bool>> {
    let mare: Table = lua.globals().get("mare")?;
    let keymap: Table = mare.get("keymap")?;
    let invoke: Function = keymap.get("_invoke")?;
    let ev = lua.create_table()?;
    if let Some(k) = key {
        ev.set("key", k)?;
    }
    if let Some(ctx) = context {
        ev.set("context", ctx)?;
    }
    invoke.call_async::<Option<bool>>((action, ev)).await
}

/// Look up whether `name` is a known core action in `CORE_ACTIONS`.
pub fn is_core_action(name: &str) -> bool {
    CORE_ACTIONS.iter().any(|a| a.name == name)
}

/// Helper to build predicate bits from simple state flags.
pub fn state_bits(editor_empty: bool, working: bool) -> u8 {
    let mut b = 0;
    if editor_empty {
        b |= mare_shared::bindings::EDITOR_EMPTY;
    }
    if working {
        b |= mare_shared::bindings::WORKING;
    }
    b
}
