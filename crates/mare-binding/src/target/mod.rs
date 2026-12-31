//! `mare.target`: generic execution target handles (`localhost` and remote executors).
//!
//! A remote target is a caller-owned handle on the process-wide `mare_exec::client` registry:
//! callers must release it with `:close()` (e.g. from a `ctx:effect` cleanup), otherwise it
//! stays open across plugin reloads. Closing one handle never affects other VMs holding the
//! same `(id, generation)` entry.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mare_exec::client::{Connection, ExecError, Handle, Launch, SandboxMode, StatusKind, connect};
use mare_exec::protocol::{PathClass, TargetInfo};
use mlua::{Function, Lua, MultiValue, RegistryKey, Table, UserData, UserDataFields, UserDataRegistry, Value};
use tokio_util::sync::CancellationToken;

use mare_shared::lua::{reg, rt_err};

use crate::exec_server::local_target_info;
use crate::subenv::{EnvPolicy, scrubbed_parent_env};

mod fs;
mod proc;
mod resolve;

const MAX_ID_LEN: usize = 64;

fn valid_remote_id(id: &str) -> bool {
    if id.is_empty() || id == "local" || id.len() > MAX_ID_LEN {
        return false;
    }
    let mut bytes = id.bytes();
    let Some(first) = bytes.next() else { return false };
    (first.is_ascii_lowercase() || first.is_ascii_digit())
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Exec-policy check for remote `Target.fs`/`Target.proc` calls.
/// Until remote sandboxing lands, any active sandbox policy refuses remote operations with
/// `SANDBOX_UNAVAILABLE`.
pub(super) fn check_remote_exec_policy(lua: &Lua, id: &str) -> mlua::Result<()> {
    if let Some(a) = crate::exec_ctx::active(lua)? {
        // An approved unconfined call (e.g. a remote target tool under auto/read-only before P3
        // remote sandboxing) intentionally runs without local sandbox confinement even when the
        // session preset keeps `deny_read` entries on `active`.
        if a.ctx.get::<Option<bool>>("unconfined")?.unwrap_or(false) {
            return Ok(());
        }
        return Err(rt_err(format!(
            "SANDBOX_UNAVAILABLE: remote environment {id} cannot be confined under {} mode",
            a.policy.level.as_str()
        )));
    }
    Ok(())
}

pub(super) fn exec_error_tuple(lua: &Lua, error: &ExecError) -> mlua::Result<MultiValue> {
    let tag = error.kind().or_else(|| error.code());
    let mut out = vec![Value::Nil, Value::String(lua.create_string(error.to_string())?)];
    if let Some(tag) = tag {
        out.push(Value::String(lua.create_string(tag)?));
    }
    Ok(MultiValue::from_vec(out))
}

pub(super) fn opt<T: mlua::FromLua>(opts: Option<&Table>, key: &str) -> mlua::Result<Option<T>> {
    Ok(opts.map(|o| o.get::<Option<T>>(key)).transpose()?.flatten())
}

pub(super) fn opt_bool(opts: Option<&Table>, key: &str) -> mlua::Result<bool> {
    Ok(opt::<bool>(opts, key)?.unwrap_or(false))
}

pub(super) fn opt_usize(opts: Option<&Table>, key: &str) -> mlua::Result<Option<usize>> {
    match opt::<i64>(opts, key)? {
        Some(n) if n < 0 => Err(rt_err(format!("{key} must be a non-negative integer"))),
        Some(n) => usize::try_from(n).map(Some).map_err(|_| rt_err(format!("{key} is too large"))),
        None => Ok(None),
    }
}

fn target_info_to_lua(lua: &Lua, info: &TargetInfo) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("os", info.os.as_str())?;
    t.set("arch", info.arch.as_str())?;
    t.set("home", info.home.as_str())?;
    t.set("tmp_dir", info.tmp_dir.as_str())?;
    t.set(
        "path_class",
        match info.path_class {
            PathClass::Posix => "posix",
            PathClass::Windows => "windows",
        },
    )?;
    if let Some(shell) = &info.shell {
        let s = lua.create_table()?;
        s.set("path", shell.path.as_str())?;
        s.set("kind", shell.kind.as_str())?;
        t.set("shell", s)?;
    }
    t.set("executor_version", info.executor_version.as_str())?;
    t.set("protocol", info.protocol)?;
    t.set("methods", info.methods.clone())?;
    t.set("sandbox", mare_shared::lua::json_to_lua(lua, &info.sandbox)?)?;
    Ok(t)
}

fn status_name(kind: StatusKind) -> &'static str {
    match kind {
        StatusKind::Idle => "idle",
        StatusKind::Connecting => "connecting",
        StatusKind::Ready => "ready",
        StatusKind::Lost => "lost",
        StatusKind::Closed => "closed",
    }
}

pub(crate) struct RemoteTarget {
    pub(super) handle: Handle,
    cwd: String,
    initial_class: PathClass,
    last_info: Mutex<Option<TargetInfo>>,
    watchers: Mutex<Vec<CancellationToken>>,
}

impl RemoteTarget {
    pub(super) fn remember_info(&self, info: &TargetInfo) {
        *self.last_info.lock().unwrap_or_else(|e| e.into_inner()) = Some(info.clone());
    }

    pub(super) async fn open_and_remember(&self) -> Result<Connection, ExecError> {
        let conn = self.handle.open().await?;
        self.remember_info(conn.info());
        Ok(conn)
    }

    fn effective_info(&self) -> Option<TargetInfo> {
        if let Some(info) = self.handle.info() {
            self.remember_info(&info);
            return Some(info);
        }
        self.last_info.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(super) fn resolve_path_with(&self, info: &TargetInfo, path: &str, base: Option<&str>) -> String {
        resolve::resolve_lexical(info.path_class, path, base.unwrap_or(&self.cwd), Some(info.home.as_str()))
    }

    pub(super) fn resolve_path(&self, path: &str, base: Option<&str>) -> String {
        let info = self.effective_info();
        let class = info.as_ref().map_or(self.initial_class, |i| i.path_class);
        let home = info.as_ref().map(|i| i.home.as_str());
        resolve::resolve_lexical(class, path, base.unwrap_or(&self.cwd), home)
    }

    fn add_watcher(&self, token: CancellationToken) {
        self.watchers.lock().unwrap_or_else(|e| e.into_inner()).push(token);
    }

    fn close(&self) {
        let watchers = std::mem::take(&mut *self.watchers.lock().unwrap_or_else(|e| e.into_inner()));
        for token in watchers {
            token.cancel();
        }
        self.handle.close();
    }
}

enum TargetKind {
    Local { info: Box<TargetInfo> },
    Remote(Arc<RemoteTarget>),
}

pub struct Target {
    kind: TargetKind,
    fs_key: Option<RegistryKey>,
    proc_key: Option<RegistryKey>,
}

impl Target {
    pub(crate) fn remote_target(&self) -> Option<Arc<RemoteTarget>> {
        match &self.kind {
            TargetKind::Remote(r) => Some(Arc::clone(r)),
            TargetKind::Local { .. } => None,
        }
    }

    fn new_local(lua: &Lua) -> mlua::Result<Self> {
        let mare: Table = lua.globals().get("mare")?;
        let fs_tbl: Table = mare.get("fs")?;
        let proc_tbl: Table = mare.get("proc")?;
        Ok(Self {
            kind: TargetKind::Local { info: Box::new(local_target_info()) },
            fs_key: Some(lua.create_registry_value(fs_tbl)?),
            proc_key: Some(lua.create_registry_value(proc_tbl)?),
        })
    }

    fn new_remote(lua: &Lua, id: &str, launch: Launch) -> mlua::Result<Self> {
        let cwd = launch.cwd.clone();
        let initial_class = resolve::guess_path_class(&cwd);
        let handle = connect(id, launch);
        let remote = Arc::new(RemoteTarget {
            handle,
            cwd,
            initial_class,
            last_info: Mutex::new(None),
            watchers: Mutex::new(Vec::new()),
        });
        let fs_tbl = fs::build_remote_fs(lua, &remote)?;
        let proc_tbl = proc::build_remote_proc(lua, &remote)?;
        Ok(Self {
            kind: TargetKind::Remote(remote),
            fs_key: Some(lua.create_registry_value(fs_tbl)?),
            proc_key: Some(lua.create_registry_value(proc_tbl)?),
        })
    }
}

impl UserData for Target {
    fn register(m: &mut UserDataRegistry<Self>) {
        m.add_field_method_get("fs", |lua, this| match &this.fs_key {
            Some(key) => lua.registry_value::<Value>(key),
            None => Ok(Value::Nil),
        });
        m.add_field_method_get("proc", |lua, this| match &this.proc_key {
            Some(key) => lua.registry_value::<Value>(key),
            None => Ok(Value::Nil),
        });
        reg::sync_method(m, "mare.Target", "id", |_, this, ()| match &this.kind {
            TargetKind::Local { .. } => Ok("local".to_owned()),
            TargetKind::Remote(r) => Ok(r.handle.id().to_owned()),
        });
        reg::sync_method(m, "mare.Target", "is_local", |_, this, ()| {
            Ok(matches!(&this.kind, TargetKind::Local { .. }))
        });
        reg::sync_method(m, "mare.Target", "generation", |_, this, ()| match &this.kind {
            TargetKind::Local { .. } => Ok("local".to_owned()),
            TargetKind::Remote(r) => Ok(r.handle.generation().to_owned()),
        });
        reg::sync_method(m, "mare.Target", "epoch", |_, this, ()| match &this.kind {
            TargetKind::Local { .. } => Ok(0u64),
            TargetKind::Remote(r) => Ok(r.handle.epoch()),
        });
        reg::async_method(m, "mare.Target", "open", |lua, this, opts: Option<Table>| {
            let local_info = match &this.kind {
                TargetKind::Local { info } => Some((**info).clone()),
                TargetKind::Remote(_) => None,
            };
            let remote = match &this.kind {
                TargetKind::Remote(r) => Some(Arc::clone(r)),
                TargetKind::Local { .. } => None,
            };
            async move {
                if let Some(info) = local_info {
                    return Ok(MultiValue::from_vec(vec![Value::Table(target_info_to_lua(&lua, &info)?)]));
                }
                let r = remote.expect("remote present");
                crate::exec_ctx::refuse_deny_read(&lua, "mare.Target:open")?;
                let cancel = crate::task::opt_token(&opts);
                let opened = tokio::select! {
                    biased;
                    _ = mare_shared::cancel::cancel_or_pending(cancel.as_ref()) => {
                        return Ok(MultiValue::from_vec(vec![
                            Value::Nil,
                            Value::String(lua.create_string("open cancelled")?),
                            Value::String(lua.create_string("CANCELLED")?),
                        ]));
                    }
                    res = r.open_and_remember() => res,
                };
                match opened {
                    Ok(conn) => Ok(MultiValue::from_vec(vec![Value::Table(target_info_to_lua(&lua, conn.info())?)])),
                    Err(e) => exec_error_tuple(&lua, &e),
                }
            }
        });
        reg::sync_method(m, "mare.Target", "info", |lua, this, ()| match &this.kind {
            TargetKind::Local { info } => Ok(Some(target_info_to_lua(lua, info)?)),
            TargetKind::Remote(r) => r.handle.info().map(|i| target_info_to_lua(lua, &i)).transpose(),
        });
        reg::sync_method(m, "mare.Target", "status", |lua, this, ()| match &this.kind {
            TargetKind::Local { .. } => Ok(MultiValue::from_vec(vec![Value::String(lua.create_string("ready")?)])),
            TargetKind::Remote(r) => {
                let st = r.handle.status();
                let mut out = vec![Value::String(lua.create_string(status_name(st.kind))?)];
                if let Some(err) = st.error {
                    out.push(Value::String(lua.create_string(err.to_string())?));
                }
                Ok(MultiValue::from_vec(out))
            }
        });
        reg::sync_method(m, "mare.Target", "on_status", |lua, this, cb: Function| match &this.kind {
            TargetKind::Local { .. } => reg::internal_sync_fn(lua, |_, ()| Ok(())),
            TargetKind::Remote(r) => {
                let mut rx = r.handle.watch_status();
                let _ = rx.borrow_and_update();
                let token = CancellationToken::new();
                r.add_watcher(token.clone());
                let lua_cb = lua.clone();
                let task_token = token.clone();
                let task = tokio::task::spawn_local(async move {
                    loop {
                        tokio::select! {
                            biased;
                            _ = task_token.cancelled() => break,
                            changed = rx.changed() => {
                                if changed.is_err() {
                                    break;
                                }
                                let st = rx.borrow_and_update().clone();
                                let err_val = match st.error {
                                    Some(e) => match lua_cb.create_string(e.to_string()) {
                                        Ok(s) => Value::String(s),
                                        Err(_) => Value::Nil,
                                    },
                                    None => Value::Nil,
                                };
                                if let Err(err) = cb.call_async::<()>((status_name(st.kind), err_val)).await {
                                    tracing::warn!("target.on_status callback error: {err}");
                                    break;
                                }
                                if st.kind == StatusKind::Closed {
                                    break;
                                }
                            }
                        }
                    }
                });
                let task = Arc::new(Mutex::new(Some(task)));
                reg::internal_sync_fn(lua, move |_, ()| {
                    token.cancel();
                    if let Some(handle) = task.lock().unwrap_or_else(|e| e.into_inner()).take() {
                        handle.abort();
                    }
                    Ok(())
                })
            }
        });
        reg::sync_method(m, "mare.Target", "close", |_, this, ()| {
            if let TargetKind::Remote(r) = &this.kind {
                r.close();
            }
            Ok(())
        });
    }
}

fn parse_launch(tbl: &Table) -> mlua::Result<Launch> {
    let argv: Vec<String> = tbl.get("argv")?;
    if argv.is_empty() || argv[0].is_empty() {
        return Err(rt_err("mare.target.connect: launch.argv must be a non-empty string array"));
    }
    let cwd: String = tbl.get("cwd")?;
    if cwd.is_empty() || cwd.contains('\0') {
        return Err(rt_err("mare.target.connect: launch.cwd must be a non-empty path"));
    }
    let sandbox = match tbl.get::<Option<String>>("sandbox")?.as_deref() {
        None | Some("inherit") => SandboxMode::Inherit,
        Some("none") => SandboxMode::None,
        Some(other) => {
            return Err(rt_err(format!(
                "mare.target.connect: invalid launch.sandbox {other:?} (expected \"inherit\" or \"none\")"
            )));
        }
    };
    let mut env = BTreeMap::new();
    if let Some(e) = tbl.get::<Option<Table>>("env")? {
        for pair in e.pairs::<String, String>() {
            let (k, v) = pair?;
            env.insert(k, v);
        }
    }
    let connect_timeout = match tbl.get::<Option<f64>>("connect_timeout_ms")? {
        None => Launch::DEFAULT_CONNECT_TIMEOUT,
        Some(ms) if ms.is_finite() && ms > 0.0 => Duration::from_millis(ms as u64),
        Some(_) => return Err(rt_err("mare.target.connect: launch.connect_timeout_ms must be a positive number")),
    };
    let base_env = scrubbed_parent_env(&EnvPolicy::default());
    Ok(Launch { argv, cwd, sandbox, env, base_env, connect_timeout })
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let t = lua.create_table()?;
    reg::set_sync_fn(lua, &t, "mare.target", "localhost", |lua, ()| Target::new_local(lua))?;
    reg::set_sync_fn(lua, &t, "mare.target", "connect", |lua, (id, launch): (String, Table)| {
        if !valid_remote_id(&id) {
            return Err(rt_err(format!(
                "mare.target.connect: invalid environment id {id:?} (must match [a-z0-9][a-z0-9-]{{0,63}} and not be \"local\")"
            )));
        }
        let launch = parse_launch(&launch)?;
        Target::new_remote(lua, &id, launch)
    })?;
    mare.set("target", t)?;
    Ok(())
}

/// Trigger the real `Target.fs` / `Target.proc` registrations without launching an executor so
/// parity tests inspect the exact runtime manifest produced by `mare.target.connect`.
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn register_public_remote_api(lua: &Lua) -> mlua::Result<()> {
    let launch = Launch {
        argv: vec!["false".into()],
        cwd: "/".into(),
        sandbox: SandboxMode::Inherit,
        env: BTreeMap::new(),
        base_env: Vec::new(),
        connect_timeout: Launch::DEFAULT_CONNECT_TIMEOUT,
    };
    let remote = Arc::new(RemoteTarget {
        handle: connect("parity-probe", launch),
        cwd: "/".into(),
        initial_class: PathClass::Posix,
        last_info: Mutex::new(None),
        watchers: Mutex::new(Vec::new()),
    });
    let _ = fs::build_remote_fs(lua, &remote)?;
    let _ = proc::build_remote_proc(lua, &remote)?;
    remote.close();
    Ok(())
}

#[cfg(test)]
mod tests;
