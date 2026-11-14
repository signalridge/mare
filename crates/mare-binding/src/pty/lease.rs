//! PTYs retain their launch authority. Policy changes are fenced while an owned tree lives.
use mare_shared::lua::rt_err;
use mlua::Lua;
use std::sync::{Arc, Mutex, Weak};

type ProcessIdentity = Mutex<Option<u32>>;

#[derive(Default, Clone)]
struct Leases(Arc<Mutex<Vec<Weak<ProcessIdentity>>>>);

pub(super) struct Lease {
    pid: Arc<ProcessIdentity>,
    generation: u64,
    policy: String,
}

fn policy(lua: &Lua) -> mlua::Result<String> {
    if mare_shared::exec_ctx::current(lua).is_some() {
        Ok(format!("{:?}", crate::exec_ctx::active(lua)?.map(|a| a.policy)))
    } else {
        Ok(format!("{:?}", crate::ossandbox::enforce_ceiling(lua, crate::ossandbox::current(lua))))
    }
}

impl Lease {
    pub(super) fn unmanaged() -> Self {
        Self { pid: Arc::new(Mutex::new(None)), generation: 0, policy: String::new() }
    }
    pub(super) fn prepare(lua: &Lua) -> mlua::Result<Self> {
        let policy = policy(lua)?;
        let session = format!("{:?}", crate::ossandbox::enforce_ceiling(lua, crate::ossandbox::current(lua)));
        // Per-call elevations are not transferable to a persistent input transport.
        if policy != session {
            return Err(rt_err("PTY_POLICY: per-call elevated terminals are not persistent authority"));
        }
        Ok(Self { pid: Arc::new(Mutex::new(None)), generation: crate::ossandbox::generation(lua), policy })
    }
    pub(super) fn publish(&mut self, pid: Option<u32>) {
        *self.pid.lock().unwrap() = pid;
    }
    pub(super) fn check(&self, lua: &Lua) -> mlua::Result<()> {
        if self.generation != crate::ossandbox::generation(lua) || self.policy != policy(lua)? {
            return Err(rt_err("PTY_POLICY_CHANGED: close this terminal and create a new one"));
        }
        Ok(())
    }
    pub(super) fn register(&self, lua: &Lua) {
        let registry = lua.app_data_ref::<Leases>().map(|l| l.clone()).unwrap_or_else(|| {
            let l = Leases::default();
            lua.set_app_data(l.clone());
            l
        });
        let mut entries = registry.0.lock().unwrap();
        entries.retain(|e| e.strong_count() > 0);
        entries.push(Arc::downgrade(&self.pid));
    }
}

pub(crate) fn fence(lua: &Lua) -> mlua::Result<()> {
    if let Some(registry) = lua.app_data_ref::<Leases>() {
        let mut entries = registry.0.lock().unwrap();
        entries.retain(|e| e.strong_count() > 0);
        if entries.iter().filter_map(Weak::upgrade).any(|p| crate::platform::tree_alive(*p.lock().unwrap())) {
            return Err(rt_err("PTY_POLICY_BUSY: close persistent terminals before changing sandbox policy"));
        }
    }
    Ok(())
}
