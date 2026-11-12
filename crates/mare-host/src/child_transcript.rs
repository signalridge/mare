//! Host-owned child transcript. The caller never supplies its identity or writer.
use std::{cell::RefCell, path::Path, rc::Rc};

use crate::Host;
use mare_shared::lua::{lua_to_json, rt_err};
use mlua::{Table, Value};
use serde_json::{Value as Json, json};

pub struct Transcript {
    pub id: String,
    file: Option<mare_store::SessionFile>,
    last: Option<String>,
}

impl Transcript {
    pub fn create(children_dir: &str, parent: &str, cwd: &Path, spec: &Json) -> mlua::Result<Self> {
        let id = uuid::Uuid::new_v4().to_string();
        let run = spec.get("run_id").and_then(Json::as_str).unwrap_or(&id);
        if run.is_empty() || !run.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
            return Err(rt_err("child run_id must be a single safe name"));
        }
        let seq = match spec.get("seq") {
            None | Some(Json::Null) => 1,
            Some(v) => {
                v.as_u64().filter(|n| *n <= 999999).ok_or_else(|| rt_err("child seq must be a nonnegative integer"))?
            }
        };
        let path = Path::new(children_dir).join("agents").join(run).join(format!("{seq:03}-{id}.jsonl"));
        // The UUID makes paths independent of labels and repeated run/seq metadata.
        if path.exists() {
            return Err(rt_err("child transcript identity collision"));
        }
        let mut file = mare_store::SessionFile::open(&path).map_err(rt_err)?;
        let now = mare_binding::task::now_ms();
        file.append_batch(
            &[
                json!({"type":"session", "version":mare_store::CURRENT_VERSION, "id":id,
                "cwd":cwd, "created":now, "parent_session":parent, "run_id":run, "seq":seq,
                "label":spec.get("label").or_else(|| spec.get("name")),
                "meta":{"phase":spec.get("phase"), "task":spec.get("task").or_else(|| spec.get("description"))}}),
                json!({"type":"state", "state":"running", "timestamp":now}),
            ],
            true,
        )
        .map_err(rt_err)?;
        let mut transcript = Self { id, file: Some(file), last: None };
        if let Some(messages) = spec.get("messages").and_then(Json::as_array) {
            for message in messages {
                transcript.append(message.clone()).map_err(rt_err)?;
            }
        }
        Ok(transcript)
    }

    fn append(&mut self, message: Json) -> anyhow::Result<()> {
        let id = uuid::Uuid::new_v4().to_string();
        self.file.as_mut().ok_or_else(|| anyhow::anyhow!("child transcript is closed"))?.append(
            &json!({"type":"message", "id":id, "parent":self.last,
            "timestamp":mare_binding::task::now_ms(), "message":message}),
            true,
        )?;
        self.last = Some(id);
        Ok(())
    }

    pub fn close(&mut self, ok: bool) -> anyhow::Result<()> {
        let mut file = self.file.take().ok_or_else(|| anyhow::anyhow!("child transcript is closed"))?;
        file.append(
            &json!({"type":"state", "state":"closed", "ok":ok,
                "timestamp":mare_binding::task::now_ms()}),
            true,
        )
    }
}

/// Hook the child persistence barrier itself; the bounded frontend event tap can drop messages.
pub fn install(host: &Host, transcript: Rc<RefCell<Transcript>>) -> mlua::Result<()> {
    let lua = host.lua();
    let f = lua.create_function(move |lua, ev: Table| {
        let message = lua_to_json(lua, ev.get::<Value>("message")?)?;
        match transcript.borrow_mut().append(message) {
            Ok(()) => Ok(Value::Boolean(true)),
            Err(e) => {
                let out = lua.create_table()?;
                out.set("error", format!("child transcript write failed: {e:#}"))?;
                Ok(Value::Table(out))
            }
        }
    })?;
    let ctx = host.root.borrow::<mare_kernel::Ctx>()?.id;
    host.kernel.on_host_first(ctx, "agent/persist", f)?;
    Ok(())
}
