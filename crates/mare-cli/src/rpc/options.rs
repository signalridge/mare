//! `options.get` / `options.set` / `config.describe`: RPC transport adapter over
//! [`mare_host::config::options`], adding connection authorization and `base_opts` /
//! `runtime_defaults` sync while preserving exact wire shapes.

use std::collections::BTreeMap;

use mare_host::config::options::{self as host_options, SetError};

use super::*;

pub(super) async fn options_get(host: &Host, keys: Option<Vec<String>>, describe: bool) -> Result<J> {
    let raw = host_options::get(&host.kernel, keys, describe).await?;
    if !describe {
        return Ok(raw);
    }
    let descriptors: BTreeMap<String, proto::OptionDescriptor> = serde_json::from_value(raw)?;
    Ok(serde_json::to_value(descriptors)?)
}

pub(super) async fn config_describe(host: &Host, keys: Option<Vec<String>>) -> Result<J> {
    let raw = host_options::get(&host.kernel, keys, true).await?;
    let options: BTreeMap<String, proto::OptionDescriptor> = serde_json::from_value(raw)?;
    let warnings = host_options::redacted_warnings(&host.kernel).await?;
    Ok(serde_json::to_value(proto::ConfigDescribeResult { options, warnings })?)
}

/// Set an option backed by a service operation: remote-exported methods go through their contract
/// using their first ordered parameter name, any other service through its Lua operation.
async fn service_set(
    conn: &Rc<Conn>,
    session_id: &str,
    host: &Host,
    service: &str,
    method: &str,
    value: J,
) -> std::result::Result<(), proto::RpcError> {
    if let Some(spec) = host.kernel.service_method(service, method)
        && let Some(key) = spec.order.first()
    {
        let mut args = json!({ key: value });
        if spec.scope == mare_kernel::contracts::Scope::Session {
            args["session_id"] = J::String(session_id.to_owned());
        }
        return super::services::call(conn, service, method, args).await.map(|_| ());
    }
    call_service(host, service, method, vec![value]).await.map(|_| ()).map_err(super::failure)
}

fn merge_json_value(dst: &mut J, src: &J) {
    match (dst, src) {
        (J::Object(dst_map), J::Object(src_map)) => {
            for (k, v) in src_map {
                match dst_map.get_mut(k) {
                    Some(existing) => merge_json_value(existing, v),
                    None => {
                        dst_map.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        (dst_slot, src_val) => *dst_slot = src_val.clone(),
    }
}

fn nest_dotted(segments: &[&str], value: J) -> J {
    let mut cur = value;
    for seg in segments.iter().rev() {
        let mut map = serde_json::Map::new();
        map.insert((*seg).to_owned(), cur);
        cur = J::Object(map);
    }
    cur
}

fn remove_nested_path(target: &mut J, segments: &[&str]) {
    let Some((first, rest)) = segments.split_first() else {
        return;
    };
    let Some(map) = target.as_object_mut() else {
        return;
    };
    if rest.is_empty() {
        map.remove(*first);
        return;
    }
    if let Some(child) = map.get_mut(*first) {
        remove_nested_path(child, rest);
        if child.as_object().is_some_and(serde_json::Map::is_empty) {
            map.remove(*first);
        }
    }
}

/// Fold any existing `parent.*` subkeys in `options` into `options[parent]` before merging `value`.
fn fold_existing_subkeys(options: &mut serde_json::Map<String, J>, parent: &str) {
    let prefix = format!("{parent}.");
    let subkeys: Vec<(String, J)> =
        options.iter().filter(|(k, _)| k.starts_with(&prefix)).map(|(k, v)| (k.clone(), v.clone())).collect();
    if subkeys.is_empty() {
        return;
    }
    options.retain(|k, _| !k.starts_with(&prefix));
    let entry = options.entry(parent.to_owned()).or_insert_with(|| J::Object(serde_json::Map::new()));
    if !entry.is_object() {
        *entry = J::Object(serde_json::Map::new());
    }
    for (sub_k, sub_v) in subkeys {
        if let Some(rest) = sub_k.strip_prefix(&prefix) {
            let segs: Vec<&str> = rest.split('.').collect();
            let nested = nest_dotted(&segs, sub_v);
            merge_json_value(entry, &nested);
        }
    }
}

/// Merge one committed option write into `defaults.options`, matching `config_txn.lua`'s merge
/// semantics (whole-replaced `list`/`union` options replace; nested object/map options fold
/// dotted subpaths into their parent object and merge by key).
fn merge_runtime_default_option(lua: &mlua::Lua, options: &mut serde_json::Map<String, J>, key: &str, value: &J) {
    if let Some(rest) = key.strip_prefix("plugins.") {
        let mut parts = rest.split('.');
        if let (Some(plugin), Some(opt)) = (parts.next(), parts.next()) {
            let deeper: Vec<&str> = parts.collect();
            let parent = format!("plugins.{plugin}.{opt}");
            let whole = mare_shared::lua::core::config::is_plugin_option_whole(lua, plugin, opt);
            if deeper.is_empty() {
                let prefix = format!("{parent}.");
                if value.is_null() {
                    options.retain(|k, _| !k.starts_with(&prefix));
                    options.remove(&parent);
                } else if whole || !value.is_object() {
                    options.retain(|k, _| !k.starts_with(&prefix));
                    options.insert(parent, value.clone());
                } else {
                    fold_existing_subkeys(options, &parent);
                    match options.get_mut(&parent) {
                        Some(existing) if existing.is_object() => merge_json_value(existing, value),
                        _ => {
                            options.insert(parent, value.clone());
                        }
                    }
                }
                return;
            }
            if !whole {
                let key_prefix = format!("{key}.");
                options.retain(|k, _| k != key && !k.starts_with(&key_prefix));
                fold_existing_subkeys(options, &parent);
                if value.is_null() {
                    if let Some(existing) = options.get_mut(&parent) {
                        remove_nested_path(existing, &deeper);
                        if existing.as_object().is_some_and(serde_json::Map::is_empty) {
                            options.remove(&parent);
                        }
                    }
                } else {
                    let nested = nest_dotted(&deeper, value.clone());
                    match options.get_mut(&parent) {
                        Some(existing) if existing.is_object() => merge_json_value(existing, &nested),
                        _ => {
                            options.insert(parent, nested);
                        }
                    }
                }
                return;
            }
            // Dotted write below a `union`/`list`: update in-place if the parent object is already
            // recorded in runtime defaults; otherwise preserve the dotted key so replay stays dotted.
            if let Some(existing) = options.get_mut(&parent)
                && existing.is_object()
            {
                if value.is_null() {
                    remove_nested_path(existing, &deeper);
                } else {
                    let nested = nest_dotted(&deeper, value.clone());
                    merge_json_value(existing, &nested);
                }
                return;
            }
            let prefix = format!("{key}.");
            if value.is_null() {
                options.retain(|existing, _| !existing.starts_with(&prefix));
                options.remove(key);
            } else if value.is_object() {
                fold_existing_subkeys(options, key);
                match options.get_mut(key) {
                    Some(existing) if existing.is_object() => merge_json_value(existing, value),
                    _ => {
                        options.insert(key.to_owned(), value.clone());
                    }
                }
            } else {
                options.retain(|existing, _| !existing.starts_with(&prefix));
                options.insert(key.to_owned(), value.clone());
            }
            return;
        }
    }

    // Core and plugin-manager options whole-replace on `mare.o[k] = v` (`C[name] = sanitized`).
    let prefix = format!("{key}.");
    options.retain(|existing, _| !existing.starts_with(&prefix));
    if value.is_null() {
        options.remove(key);
    } else {
        options.insert(key.to_owned(), value.clone());
    }
}

pub(super) async fn options_set(
    conn: &Rc<Conn>,
    rt: &Rc<SessionRuntime>,
    values: serde_json::Map<String, J>,
    sync_base: bool,
) -> std::result::Result<(), proto::RpcError> {
    let refuse = |code: proto::ErrorCode, message: String| proto::RpcError::core(code, message);
    let host = &rt.host;
    // An option backed by a contract operation is that operation: the same authorization.
    for &(key, service, operation) in host_options::service_backed_options() {
        if values.contains_key(key) && !super::services::permits_on(conn, host, service, operation) {
            return Err(refuse(
                proto::ErrorCode::InvalidArguments,
                format!("option `{key}` needs `{service}.{operation}` on this connection"),
            ));
        }
    }

    let set_res = host_options::set_with_service_caller(
        &host.kernel,
        &values,
        false,
        |service, method, value| service_set(conn, &rt.session_id, host, service, method, value),
        |e: &proto::RpcError| e.message().to_string(),
    )
    .await;

    let sync_entries = |entries: &serde_json::Map<String, J>| {
        if !sync_base || entries.is_empty() {
            return;
        }
        let _ = conn.rpc.refresh_runtime_defaults();
        let mut defaults = conn.rpc.runtime_defaults.borrow_mut();
        defaults.anchor_session_id = Some(rt.session_id.clone());
        defaults.anchor_host = Some(Arc::downgrade(&rt.host));
        defaults.anchor_reload_epoch = Some(rt.host.reload_epoch());
        defaults.switched_anchor = None;
        for (k, v) in entries {
            match k.as_str() {
                "model" => defaults.model = (!v.is_null()).then_some(v.clone()),
                "effort" => defaults.effort = (!v.is_null()).then_some(v.clone()),
                _ => merge_runtime_default_option(host.lua(), &mut defaults.options, k, v),
            }
        }
    };

    match set_res {
        Ok(_outcome) => {
            sync_entries(&values);
            Ok(())
        }
        Err(SetError::InvalidArguments { message, committed }) => {
            sync_entries(&committed);
            Err(refuse(proto::ErrorCode::InvalidArguments, message))
        }
        Err(SetError::ReloadFailed { message, data, committed }) => {
            if data.committed {
                sync_entries(&committed);
            }
            let wire = proto::RpcError::coded("options.reload_failed", message);
            Err(match serde_json::to_value(&*data) {
                Ok(val) => wire.with_data(val),
                Err(_) => wire,
            })
        }
        Err(SetError::Internal(err)) => Err(super::failure(err)),
        Err(SetError::Service { error, committed }) => {
            sync_entries(&committed);
            Err(error)
        }
    }
}
