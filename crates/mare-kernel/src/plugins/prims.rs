//! Kernel primitives for the boot fragment and the host plugins (batch-10 CK-2,
//! handoff/ck2-interface.md §7): plugin owners (attribution only, no lifecycle), the event
//! primitives used until CK-E, definitions and their module dirs, the reload gate. They are
//! fields of `prims`, which boot.lua gets as its argument and passes to host plugins as config;
//! never a global or a requirable module.

use mlua::{Function, Lua, MultiValue, Table, Value};

use crate::{CtxState, Kernel};

tokio::task_local! {
    /// The plugin owner the running work is attributed to (`prims.owner.enter`, a captured cordis
    /// scope). `None` inside [`in_owner`]`(None, ..)`: explicitly the host's work again, even
    /// inside a plugin's task (same shape as `mare_shared::authority::act_for`).
    static OWNER: Option<u64>;
}

/// The owner the running task acts for (`prims.owner.enter`, or a captured cordis scope), if
/// any; `None` is the host itself (Rust, root).
pub(crate) fn current_owner() -> Option<u64> {
    OWNER.try_with(|id| *id).ok().flatten()
}

/// Run `fut` as exactly `owner`'s work: a plugin's (`Some`) or the host's (`None`). `None` sheds
/// a surrounding owner, so a callback the host registered that runs synchronously
/// (`scope.run`) inside a plugin's task is not attributed to that plugin. A cordis host scope
/// captures `current_owner()` with the grant and runs its callbacks through this, so the emitter
/// identity of an event is the scope's owner and cannot be passed in as an argument (fidelity
/// review A2).
pub(crate) async fn in_owner<F: std::future::Future>(owner: Option<u64>, fut: F) -> F::Output {
    OWNER.scope(owner, fut).await
}

pub(crate) fn parse_policy_options(opts: Option<&Table>) -> mlua::Result<crate::PolicyOptions> {
    let mut out = crate::PolicyOptions::default();
    let Some(t) = opts else { return Ok(out) };
    if t.metatable().is_some() {
        return Err(mlua::Error::runtime("policy_with options table cannot have a metatable"));
    }
    for pair in t.pairs::<Value, Value>() {
        let (k, v) = pair?;
        let Value::String(key) = k else {
            return Err(mlua::Error::runtime("policy_with options keys must be strings"));
        };
        match key.to_str()?.as_ref() {
            "require_explicit_approval" => {
                let Value::Boolean(b) = v else {
                    return Err(mlua::Error::runtime(
                        "policy_with option `require_explicit_approval` must be a boolean",
                    ));
                };
                out.require_explicit_approval = b;
            }
            other => {
                return Err(mlua::Error::runtime(format!("unknown policy_with option `{other}`")));
            }
        }
    }
    Ok(out)
}

/// Default answer time for a policy / rewrite listener that didn't set `timeout_ms` (SPEC §3.2:
/// a listener that never answers must still end in `deny`); `policy_timeout_ms` overrides it.
pub const DEFAULT_POLICY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

impl Kernel {
    /// A voter's timeout when it names none: `policy_timeout_ms`, else [`DEFAULT_POLICY_TIMEOUT`].
    pub(crate) fn policy_timeout(&self) -> std::time::Duration {
        self.config()
            .get("policy_timeout_ms")
            .and_then(|v| v.as_u64())
            .map(std::time::Duration::from_millis)
            .unwrap_or(DEFAULT_POLICY_TIMEOUT)
    }
}

pub(crate) fn subscribe(
    lua: &Lua,
    owner: (&Kernel, u64),
    event: &str,
    func: Function,
    opts: Option<&Table>,
    once: bool,
    local_only: bool,
) -> mlua::Result<Function> {
    let (k, ctx) = owner;
    let flag = |name: &str| opts.and_then(|o| o.get::<Option<bool>>(name).ok().flatten()).unwrap_or(false);
    let prio = opts.and_then(|o| o.get::<Option<i64>>("priority").ok().flatten()).unwrap_or(0);
    let timeout = match opts.map(|o| o.get::<Value>("timeout_ms")).transpose()? {
        None | Some(Value::Nil) => Some(k.policy_timeout()),
        Some(Value::Boolean(false)) => None,
        Some(Value::Integer(n)) if n <= 0 => None,
        Some(Value::Number(n)) if n <= 0.0 => None,
        Some(Value::Integer(n)) => Some(std::time::Duration::from_millis(n as u64)),
        Some(Value::Number(n)) => Some(std::time::Duration::from_millis(n as u64)),
        Some(other) => {
            return Err(mlua::Error::runtime(format!(
                "timeout_ms must be a number of milliseconds or false, got {}",
                other.type_name()
            )));
        }
    };
    let id = k.listen(
        ctx,
        event,
        func,
        crate::ListenOptions {
            priority: if flag("prepend") { i64::MAX } else { prio },
            first: false,
            once: once || flag("once"),
            local: local_only,
            slot: opts.and_then(|o| o.get::<Option<String>>("slot").ok().flatten()),
            timeout,
        },
    )?;
    let w = k.weak();
    lua.create_function(move |_, ()| {
        if let Some(k) = Kernel::from_weak(&w) {
            k.off(id);
        }
        Ok(())
    })
}
fn origin_rank(origin: &str) -> mlua::Result<u8> {
    Ok(match origin {
        "builtin" => crate::Origin::Builtin as u8,
        "package" => crate::Origin::Package as u8,
        "user" => crate::Origin::User as u8,
        "project" => crate::Origin::Project as u8,
        "root" => u8::MAX,
        other => return Err(mlua::Error::runtime(format!("unknown plugin origin `{other}`"))),
    })
}

impl Kernel {
    /// `prims.owner.open(name, origin)`: a record that attributes listeners, problems, timing
    /// and RPC registration ids to plugin `name`. It has no lifecycle: the fiber that opened it
    /// closes it.
    pub(crate) fn owner_open(&self, name: &str, origin: &str) -> mlua::Result<u64> {
        let rank = origin_rank(origin)?;
        let config = match self.def(name) {
            Some(d) => Some(self.plugin_config(&d)?),
            None => None,
        };
        let mut st = self.st();
        let id = st.next_id;
        st.next_id += 1;
        let index = st.defs.iter().position(|x| x.name == name).unwrap_or(usize::MAX);
        st.ctxs.insert(
            id,
            CtxState {
                plugin: name.to_owned(),
                rank: (rank, index),
                disposers: vec![],
                tasks: vec![],
                disposed: false,
                cancel: tokio_util::sync::CancellationToken::new(),
                config,
                registrations: Default::default(),
            },
        );
        Ok(id)
    }

    /// `prims.owner.close(id)`: drop the record and whatever is still attributed to it in the
    /// kernel's tables (listeners, local-event declarations). Idempotent.
    pub(crate) fn owner_close(&self, id: u64) {
        {
            let mut st = self.st();
            let Some(c) = st.ctxs.remove(&id) else { return };
            c.cancel.cancel();
            st.event_metadata.retain(|_, metadata| {
                metadata.local_owners.remove(&id);
                !metadata.local_owners.is_empty() || metadata.policy != crate::PolicyMetadata::default()
            });
        }
        self.off_owner(id);
    }

    fn owner_live(&self, id: u64) -> mlua::Result<()> {
        if self.st().ctxs.contains_key(&id) {
            Ok(())
        } else {
            Err(mlua::Error::runtime(format!("plugin owner {id} is closed")))
        }
    }
}

fn owner_table(lua: &Lua, weak: &std::sync::Weak<crate::KernelInner>) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    let w = weak.clone();
    t.set(
        "open",
        lua.create_function(move |_, (name, origin): (String, String)| kernel(&w)?.owner_open(&name, &origin))?,
    )?;
    let w = weak.clone();
    t.set(
        "close",
        lua.create_function(move |_, id: u64| {
            kernel(&w)?.owner_close(id);
            Ok(())
        })?,
    )?;
    let w = weak.clone();
    t.set(
        "problem",
        lua.create_function(move |_, (id, message, phase): (u64, String, Option<String>)| {
            let k = kernel(&w)?;
            let plugin = k.ctx_plugin(id).unwrap_or_else(|| format!("<owner {id}>"));
            let msg = match phase {
                Some(phase) => format!("plugin {plugin} {phase} failed: {message}"),
                None => format!("plugin {plugin}: {message}"),
            };
            tracing::warn!("{msg}");
            k.add_problem(msg);
            Ok(())
        })?,
    )?;
    t.set("current", lua.create_function(|_, ()| Ok(current_owner()))?)?;
    t.set(
        "enter",
        lua.create_async_function(|lua, (id, f, args): (u64, Function, MultiValue)| async move {
            in_owner(Some(id), mare_shared::lua::call_async::<MultiValue>(&lua, &f, args)).await
        })?,
    )?;
    Ok(t)
}

fn events_table(lua: &Lua, weak: &std::sync::Weak<crate::KernelInner>) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    let w = weak.clone();
    // on(owner, event, fn, opts) -> unsubscribe; opts as ctx:on today plus `local = true`
    t.set(
        "on",
        lua.create_function(move |lua, (owner, event, func, opts): (u64, String, Function, Option<Table>)| {
            let k = kernel(&w)?;
            k.owner_live(owner)?;
            let local = opts.as_ref().and_then(|o| o.get::<Option<bool>>("local").ok().flatten()).unwrap_or(false);
            subscribe(lua, (&k, owner), &event, func, opts.as_ref(), false, local)
        })?,
    )?;
    let w = weak.clone();
    t.set(
        "declare_local",
        lua.create_function(move |_, (owner, event): (u64, String)| {
            let k = kernel(&w)?;
            k.owner_live(owner)?;
            k.declare_local_event(owner, &event);
            Ok(())
        })?,
    )?;
    let w = weak.clone();
    t.set(
        "has_listeners",
        lua.create_function(move |_, (event, local): (String, Option<bool>)| {
            let k = kernel(&w)?;
            Ok(if local.unwrap_or(false) { k.local_listener_count(&event) } else { k.listener_count(&event) } > 0)
        })?,
    )?;
    let w = weak.clone();
    t.set("policy_epoch", lua.create_function(move |_, ()| Ok(kernel(&w)?.policy_epoch()))?)?;
    // the bus (one bus): one listener call, its busy time recorded as the engine did for its own
    // (mare.profile callback timings, slow-callback reports)
    let w = weak.clone();
    t.set(
        "timed",
        lua.create_async_function(
            move |lua, (event, plugin, f, timeout_ms): (String, String, Function, Option<f64>)| {
                let w = w.clone();
                async move {
                    // a checked dispatch bounds each listener (its timeout_ms; 0 / nil = none)
                    let call = mare_shared::lua::call_async::<MultiValue>(&lua, &f, ());
                    let bounded = async {
                        match timeout_ms.filter(|ms| *ms > 0.0) {
                            Some(ms) => {
                                let d = std::time::Duration::from_millis(ms as u64);
                                tokio::time::timeout(d, call).await.unwrap_or_else(|_| {
                                    Err(mlua::Error::runtime(format!("timed out after {}ms", d.as_millis())))
                                })
                            }
                            None => call.await,
                        }
                    };
                    let (r, busy) = crate::dispatch::timing::timed(bounded).await;
                    kernel(&w)?.record_slow_callback(&event, &plugin, busy);
                    r
                }
            },
        )?,
    )?;
    // the bus (one bus): whether a listener of `event` takes part in a security decision, and a
    // listener of it came or went (the policy epoch moves)
    let w = weak.clone();
    t.set("is_policy_event", lua.create_function(move |_, event: String| Ok(kernel(&w)?.is_policy_event(&event)))?)?;
    let w = weak.clone();
    t.set(
        "policy_changed",
        lua.create_function(move |_, event: String| {
            kernel(&w)?.bump_policy_epoch_for([event.as_str()]);
            Ok(())
        })?,
    )?;
    let w = weak.clone();
    // dispatch(mode, event, ...): the kernel's dispatch modes until CK-E; `mode` is the old ctx
    // method name (emit, emit_local, emit_checked[_local], bail[_local], policy, policy_with
    // (opts first), rewrite, waterfall[_local], waterfall_checked[_local]; the waterfall forms
    // take the value first). The emitter is the running scope's owner (`emitter()`), never an
    // argument; a closed owner cannot emit.
    t.set(
        "dispatch",
        lua.create_async_function(move |lua, (mode, event, rest): (String, String, MultiValue)| {
            let w = w.clone();
            async move {
                let k = kernel(&w)?;
                if let Some(owner) = current_owner() {
                    k.owner_live(owner)?;
                }
                dispatch(&lua, &k, &mode, &event, rest).await
            }
        })?,
    )?;
    // emitter() -> the owner id the running work acts for, or "host" (Rust and the root)
    t.set(
        "emitter",
        lua.create_function(|lua, ()| match current_owner() {
            Some(id) => Ok(Value::Integer(id as i64)),
            None => Ok(Value::String(lua.create_string("host")?)),
        })?,
    )?;
    Ok(t)
}

async fn dispatch(lua: &Lua, k: &Kernel, mode: &str, event: &str, rest: MultiValue) -> mlua::Result<MultiValue> {
    let mut rest = rest;
    let none = || Ok(MultiValue::new());
    let one = |v: Value| Ok(MultiValue::from_vec(vec![v]));
    let mut first = || rest.pop_front().unwrap_or(Value::Nil);
    match mode {
        "emit" => {
            k.emit(event, rest).await;
            none()
        }
        "emit_local" => {
            k.emit_local(event, rest).await;
            none()
        }
        "emit_checked" => k.emit_checked(event, rest).await.and_then(|()| none()),
        "emit_checked_local" => k.emit_checked_local(event, rest).await.and_then(|()| none()),
        "bail" => one(k.bail(event, rest).await),
        "bail_local" => one(k.bail_local(event, rest).await),
        "policy" => one(Value::Table(k.policy(event, rest).await?)),
        "policy_with" => {
            let opts = match first() {
                Value::Table(t) => Some(t),
                Value::Nil => None,
                other => {
                    return Err(mlua::Error::runtime(format!(
                        "policy_with options must be a table, got {}",
                        other.type_name()
                    )));
                }
            };
            let options = parse_policy_options(opts.as_ref())?;
            one(Value::Table(k.policy_with(event, rest, options).await?))
        }
        "rewrite" => {
            let Value::Table(call) = first() else { return Err(mlua::Error::runtime("rewrite needs a call table")) };
            Ok(match k.rewrite(event, call).await? {
                Ok(v) => MultiValue::from_vec(vec![v]),
                Err(e) => MultiValue::from_vec(vec![Value::Nil, Value::String(lua.create_string(&e)?)]),
            })
        }
        "waterfall" => {
            let value = first();
            one(k.waterfall(event, value, rest).await)
        }
        "waterfall_local" => {
            let value = first();
            one(k.waterfall_local(event, value, rest).await)
        }
        "waterfall_checked" => {
            let value = first();
            one(k.waterfall_checked(event, value, rest).await?)
        }
        "waterfall_checked_local" => {
            let value = first();
            one(k.waterfall_checked_local(event, value, rest).await?)
        }
        other => Err(mlua::Error::runtime(format!("unknown dispatch mode `{other}`"))),
    }
}

fn kernel(w: &std::sync::Weak<crate::KernelInner>) -> mlua::Result<Kernel> {
    Kernel::from_weak(w).ok_or_else(|| mlua::Error::runtime("kernel is gone"))
}

/// The mare-fix half of `prims` (ck2-interface.md §7): `owner`, `events`, `definition`,
/// `module_dir`, `reload`. Called by `lua_env/cordis_host.rs::prims`.
pub(crate) fn add_prims(lua: &Lua, t: &Table, weak: std::sync::Weak<crate::KernelInner>) -> mlua::Result<()> {
    t.set("owner", owner_table(lua, &weak)?)?;
    t.set("events", events_table(lua, &weak)?)?;
    // barrier(service, method): the kernel's poisoned-session admission check for a service method,
    // the same one its own proxies run (agent, session, tools; diagnostics stay allowed)
    // (the kernel is resolved per call, like the other prims: building prims needs no kernel)
    let w = weak.clone();
    t.set(
        "barrier",
        lua.create_function(move |_, args: MultiValue| kernel(&w)?.0.barrier_check.call::<MultiValue>(args))?,
    )?;
    let w = weak.clone();
    // definition(name) -> the evaluated definition table | nil
    t.set("definition", lua.create_function(move |_, name: String| Ok(kernel(&w)?.def(&name).map(|d| d.table)))?)?;
    let w = weak.clone();
    // module_dir(name): register the plugin's `lua/` modules for require (idempotent)
    t.set(
        "module_dir",
        lua.create_function(move |_, name: String| {
            let k = kernel(&w)?;
            let d = k.def(&name).ok_or_else(|| mlua::Error::runtime(format!("module '{name}' not found:")))?;
            k.add_module_dir(&d);
            Ok(())
        })?,
    )?;
    let reload = lua.create_table()?;
    let w = weak.clone();
    // gate(fn, ...): run fn holding the reload gate (single flight); refused while one is held
    reload.set(
        "gate",
        lua.create_async_function(move |lua, (f, args): (Function, MultiValue)| {
            let w = w.clone();
            async move {
                let gate = kernel(&w)?.reload_gate();
                let _held = gate.try_lock_owned().map_err(|_| {
                    mlua::Error::runtime("reload or model request already in progress; retry afterwards")
                })?;
                mare_shared::lua::call_async::<MultiValue>(&lua, &f, args).await
            }
        })?,
    )?;
    let w = weak.clone();
    reload.set(
        "barrier",
        lua.create_async_function(move |_, ()| {
            let w = w.clone();
            async move {
                kernel(&w)?.reload_barrier().await;
                Ok(())
            }
        })?,
    )?;
    let w = weak;
    reload.set("generation", lua.create_function(move |_, ()| Ok(kernel(&w)?.reload_generation()))?)?;
    t.set("reload", reload)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kernel_with_prims() -> Kernel {
        let k = Kernel::new(Lua::new(), serde_json::json!({})).unwrap();
        let t = k.lua().create_table().unwrap();
        add_prims(k.lua(), &t, k.weak()).unwrap();
        k.lua().globals().set("prims", t).unwrap();
        k
    }

    /// A closed owner can register nothing; an unknown origin is refused.
    #[tokio::test]
    async fn a_closed_owner_refuses_registrations() {
        let k = kernel_with_prims();
        let err: String = k
            .lua()
            .load(
                r#"
                local id = prims.owner.open("probe", "builtin")
                prims.owner.close(id)
                local ok, e = pcall(prims.events.on, id, "probe/ping", function() end)
                assert(not ok)
                local ok2, e2 = pcall(prims.owner.open, "probe", "nowhere")
                assert(not ok2 and tostring(e2):find("unknown plugin origin", 1, true), tostring(e2))
                return tostring(e)
                "#,
            )
            .eval_async()
            .await
            .unwrap();
        assert!(err.contains("is closed"), "{err}");
    }

    /// The emitter is the running scope's owner: a closed owner cannot emit, the host is "host".
    #[tokio::test]
    async fn the_emitter_comes_from_the_running_scope() {
        let k = kernel_with_prims();
        let (host, inside, err): (String, bool, String) = k
            .lua()
            .load(
                r#"
                local id = prims.owner.open("probe", "user")
                local inside = prims.owner.enter(id, prims.events.emitter) == id
                prims.owner.close(id)
                local ok, e = pcall(prims.owner.enter, id, prims.events.dispatch, "emit", "probe/x")
                assert(not ok)
                return prims.events.emitter(), inside, tostring(e)
                "#,
            )
            .eval_async()
            .await
            .unwrap();
        assert_eq!(host, "host");
        assert!(inside);
        assert!(err.contains("is closed"), "{err}");
    }

    /// `in_owner(None, ..)` is the host's work even inside a plugin's: a host callback that a
    /// plugin's task runs synchronously is not attributed to the plugin (cordis-core's finding).
    #[tokio::test]
    async fn in_owner_none_sheds_the_surrounding_owner() {
        let (outer, inner, back) = in_owner(Some(7), async {
            let outer = current_owner();
            let inner = in_owner(None, async { current_owner() }).await;
            (outer, inner, current_owner())
        })
        .await;
        assert_eq!((outer, inner, back), (Some(7), None, Some(7)));
        assert_eq!(current_owner(), None);
    }

    /// The same through the Lua primitives: a host function entered from a plugin's work runs as
    /// the host, so it emits as "host".
    #[tokio::test]
    async fn a_host_callback_inside_a_plugins_work_emits_as_the_host() {
        let k = kernel_with_prims();
        let host_fn: Function = k
            .lua()
            .create_async_function(|lua, ()| async move {
                in_owner(None, async move {
                    let emitter: Function = lua.load("return prims.events.emitter").eval()?;
                    emitter.call_async::<Value>(()).await
                })
                .await
            })
            .unwrap();
        k.lua().globals().set("host_fn", host_fn).unwrap();
        let (inside, host): (bool, String) = k
            .lua()
            .load(
                r#"
                local id = prims.owner.open("probe", "user")
                return prims.owner.enter(id, function()
                    return prims.events.emitter() == id, host_fn()
                end)
                "#,
            )
            .eval_async()
            .await
            .unwrap();
        assert!(inside);
        assert_eq!(host, "host");
    }

    /// `enter` attributes the running work to an owner; outside it there is none.
    #[tokio::test]
    async fn enter_sets_the_current_owner_for_the_call_only() {
        let k = kernel_with_prims();
        let (inside, outside): (Option<u64>, Option<u64>) = k
            .lua()
            .load(
                r#"
                local id = prims.owner.open("probe", "user")
                local inside = prims.owner.enter(id, function() return prims.owner.current() end)
                return inside == id and id or nil, prims.owner.current()
                "#,
            )
            .eval_async()
            .await
            .unwrap();
        assert!(inside.is_some());
        assert_eq!(outside, None);
    }
}
