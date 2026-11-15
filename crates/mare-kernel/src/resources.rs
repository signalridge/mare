//! What a ctx holds: disposers, tasks, liveness and the per-plugin resource count.

use mlua::{Function, Table};
use tokio::task::AbortHandle;

use crate::Kernel;

impl Kernel {
    pub(crate) fn ctx_live(&self, ctx: u64) -> mlua::Result<()> {
        match self.st().ctxs.get(&ctx) {
            Some(c) if !c.disposed => Ok(()),
            _ => Err(mlua::Error::runtime("ctx is disposed")),
        }
    }

    pub fn add_disposer(&self, ctx: u64, f: Function) -> mlua::Result<()> {
        match self.st().ctxs.get_mut(&ctx) {
            Some(c) if !c.disposed => {
                c.disposers.push(f);
                Ok(())
            }
            _ => Err(mlua::Error::runtime("ctx is disposed")),
        }
    }

    pub fn add_task(&self, ctx: u64, h: AbortHandle) -> mlua::Result<()> {
        let mut st = self.st();
        match st.ctxs.get_mut(&ctx) {
            Some(c) if !c.disposed => {
                c.tasks.retain(|t| !t.is_finished());
                c.tasks.push(h);
                Ok(())
            }
            _ => {
                h.abort();
                Err(mlua::Error::runtime("ctx is disposed"))
            }
        }
    }

    pub fn ctx_plugin(&self, ctx: u64) -> Option<String> {
        self.st().ctxs.get(&ctx).map(|c| c.plugin.clone())
    }

    pub fn ctx_is_builtin(&self, ctx: u64) -> bool {
        self.st().ctxs.get(&ctx).is_some_and(|c| c.rank.0 == 0)
    }

    pub(crate) fn ctx_config(&self, ctx: u64) -> Option<Table> {
        self.st().ctxs.get(&ctx).and_then(|c| c.config.clone())
    }

    /// Count of resources held by a ctx (listeners, services, disposers, live tasks) — for tests.
    pub fn resource_count(&self, plugin: &str) -> usize {
        let st = self.st();
        let Some(&id) = st.active.get(plugin) else {
            return 0;
        };
        let l: usize = st.listeners.values().map(|v| v.iter().filter(|x| x.ctx == id).count()).sum();
        let s: usize = st.services.values().map(|v| v.iter().filter(|x| x.ctx == id).count()).sum();
        let c = st.ctxs.get(&id).map(|c| c.disposers.len() + c.tasks.iter().filter(|t| !t.is_finished()).count());
        l + s + c.unwrap_or(0)
    }

    pub fn total_listeners(&self) -> usize {
        self.st().listeners.values().map(|v| v.len()).sum()
    }
}
