//! The Lua spawn options of `mare.proc` and `mare.job` and building their command through the
//! process core ([`super::core`]).

use mlua::{Lua, Table, Value};
use tokio::process::Command;

use super::super::ossandbox::Prepared;
use super::core::build_with_prepared;

pub(crate) struct SpawnOpts {
    pub(crate) cmd: String,
    pub(crate) args: Vec<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) env: Vec<(String, String)>,
    pub(crate) clear_env: bool,
    /// scrub adjustments: names kept / dropped beyond the default rule
    pub(crate) env_policy: super::super::subenv::EnvPolicy,
    pub(crate) stdin: bool,
    pub(crate) sandbox: Value,
    /// set by [`build`]: the sandbox policy + network proxy; the caller keeps it alive for as
    /// long as the process runs (`o.prepared.take()`)
    pub(crate) prepared: std::cell::RefCell<Option<Prepared>>,
}

pub(crate) fn parse_opts(t: &Table) -> mlua::Result<SpawnOpts> {
    let cmd: String = t.get("cmd")?;
    let args: Vec<String> = t.get::<Option<Vec<String>>>("args")?.unwrap_or_default();
    let cwd: Option<String> = t.get("cwd")?;
    let mut env = vec![];
    if let Some(e) = t.get::<Option<Table>>("env")? {
        for p in e.pairs::<String, String>() {
            env.push(p?);
        }
    }
    Ok(SpawnOpts {
        cmd,
        args,
        cwd,
        env,
        clear_env: t.get::<Option<bool>>("clear_env")?.unwrap_or(false),
        env_policy: super::super::subenv::policy_from(t)?,
        stdin: t.get::<Option<bool>>("stdin")?.unwrap_or(false),
        // inside a tool call the core forces the context policy
        sandbox: crate::exec_ctx::spawn_sandbox(t, t.get("sandbox")?)?,
        prepared: Default::default(),
    })
}

pub(crate) fn build(lua: &Lua, o: &SpawnOpts, default_cwd: &str) -> mlua::Result<Command> {
    let cwd = o.cwd.clone().unwrap_or_else(|| default_cwd.to_string());
    let prepared = Prepared::new(lua, &o.sandbox, std::path::Path::new(&cwd))?;
    let c = build_with_prepared(&o.cmd, &o.args, &cwd, &o.env, o.clear_env, &o.env_policy, o.stdin, prepared.as_ref())?;
    *o.prepared.borrow_mut() = prepared;
    Ok(c)
}
