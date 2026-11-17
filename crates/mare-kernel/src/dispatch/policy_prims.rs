//! `prims.policy` (batch-10 §2.4.3; cke-interface.md "policy as a service"): the fail-closed fold
//! over the voters the `policy` host plugin keeps (mare_kernel/plugins/policy.lua).
//!
//!   prims.policy.decide(point, voters, options, ...) -> decision table
//!   prims.policy.rewrite(point, rewriters, call) -> true, arguments | false, reason
//!   prims.policy.changed()      a voter or rewriter came or went: the policy epoch moves
//!   prims.policy.points / prims.policy.rewrite_points   the service's points (dispatch/policy.rs)
//!
//! `voters` / `rewriters` = `{ {fn = f, owner = name, timeout_ms = n?}, ... }` in the order to run;
//! `options` = `{ require_explicit_approval = bool }` (or nil).

use mlua::{Lua, MultiValue, Table, Value};

use super::policy::{PolicyOptions, Voter};
use crate::{Kernel, KernelInner};

fn voters(list: Table) -> mlua::Result<Vec<Voter>> {
    let mut out = vec![];
    for entry in list.sequence_values::<Table>() {
        let entry = entry?;
        let timeout = entry
            .get::<Option<f64>>("timeout_ms")?
            .filter(|ms| *ms > 0.0)
            .map(|ms| std::time::Duration::from_millis(ms as u64));
        out.push(Voter {
            f: entry.get("fn")?,
            owner: entry.get::<Option<String>>("owner")?.unwrap_or_default(),
            timeout,
        });
    }
    Ok(out)
}

pub(crate) fn policy_prim(lua: &Lua, kernel: std::sync::Weak<KernelInner>) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("points", lua.create_sequence_from(super::policy::POLICY_POINTS.iter().copied())?)?;
    t.set("rewrite_points", lua.create_sequence_from(super::policy::REWRITE_POINTS.iter().copied())?)?;
    let k = kernel.clone();
    t.set(
        "changed",
        lua.create_function(move |_, ()| {
            if let Some(kernel) = Kernel::from_weak(&k) {
                kernel.bump_policy_epoch();
            }
            Ok(())
        })?,
    )?;
    let k = kernel.clone();
    t.set(
        "decide",
        lua.create_async_function(
            move |_, (point, list, options, args): (String, Table, Option<Table>, MultiValue)| {
                let k = k.clone();
                async move {
                    let kernel = Kernel::from_weak(&k).ok_or_else(|| mlua::Error::runtime("kernel is gone"))?;
                    let options = PolicyOptions {
                        require_explicit_approval: options
                            .map(|o| o.get::<Option<bool>>("require_explicit_approval"))
                            .transpose()?
                            .flatten()
                            .unwrap_or(false),
                    };
                    kernel.decide_over(&point, voters(list)?, args, options).await
                }
            },
        )?,
    )?;
    t.set(
        "rewrite",
        lua.create_async_function(move |_, (point, list, call): (String, Table, Table)| {
            let k = kernel.clone();
            async move {
                let kernel = Kernel::from_weak(&k).ok_or_else(|| mlua::Error::runtime("kernel is gone"))?;
                Ok(match kernel.rewrite_over(&point, voters(list)?, call).await? {
                    Ok(args) => (true, args),
                    Err(reason) => (false, Value::String(kernel.lua().create_string(reason)?)),
                })
            }
        })?,
    )?;
    Ok(t)
}
