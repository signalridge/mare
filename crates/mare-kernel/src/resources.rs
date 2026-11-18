//! What the kernel keeps per owner / kernel-held ctx: liveness, attribution, config, and the
//! per-plugin resource count (tests).

use mlua::{Function, Table};

use crate::Kernel;

impl Kernel {
    pub(crate) fn ctx_live(&self, ctx: u64) -> mlua::Result<()> {
        match self.st().ctxs.get(&ctx) {
            Some(c) if !c.disposed => Ok(()),
            _ => Err(mlua::Error::runtime("ctx is disposed")),
        }
    }

    /// A cleanup the kernel-held ctx `ctx` runs when it is disposed (RPC connections, root).
    pub fn add_disposer(&self, ctx: u64, f: Function) -> mlua::Result<()> {
        match self.st().ctxs.get_mut(&ctx) {
            Some(c) if !c.disposed => {
                c.disposers.push(f);
                Ok(())
            }
            _ => Err(mlua::Error::runtime("ctx is disposed")),
        }
    }

    pub fn ctx_plugin(&self, ctx: u64) -> Option<String> {
        self.st().ctxs.get(&ctx).map(|c| c.plugin.clone())
    }

    pub(crate) fn ctx_config(&self, ctx: u64) -> Option<Table> {
        self.st().ctxs.get(&ctx).and_then(|c| c.config.clone())
    }

    pub fn total_listeners(&self) -> usize {
        self.st().bus_registrations.len()
    }
}
