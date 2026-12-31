//! Heavy blocking edit and diff bindings (`replace`, `apply_patch`, `diff`, `diff_stats`).

use std::path::{Path, PathBuf};

use mlua::{Lua, MultiValue, Table, Value};

use mare_edit::{apply_patch, replace};
use mare_shared::lua::{nil_err, rt_err};

async fn check_patch_read_policy(
    lua: &Lua,
    active: Option<&crate::exec_ctx::Active>,
    patch: &str,
    cwd: &Path,
) -> mlua::Result<()> {
    if let Some(a) = active {
        // planning reads every file the patch touches: inside a tool call those reads go
        // through the same policy check as mare.fs.read first, so a read-denied file's
        // contents (or existence, via the error text) never reach the model
        if let Ok(hunks) = apply_patch::parse_patch(patch) {
            for h in &hunks {
                let (p, move_to) = match h {
                    apply_patch::Hunk::Add { path, .. } => (path, None),
                    apply_patch::Hunk::Delete { path } => (path, None),
                    apply_patch::Hunk::Update { path, move_to, .. } => (path, move_to.as_ref()),
                };
                let abs = if p.is_absolute() { p.clone() } else { cwd.join(p) };
                crate::exec_ctx::check_with(lua, a, "read", &abs.to_string_lossy())?;
                if let Some(dst) = move_to {
                    let dst_abs = if dst.is_absolute() { dst.clone() } else { cwd.join(dst) };
                    crate::exec_ctx::check_with(lua, a, "read", &dst_abs.to_string_lossy())?;
                }
            }
        }
    }
    Ok(())
}

/// Run the patch planner with optional preview read policies enforced directly inside the
/// planner's unified read entrypoint (using the resolved physical path from
/// `check_read_with_symlink`).
fn plan_with_preview_policies(
    patch: &str,
    cwd: &Path,
    max_bytes: u64,
    preview_policies: &[crate::ossandbox::Policy],
) -> Result<Vec<apply_patch::FileChange>, apply_patch::PatchError> {
    if preview_policies.is_empty() {
        return apply_patch::compute_changes_with_max_bytes(patch, cwd, max_bytes);
    }
    let changes = apply_patch::compute_changes_with_reader(patch, cwd, |path, what| {
        let physical = crate::fs::check_read_with_symlink(preview_policies, path, cwd).map_err(|source| {
            apply_patch::PatchError::Io {
                context: format!("cannot {what} {}: blocked by policy", path.display()),
                source,
            }
        })?;
        apply_patch::read_file_bounded(&physical, what, max_bytes)
    })?;
    for ch in &changes {
        if let Some(dst) = &ch.move_to {
            crate::fs::check_read_with_symlink(preview_policies, dst, cwd).map_err(|source| {
                apply_patch::PatchError::Io {
                    context: format!("cannot move to {}: blocked by policy", dst.display()),
                    source,
                }
            })?;
        }
    }
    Ok(changes)
}

fn build_patch_result(lua: &Lua, changes: Vec<apply_patch::FileChange>) -> mlua::Result<MultiValue> {
    let t = lua.create_table()?;
    let list = lua.create_table()?;
    for (i, ch) in changes.iter().enumerate() {
        let e = lua.create_table()?;
        e.set("path", ch.path.to_string_lossy().into_owned())?;
        e.set("move_to", ch.move_to.as_ref().map(|p| p.to_string_lossy().into_owned()))?;
        e.set("kind", format!("{:?}", ch.kind).to_lowercase())?;
        e.set("old", ch.old.clone())?;
        e.set("new", ch.new.clone())?;
        list.set(i + 1, e)?;
    }
    t.set("changes", list)?;
    t.set("summary", apply_patch::summarize(&changes))?;
    Ok(MultiValue::from_vec(vec![Value::Table(t)]))
}

async fn apply_patch_remote(
    lua: &Lua,
    patch: String,
    remote_cwd: String,
    remote: std::sync::Arc<crate::target::RemoteTarget>,
    max_bytes: u64,
) -> mlua::Result<MultiValue> {
    use mare_exec::client::ExecError;
    use std::collections::HashMap;
    crate::target::check_remote_exec_policy(lua, remote.handle.id())?;
    let hunks = match apply_patch::parse_patch(&patch) {
        Ok(h) if !h.is_empty() => h,
        Ok(_) => return nil_err(lua, "patch must contain at least one file"),
        Err(e) => return nil_err(lua, e),
    };
    let conn = match remote.open_and_remember().await {
        Ok(c) => c,
        Err(e) => {
            return Ok(MultiValue::from_vec(vec![
                Value::Nil,
                Value::String(lua.create_string(e.to_string())?),
                Value::String(lua.create_string(e.code().unwrap_or("ENV_OFFLINE"))?),
            ]));
        }
    };
    let mut cache: HashMap<String, Result<Option<String>, String>> = HashMap::new();
    let mut real_map: HashMap<String, PathBuf> = HashMap::new();
    let cwd_path = PathBuf::from(&remote_cwd);
    for h in &hunks {
        let (p, move_to) = match h {
            apply_patch::Hunk::Add { path, .. } => (path, None),
            apply_patch::Hunk::Delete { path } => (path, None),
            apply_patch::Hunk::Update { path, move_to, .. } => (path, move_to.as_ref()),
        };
        let key = remote.resolve_path_with(conn.info(), &p.to_string_lossy(), Some(&remote_cwd));
        let real_key = if let Some(rk) = real_map.get(&key) {
            rk.to_string_lossy().into_owned()
        } else {
            let rk = match conn.realpath(&key).await {
                Ok(r) => r,
                Err(ExecError::Fs { kind, .. }) if kind == "not_found" => key.clone(),
                Err(e @ ExecError::Env { .. }) => {
                    return Ok(MultiValue::from_vec(vec![
                        Value::Nil,
                        Value::String(lua.create_string(e.to_string())?),
                        Value::String(lua.create_string(e.code().unwrap_or("ENV_LOST"))?),
                    ]));
                }
                Err(_) => key.clone(),
            };
            real_map.insert(key.clone(), PathBuf::from(&rk));
            rk
        };
        if let Some(dst) = move_to {
            let dkey = remote.resolve_path_with(conn.info(), &dst.to_string_lossy(), Some(&remote_cwd));
            if let std::collections::hash_map::Entry::Vacant(e) = real_map.entry(dkey) {
                let drk = match conn.realpath(e.key()).await {
                    Ok(r) => r,
                    Err(ExecError::Fs { kind, .. }) if kind == "not_found" => e.key().clone(),
                    Err(err @ ExecError::Env { .. }) => {
                        return Ok(MultiValue::from_vec(vec![
                            Value::Nil,
                            Value::String(lua.create_string(err.to_string())?),
                            Value::String(lua.create_string(err.code().unwrap_or("ENV_LOST"))?),
                        ]));
                    }
                    Err(_) => e.key().clone(),
                };
                e.insert(PathBuf::from(drk));
            }
        }
        if cache.contains_key(&real_key) {
            continue;
        }
        let abs = if p.is_absolute() { p.clone() } else { cwd_path.join(p) };
        let read_res = match conn.read(&real_key, Some(max_bytes)).await {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(text) => Ok(Some(text)),
                Err(_) => Err(format!("cannot read {}: invalid UTF-8 text (not_text)", abs.display())),
            },
            Err(ExecError::Fs { kind, .. }) if kind == "not_found" => Ok(None),
            Err(e @ ExecError::Env { .. }) => {
                return Ok(MultiValue::from_vec(vec![
                    Value::Nil,
                    Value::String(lua.create_string(e.to_string())?),
                    Value::String(lua.create_string(e.code().unwrap_or("ENV_LOST"))?),
                ]));
            }
            Err(e) => Err(e.to_string()),
        };
        cache.insert(real_key, read_res);
    }
    let remote_for_resolve = std::sync::Arc::clone(&remote);
    let info = conn.info().clone();
    let cwd_for_plan = cwd_path.clone();
    let cwd_str = remote_cwd.clone();
    let r = tokio::task::spawn_blocking(move || {
        let key_fn = |path: &Path| {
            let key = remote_for_resolve.resolve_path_with(&info, &path.to_string_lossy(), Some(&cwd_str));
            real_map.get(&key).cloned().unwrap_or_else(|| PathBuf::from(key))
        };
        apply_patch::compute_changes_virtual(&patch, &cwd_for_plan, &key_fn, |path, what| {
            let rk = key_fn(path).to_string_lossy().into_owned();
            match cache.get(&rk) {
                Some(Ok(opt)) => Ok(opt.clone()),
                Some(Err(msg)) => Err(apply_patch::PatchError::Io {
                    context: format!("failed to read file to {what} {}", path.display()),
                    source: std::io::Error::other(msg.clone()),
                }),
                None => Ok(None),
            }
        })
    })
    .await
    .map_err(rt_err)?;
    match r {
        Ok(changes) => build_patch_result(lua, changes),
        Err(e) => nil_err(lua, e),
    }
}

async fn apply_patch_exec(
    lua: Lua,
    patch: String,
    opts: Option<Table>,
    cwd: PathBuf,
    active: mlua::Result<Option<crate::exec_ctx::Active>>,
) -> mlua::Result<MultiValue> {
    let max_bytes = match opts.as_ref().map(|o| o.get::<Option<i64>>("max_bytes")).transpose()?.flatten() {
        Some(n) if n < 0 => return Err(rt_err("max_bytes must be a non-negative integer")),
        Some(n) => n as u64,
        None => apply_patch::DEFAULT_FILE_MAX_BYTES,
    };
    let remote_target = opts
        .as_ref()
        .and_then(|o| o.get::<Option<mlua::AnyUserData>>("target").ok().flatten())
        .and_then(|ud| ud.borrow::<crate::target::Target>().ok().and_then(|t| t.remote_target()));
    if let Some(remote) = remote_target {
        let remote_cwd =
            opts.as_ref().and_then(|o| o.get::<Option<String>>("cwd").ok().flatten()).unwrap_or_else(|| "/".into());
        return apply_patch_remote(&lua, patch, remote_cwd, remote, max_bytes).await;
    }
    let preview_policies = crate::fs::resolve_policies_key(&lua, opts.as_ref(), "preview_policies", &cwd)?;
    check_patch_read_policy(&lua, active?.as_ref(), &patch, &cwd).await?;
    let r = tokio::task::spawn_blocking(move || plan_with_preview_policies(&patch, &cwd, max_bytes, &preview_policies))
        .await
        .map_err(rt_err)?;
    match r {
        Ok(changes) => build_patch_result(&lua, changes),
        Err(e) => nil_err(&lua, e),
    }
}

fn parse_patch_paths(lua: &Lua, patch: &str, resolve_cwd: Option<&Path>) -> mlua::Result<MultiValue> {
    let hunks = match apply_patch::parse_patch(patch) {
        Ok(hunks) if !hunks.is_empty() => hunks,
        Ok(_) => return nil_err(lua, "patch must contain at least one file"),
        Err(err) => return nil_err(lua, err),
    };
    let result = lua.create_table()?;
    for (index, hunk) in hunks.into_iter().enumerate() {
        let (kind, path, move_to) = match hunk {
            apply_patch::Hunk::Add { path, .. } => ("add", path, None),
            apply_patch::Hunk::Delete { path } => ("delete", path, None),
            apply_patch::Hunk::Update { path, move_to, .. } => ("update", path, move_to),
        };
        let format_path = |p: &Path| {
            let raw = p.to_str().filter(|s| !s.is_empty() && !s.contains('\0'))?;
            match resolve_cwd {
                Some(cwd) => {
                    let p = Path::new(raw);
                    let raw_abs = if p.is_absolute() { p.to_path_buf() } else { cwd.join(p) };
                    let abs: PathBuf = raw_abs.components().collect();
                    abs.to_str().map(str::to_owned)
                }
                None => Some(raw.to_owned()),
            }
        };
        let Some(path) = format_path(&path) else {
            return nil_err(lua, "patch contains an invalid path");
        };
        let move_to = match move_to {
            Some(path) => match format_path(&path) {
                Some(path) => Some(path),
                None => return nil_err(lua, "patch contains an invalid destination path"),
            },
            None => None,
        };
        let item = lua.create_table()?;
        item.set("kind", kind)?;
        item.set("path", path)?;
        item.set("move_to", move_to)?;
        result.set(index + 1, item)?;
    }
    Ok(MultiValue::from_vec(vec![Value::Table(result)]))
}

pub(super) fn register_edit_ops(lua: &Lua, t: &Table, cwd: PathBuf) -> mlua::Result<()> {
    // Heavy edit/diff work runs on the blocking pool so the single-threaded runtime (TUI,
    // streaming, agent loop) never stalls on large files. These are async: call them from
    // coroutines (tools, listeners, spawned tasks).
    let c = cwd.clone();
    t.set(
        "patch_paths",
        mare_shared::lua::reg::sync_fn(
            lua,
            "mare.text.patch_paths",
            move |lua, (patch, opts): (String, Option<Table>)| {
                let resolve = match opts {
                    Some(o) => o.get::<Option<bool>>("resolve")?.unwrap_or(false),
                    None => false,
                };
                parse_patch_paths(lua, &patch, resolve.then_some(c.as_path()))
            },
        )?,
    )?;
    use mare_shared::lua::reg;
    reg::set_async_fn(
        lua,
        t,
        "mare.text",
        "replace",
        |lua, (s, old, new, all): (String, String, String, Option<bool>)| async move {
            let r = tokio::task::spawn_blocking(move || replace::replace(&s, &old, &new, all.unwrap_or(false)))
                .await
                .map_err(rt_err)?;
            match r {
                Ok(v) => Ok(MultiValue::from_vec(vec![Value::String(lua.create_string(&v)?)])),
                Err(e) => Ok(MultiValue::from_vec(vec![
                    Value::Nil,
                    Value::String(lua.create_string(e.to_string())?),
                    Value::String(lua.create_string(e.code())?),
                ])),
            }
        },
    )?;
    // apply_patch(patch, {max_bytes?, preview_policies?}) -> {changes={{path, kind, move_to, old, new}}, summary} | nil, err
    reg::set_async_fn(lua, t, "mare.text", "apply_patch", move |lua, (patch, o): (String, Option<Table>)| {
        let c = cwd.clone();
        // captured before any await: the tool execution context of the caller
        let active = crate::exec_ctx::active(&lua);
        async move { apply_patch_exec(lua, patch, o, c, active).await }
    })?;
    // diff(old, new, {context=3, path}) -> unified diff text, added, removed, lines (async,
    // blocking pool). One diff serves all four: `added` / `removed` count exactly like
    // `diff_stats`, `lines` is the longer side's line count (`ui.Diff{unified=, lines=}` sizes
    // its gutter with it) — an edit result stores these instead of both texts.
    reg::set_async_fn(lua, t, "mare.text", "diff", |_, (old, new, o): (String, String, Option<Table>)| async move {
        let ctx = o.as_ref().and_then(|o| o.get::<Option<usize>>("context").ok().flatten()).unwrap_or(3);
        let path = o.as_ref().and_then(|o| o.get::<Option<String>>("path").ok().flatten()).unwrap_or_default();
        tokio::task::spawn_blocking(move || {
            let e = mare_edit::unified_edit(&old, &new, ctx, &path);
            (e.text, e.added, e.removed, e.lines)
        })
        .await
        .map_err(rt_err)
    })?;
    reg::set_async_fn(lua, t, "mare.text", "diff_stats", |_, (old, new): (String, String)| async move {
        tokio::task::spawn_blocking(move || mare_edit::diff_stats(&old, &new)).await.map_err(rt_err)
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn apply_patch_is_plan_only_and_enforces_preview_policies() {
        let dir = std::env::temp_dir().join(format!("mare-edit-policy-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.txt"), "hello\n").unwrap();

        let lua = Lua::new();
        let spec: Value = lua.load("return { level = 'workspace-write' }").eval().unwrap();
        let policy = crate::ossandbox::Policy::from_lua(&lua, &spec, &dir).unwrap().unwrap();
        let active = crate::exec_ctx::Active { ctx: lua.create_table().unwrap(), policy, cwd: dir.clone() };
        let patch = "*** Begin Patch\n*** Update File: a.txt\n*** Move to: b.txt\n@@\n-hello\n+world\n*** End Patch\n";
        let mv = apply_patch_exec(lua.clone(), patch.to_string(), None, dir.clone(), Ok(Some(active))).await.unwrap();
        let first = mv.into_iter().next().unwrap();
        assert!(first.is_table(), "expected plan table, got {first:?}");
        assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "hello\n");
        assert!(!dir.join("b.txt").exists(), "plan-only apply_patch must not modify files on disk");

        // Unified preview reader denies `Add File` overwrite targeting a `deny_read` file (and
        // symlinks resolving to it).
        let secret = dir.join("secret.txt");
        std::fs::write(&secret, "secret\n").unwrap();
        let deny_spec: Value = lua
            .load(format!(
                "return {{ level = 'read-only', deny_read = {{ {} }} }}",
                serde_json::to_string(&secret.to_string_lossy()).unwrap()
            ))
            .eval()
            .unwrap();
        let deny_policy = crate::ossandbox::Policy::from_lua(&lua, &deny_spec, &dir).unwrap().unwrap();
        let add_secret = "*** Begin Patch\n*** Add File: secret.txt\n+overwrite\n*** End Patch\n";
        let denied = plan_with_preview_policies(
            add_secret,
            &dir,
            apply_patch::DEFAULT_FILE_MAX_BYTES,
            std::slice::from_ref(&deny_policy),
        );
        assert!(denied.is_err(), "preview_policies must reject Add File overwrite on deny_read file");

        #[cfg(unix)]
        {
            let link = dir.join("secret_link.txt");
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&secret, &link).unwrap();
            let update_link = "*** Begin Patch\n*** Update File: secret_link.txt\n@@\n-secret\n+x\n*** End Patch\n";
            let link_denied = plan_with_preview_policies(
                update_link,
                &dir,
                apply_patch::DEFAULT_FILE_MAX_BYTES,
                std::slice::from_ref(&deny_policy),
            );
            assert!(link_denied.is_err(), "preview_policies must reject symlink targeting deny_read file");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn apply_patch_propagates_planning_errors() {
        use mlua::FromLua;
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("a.txt");
        std::fs::write(&target, "stale\n").unwrap();

        let lua = Lua::new();
        let spec: Value = lua.load("return { level = 'workspace-write' }").eval().unwrap();
        let policy = crate::ossandbox::Policy::from_lua(&lua, &spec, dir.path()).unwrap().unwrap();
        let active =
            crate::exec_ctx::Active { ctx: lua.create_table().unwrap(), policy, cwd: dir.path().to_path_buf() };
        let patch = "*** Begin Patch\n*** Update File: a.txt\n@@\n-hello\n+world\n*** End Patch\n";

        let mv = apply_patch_exec(lua.clone(), patch.to_string(), None, dir.path().to_path_buf(), Ok(Some(active)))
            .await
            .unwrap();
        let mut it = mv.into_iter();
        assert!(it.next().unwrap().is_nil());
        let err_s = String::from_lua(it.next().unwrap(), &lua).unwrap();
        assert!(err_s.contains("expected lines") || err_s.contains("Failed"), "{err_s}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "stale\n");
    }

    #[tokio::test]
    async fn replace_preserves_machine_error_codes_for_all_variants() {
        let lua = Lua::new();
        let mare = lua.create_table().unwrap();
        crate::text::install(&lua, &mare, std::env::temp_dir()).unwrap();
        lua.globals().set("mare", mare).unwrap();
        let codes: Vec<Option<String>> = lua
            .load(
                r#"
                local function err_code(s, old, new, all)
                    local v, msg, code = mare.text.replace(s, old, new, all)
                    assert(v == nil and type(msg) == "string", "expected failure")
                    return code
                end
                return {
                    err_code("abc", "", "x"),
                    err_code("abc", "zzz", "x"),
                    err_code("a \nb", "a\nb\n", "X\n"),
                    err_code("x\nx\n", "x", "y"),
                    err_code("abc", "abc", "abc"),
                }
                "#,
            )
            .eval_async()
            .await
            .unwrap();
        assert_eq!(
            codes.iter().map(|c| c.as_deref()).collect::<Vec<_>>(),
            vec![Some("empty_old"), Some("not_found"), Some("whitespace_only"), Some("ambiguous"), Some("no_change")]
        );
    }
}
