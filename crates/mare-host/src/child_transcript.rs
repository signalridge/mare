//! Host-owned child transcript. The caller never supplies its identity or writer.
use std::{cell::RefCell, path::Path, rc::Rc};

use crate::Host;
use mare_shared::lua::{lua_to_json, rt_err};
use mlua::Value;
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
        let mut file = mare_store::SessionFile::create_new(&path).map_err(rt_err)?;
        let now = mare_binding::task::now_ms();
        let messages = spec.get("messages").and_then(Json::as_array);
        let mut entries = Vec::with_capacity(2 + messages.map_or(0, Vec::len));
        entries.push(json!({"type":"session", "version":mare_store::CURRENT_VERSION, "id":id,
            "cwd":cwd, "created":now, "parent_session":parent, "run_id":run, "seq":seq,
            "label":spec.get("label").or_else(|| spec.get("name")),
            "meta":{"phase":spec.get("phase"), "task":spec.get("task").or_else(|| spec.get("description"))}}));
        entries.push(json!({"type":"state", "state":"running", "timestamp":now}));
        let mut last = None;
        if let Some(messages) = messages {
            for message in messages {
                let msg_id = uuid::Uuid::new_v4().to_string();
                entries.push(json!({
                    "type": "message",
                    "id": msg_id,
                    "parent": last,
                    "timestamp": mare_binding::task::now_ms(),
                    "message": message,
                }));
                last = Some(msg_id);
            }
        }
        file.append_batch(&entries, true).map_err(rt_err)?;
        Ok(Self { id, file: Some(file), last })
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

/// Record child messages through the agent event, not the bounded, lossy frontend tap.
/// This transcript does not register a durable-start journal or provide tool recovery.
pub fn install(host: &Host, transcript: Rc<RefCell<Transcript>>) -> mlua::Result<()> {
    let lua = host.lua();
    let f = lua.create_function(move |lua, ev: Value| {
        // `bail` skips listeners that throw. Convert *every* input/serialization/write
        // failure into a returned error, so the child recorder cannot fall back to the
        // ephemeral in-memory session and pretend that this transcript was saved.
        let saved = (|| -> anyhow::Result<()> {
            let Value::Table(ev) = ev else { anyhow::bail!("record is not a table") };
            let message = lua_to_json(lua, ev.get::<Value>("message")?)?;
            let mut transcript =
                transcript.try_borrow_mut().map_err(|_| anyhow::anyhow!("transcript writer is busy"))?;
            transcript.append(message)
        })();
        match saved {
            Ok(()) => Ok(Value::Boolean(true)),
            Err(e) => {
                let out = lua.create_table()?;
                out.set("error", format!("child transcript write failed: {e:#}"))?;
                Ok(Value::Table(out))
            }
        }
    })?;
    let ctx = host.root.borrow::<mare_kernel::Ctx>()?.id;
    // agent/persist is a bail (the first answer wins): the host's child-transcript writer answers
    // before the session recorder, which answers in a child VM too (prepend, §14)
    host.kernel.listen(ctx, "agent/persist", f, mare_kernel::ListenOptions { prepend: true, ..Default::default() })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(std::path::PathBuf);
    impl TempDir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "mare-child-transcript-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn create_batches_header_state_and_forked_messages_with_parent_chain() {
        let dir = TempDir::new();
        let spec = json!({
            "run_id": "run-1",
            "seq": 2,
            "name": "worker",
            "messages": [
                {"role": "user", "content": "one"},
                {"role": "assistant", "content": "two"}
            ]
        });
        let mut transcript = Transcript::create(dir.path().to_str().unwrap(), "parent-1", dir.path(), &spec).unwrap();
        assert_eq!(
            transcript.file.as_ref().unwrap().durable_syncs(),
            1,
            "child transcript startup must batch header, state, and forked messages into one durable sync"
        );
        let path = dir.path().join("agents/run-1").join(format!("002-{}.jsonl", transcript.id));
        let entries = transcript.file.as_mut().unwrap().read_snapshot(None).unwrap();
        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0]["type"], "session");
        assert_eq!(entries[1]["type"], "state");
        assert_eq!(entries[2]["type"], "message");
        assert!(entries[2]["parent"].is_null());
        assert_eq!(entries[2]["message"]["content"], "one");
        assert_eq!(entries[3]["type"], "message");
        assert_eq!(entries[3]["parent"], entries[2]["id"]);
        assert_eq!(entries[3]["message"]["content"], "two");
        assert_eq!(transcript.last.as_deref(), entries[3]["id"].as_str());

        transcript.append(json!({"role": "user", "content": "three"})).unwrap();
        transcript.close(true).unwrap();

        let reopened = mare_store::read_fork_snapshot(&path, Some(&transcript.id)).unwrap();
        assert_eq!(reopened.len(), 6);
        assert_eq!(reopened[4]["parent"], entries[3]["id"]);
        assert_eq!(reopened[5]["type"], "state");
        assert_eq!(reopened[5]["state"], "closed");
    }
}
