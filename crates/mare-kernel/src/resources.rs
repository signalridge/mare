//! What the kernel keeps per owner record: its disposers and its plugin's name.

use mlua::Function;

use crate::Kernel;

impl Kernel {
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
}
