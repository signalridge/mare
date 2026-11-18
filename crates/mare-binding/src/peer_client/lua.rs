//! Public Lua ownership and validation. No plugin or service implementation is inspected.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use mare_shared::lua::{json_to_lua, lua_to_json};
use mlua::{AnyUserData, Lua, MultiValue, ObjectLike, Table, UserData, UserDataMethods, Value};

use super::*;

#[derive(Default)]
struct Owners(HashMap<u64, Arc<Owner>>);
#[derive(Default)]
struct Owner(Mutex<Vec<PeerClient>>);
impl Owner {
    async fn close(&self) {
        let clients = std::mem::take(&mut *self.0.lock().unwrap());
        for client in clients {
            client.close().await;
        }
    }
}

/// Attach to public Ctx cleanup and session replacement. One cleanup group per caller ctx.
/// `ctx`: the plugin's ctx, a kernel-held Ctx userdata or (CK-2 cordis tree) the transition
/// layer's table; both answer `id` and `on_dispose`.
pub fn bind_owner(lua: &Lua, ctx: &impl ObjectLike, client: &PeerClient) -> mlua::Result<()> {
    let id: u64 = ctx.get("id")?;
    if lua.app_data_ref::<Owners>().is_none() {
        lua.set_app_data(Owners::default());
    }
    let existing = lua.app_data_ref::<Owners>().and_then(|owners| owners.0.get(&id).cloned());
    let owner = match existing {
        Some(owner) => owner,
        None => {
            let owner = Arc::new(Owner::default());
            let cleanup = owner.clone();
            ctx.call_method::<()>(
                "on_dispose",
                lua.create_async_function(move |lua, ()| {
                    let cleanup = cleanup.clone();
                    async move {
                        cleanup.close().await;
                        if let Some(mut owners) = lua.app_data_mut::<Owners>() {
                            owners.0.remove(&id);
                        }
                        Ok(())
                    }
                })?,
            )?;
            let replacement = owner.clone();
            ctx.call_method::<mlua::Function>(
                "on",
                (
                    "session/changed",
                    lua.create_async_function(move |_, _: Value| {
                        let replacement = replacement.clone();
                        async move {
                            replacement.close().await;
                            Ok(())
                        }
                    })?,
                ),
            )?;
            lua.app_data_mut::<Owners>().unwrap().0.insert(id, owner.clone());
            owner
        }
    };
    let mut clients = owner.0.lock().unwrap();
    clients.retain(|c| !c.inner.closed.is_cancelled());
    if clients.len() >= MAX_RECEIPTS {
        return Err(mlua::Error::runtime("Peer client owner capacity reached"));
    }
    clients.push(client.clone());
    Ok(())
}

fn check(lua: &Lua, client: &PeerClient) -> super::Result<()> {
    crate::exec_ctx::check(lua, "network", &format!("unix:{}", client.path()))
        .map_err(|e| ClientError::new("permission_denied", e.to_string()))
}

pub fn options(opts: &Option<Table>) -> mlua::Result<WaitOptions> {
    let timeout = match opts.as_ref().map(|t| t.get::<Value>("timeout_ms")).transpose()? {
        None | Some(Value::Nil) => Some(Duration::from_secs(5)),
        Some(Value::Boolean(false)) => None,
        Some(Value::Integer(n)) if (0..=3_600_000).contains(&n) => Some(Duration::from_millis(n as u64)),
        _ => return Err(mlua::Error::runtime("timeout_ms must be an integer from 0 to 3600000, or false")),
    };
    Ok(WaitOptions { timeout, cancel: crate::task::opt_token(opts).unwrap_or_default() })
}
fn output(lua: &Lua, result: super::Result<serde_json::Value>) -> mlua::Result<MultiValue> {
    match result {
        Ok(result) => Ok(MultiValue::from_vec(vec![json_to_lua(lua, &result)?])),
        Err(error) => {
            Ok(MultiValue::from_vec(vec![Value::Nil, json_to_lua(lua, &serde_json::to_value(error).unwrap())?]))
        }
    }
}
impl UserData for PeerClient {
    fn add_methods<M: UserDataMethods<Self>>(m: &mut M) {
        m.add_method("info", |lua, this, ()| json_to_lua(lua, &this.info));
        m.add_async_method("status", |lua, this, opts: Option<Table>| async move {
            if let Err(error) = check(&lua, &this) {
                return output(&lua, Err(error));
            }
            output(&lua, this.status(options(&opts)?).await)
        });
        m.add_async_method("send", |lua, this, (params, opts): (Table, Option<Table>)| async move {
            if let Err(error) = check(&lua, &this) {
                return output(&lua, Err(error));
            }
            #[derive(Deserialize)]
            #[serde(deny_unknown_fields)]
            struct Params {
                text: String,
                #[serde(default)]
                notify_when_idle: bool,
                #[serde(default)]
                queue_only: bool,
            }
            let value = lua_to_json(&lua, Value::Table(params))?;
            let params: Params = serde_json::from_value(value).map_err(mlua::Error::external)?;
            output(&lua, this.send(params.text, params.notify_when_idle, params.queue_only, options(&opts)?).await)
        });
        m.add_async_method("wait_message", |lua, this, (id, opts): (String, Option<Table>)| async move {
            if let Err(error) = check(&lua, &this) {
                return output(&lua, Err(error));
            }
            output(&lua, this.wait_message(&id, options(&opts)?).await)
        });
        m.add_async_method("wait_idle", |lua, this, opts: Option<Table>| async move {
            if let Err(error) = check(&lua, &this) {
                return output(&lua, Err(error));
            }
            let current =
                opts.as_ref().map(|t| t.get::<Option<bool>>("current_or_next")).transpose()?.flatten().unwrap_or(false);
            output(&lua, this.wait_idle(current, options(&opts)?).await)
        });
        m.add_async_method("close", |_, this, ()| async move {
            this.close().await;
            Ok(())
        });
    }
}

fn session_identity(owner: &impl ObjectLike) -> mlua::Result<Option<(String, Option<String>)>> {
    let session: Option<Table> = owner.get("session")?;
    let Some(session) = session else {
        return Ok(None);
    };
    // a native service's method is a callable table (its contract), a legacy one a function
    let info: Table = match session.get::<Value>("info")? {
        Value::Function(f) => f.call(session.clone())?,
        Value::Table(f) => f.call(session.clone())?,
        _ => return Ok(None),
    };
    let id: Option<String> = info.get("id")?;
    let generation: Option<String> = info.get("generation")?;
    Ok(id.map(|id| (id, generation)))
}

/// The owner argument of `mare.peers.connect`, in either shape.
enum CtxArg {
    Table(Table),
    UserData(AnyUserData),
}

impl CtxArg {
    fn session_identity(&self) -> mlua::Result<Option<(String, Option<String>)>> {
        match self {
            Self::Table(t) => session_identity(t),
            Self::UserData(ud) => session_identity(ud),
        }
    }

    fn bind(&self, lua: &Lua, client: &PeerClient) -> mlua::Result<()> {
        match self {
            Self::Table(t) => bind_owner(lua, t, client),
            Self::UserData(ud) => bind_owner(lua, ud, client),
        }
    }
}

pub fn install(lua: &Lua, peers: &Table) -> mlua::Result<()> {
    peers.set(
        "connect",
        lua.create_async_function(|lua, (owner, target, opts): (Value, Value, Option<Table>)| async move {
            // the plugin's ctx: a Ctx userdata, or a table on the cordis tree (CK-2)
            let owner = match owner {
                Value::Table(t) => CtxArg::Table(t),
                Value::UserData(ud) => CtxArg::UserData(ud),
                other => {
                    return Err(mlua::Error::runtime(format!(
                        "mare.peers.connect needs the plugin's ctx, got {}",
                        other.type_name()
                    )));
                }
            };
            let target: Target = serde_json::from_value(lua_to_json(&lua, target)?).map_err(mlua::Error::external)?;
            if let Err(error) = crate::exec_ctx::refuse_deny_read(&lua, "mare.peers.connect") {
                return output(&lua, Err(ClientError::new("permission_denied", error.to_string())));
            }
            let (target, path) = match PeerClient::pin_target(&target) {
                Ok(target) => target,
                Err(error) => return output(&lua, Err(error)),
            };
            if let Err(error) = crate::exec_ctx::check(&lua, "network", &format!("unix:{path}")) {
                return output(&lua, Err(ClientError::new("permission_denied", error.to_string())));
            }
            let identity = owner.session_identity()?;
            match PeerClient::connect(target, path, options(&opts)?).await {
                Ok(mut client) => {
                    let current = owner.session_identity()?;
                    if current != identity {
                        client.close().await;
                        return output(&lua, Err(ClientError::new("stale", "Session changed while connecting")));
                    }
                    client.source_session_id = current.map(|(id, _)| id);
                    if let Err(error) = owner.bind(&lua, &client) {
                        client.close().await;
                        return Err(error);
                    }
                    Ok(MultiValue::from_vec(vec![Value::UserData(lua.create_userdata(client)?)]))
                }
                Err(error) => output(&lua, Err(error)),
            }
        })?,
    )?;
    Ok(())
}
