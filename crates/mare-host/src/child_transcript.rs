//! Host-owned child transcript. The caller never supplies its identity or writer.
use std::{collections::HashSet, path::Path, sync::Arc};

use crate::Host;
use mare_shared::lua::{lua_to_json, rt_err};
use mlua::Value;
use serde_json::{Value as Json, json};

struct TranscriptState {
    file: Option<mare_store::SessionFile>,
    last: Option<String>,
    seen_ids: HashSet<String>,
    wrote_new_message: bool,
}

impl TranscriptState {
    fn append(&mut self, id: &str, message: Json, external_id: Option<String>) -> anyhow::Result<String> {
        let entry_id = match external_id {
            Some(eid) => {
                if eid.is_empty() {
                    anyhow::bail!("child transcript entry id must be non-empty");
                }
                if self.seen_ids.contains(&eid) {
                    anyhow::bail!("duplicate child transcript entry id: {eid}");
                }
                eid
            }
            None => loop {
                let cand = uuid::Uuid::new_v4().to_string();
                if !self.seen_ids.contains(&cand) {
                    break cand;
                }
            },
        };
        self.file
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("child transcript is closed"))?
            .append(&message_entry(&entry_id, &self.last, message), true)?;
        self.seen_ids.insert(entry_id.clone());
        self.last = Some(entry_id.clone());
        self.wrote_new_message = true;
        let _ = id;
        Ok(entry_id)
    }

    fn finish_run(&mut self, id: &str) -> anyhow::Result<()> {
        if self.wrote_new_message
            && let Some(leaf) = &self.last
        {
            self.file.as_mut().ok_or_else(|| anyhow::anyhow!("child transcript is closed"))?.append(
                &json!({"type":"custom", "kind":"agent/run-end", "data":{
                    "session_id":id, "run_id":"child", "leaf_entry_id":leaf
                }}),
                true,
            )?;
        }
        Ok(())
    }

    fn close(&mut self, id: &str, ok: bool) -> anyhow::Result<()> {
        if ok {
            self.finish_run(id)?;
        }
        let mut file = self.file.take().ok_or_else(|| anyhow::anyhow!("child transcript is closed"))?;
        file.append(
            &json!({"type":"state", "state":"closed", "ok":ok,
                "created_at_ms":mare_binding::task::now_ms() as i64}),
            true,
        )
    }
}

struct TranscriptInner {
    op_gate: tokio::sync::Mutex<()>,
    state: Arc<std::sync::Mutex<TranscriptState>>,
}

#[derive(Clone)]
pub struct Transcript {
    pub id: String,
    path: std::path::PathBuf,
    inner: Arc<TranscriptInner>,
}

pub struct PreparedTranscript {
    pub id: String,
    path: std::path::PathBuf,
    entries: Vec<Json>,
    last: Option<String>,
    seen_ids: HashSet<String>,
}

pub struct ReopenedTranscript {
    pub transcript: Transcript,
    pub messages: Vec<Json>,
    pub cwd: Option<String>,
    pub agent_type: Option<String>,
    pub label: Option<String>,
    pub task: Option<String>,
    pub run_id: Option<String>,
    pub seq: Option<u64>,
    pub last_model: Option<String>,
    pub last_effort: Option<String>,
    /// The start-time narrowing saved by [`PreparedTranscript::set_resume_narrowing`].
    pub narrowing: Option<Json>,
}

impl PreparedTranscript {
    /// Save the child's start-time narrowing in its header, for a resume from disk.
    pub(crate) fn set_resume_narrowing(&mut self, narrowing: Json) {
        if let Some(meta) = self.entries.first_mut().and_then(|h| h.get_mut("meta")).and_then(Json::as_object_mut) {
            meta.insert("narrowing".into(), narrowing);
        }
    }
}

#[derive(Debug)]
pub enum ReopenTranscriptError {
    Mismatch(String),
    Rejected(String),
    Io(String),
}

#[cfg(test)]
type AfterFinishCreateOpenHook = Box<dyn FnOnce(&Path)>;

#[cfg(test)]
thread_local! {
    static AFTER_FINISH_CREATE_OPEN: std::cell::RefCell<Option<AfterFinishCreateOpenHook>> = const { std::cell::RefCell::new(None) };
}

impl Transcript {
    pub(crate) fn prepare(
        children_dir: &str,
        parent: &str,
        cwd: &Path,
        spec: &Json,
        seed: Option<&crate::agent::ForkSeed>,
        projector: Option<&mare_shared::wire_projection::WireProjector>,
    ) -> mlua::Result<PreparedTranscript> {
        let id = uuid::Uuid::new_v4().to_string();
        let origin = seed
            .map(|seed| {
                if seed.source_session_id != parent {
                    return Err(rt_err("fork origin does not match the parent session"));
                }
                if seed.source_leaf_entry_id.is_empty() {
                    return Err(rt_err("fork origin requires a source leaf"));
                }
                Ok::<_, mlua::Error>((seed.source_session_id.clone(), seed.source_leaf_entry_id.clone()))
            })
            .transpose()?;
        let run = spec.get("run_id").and_then(Json::as_str).unwrap_or(&id);
        if run.is_empty() || !run.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
            return Err(rt_err("child run_id must be a single safe name"));
        }
        let projected_run = match projector {
            Some(p) => p.project_str(run),
            None => run.to_owned(),
        };
        let needs_hash = |s: &str| s.contains("[[mare-value:") || projector.is_some_and(|p| p.project_str(s) != s);
        let sha256_hex = |parts: &[&[u8]]| -> String {
            use sha2::Digest;
            use std::fmt::Write;
            let mut hasher = sha2::Sha256::new();
            for part in parts {
                hasher.update(part);
            }
            let digest = hasher.finalize();
            let mut hex = String::with_capacity(64);
            for b in digest {
                let _ = write!(&mut hex, "{b:02x}");
            }
            hex
        };
        let run_digest = |salt: &str| sha256_hex(&[parent.as_bytes(), b"\0", run.as_bytes(), salt.as_bytes()]);
        let seq = match spec.get("seq") {
            None | Some(Json::Null) => 1,
            Some(v) => {
                v.as_u64().filter(|n| *n <= 999999).ok_or_else(|| rt_err("child seq must be a nonnegative integer"))?
            }
        };
        let seq_str = seq.to_string();
        let file_digest =
            || sha256_hex(&[parent.as_bytes(), b"\0", run.as_bytes(), b"\0", seq_str.as_bytes(), b"\0", id.as_bytes()]);
        let mut dir_run = if needs_hash(run) { format!("run-{}", &run_digest("")[..16]) } else { run.to_owned() };
        let mut basename = format!("{seq:03}-{id}.jsonl");
        let rel_path = |dir_run: &str, basename: &str| format!("agents/{dir_run}/{basename}");
        if needs_hash(&basename)
            || needs_hash(&format!("{dir_run}/{basename}"))
            || needs_hash(&rel_path(&dir_run, &basename))
        {
            if needs_hash(&basename) {
                basename = format!("{seq:03}-lbl-{}.jsonl", &file_digest()[..16]);
                if needs_hash(&basename) {
                    basename = format!("c-{}.jsonl", &file_digest()[..20]);
                }
            }
            if needs_hash(&rel_path(&dir_run, &basename)) && dir_run == run {
                dir_run = format!("run-{}", &run_digest("")[..16]);
            }
            if needs_hash(&rel_path(&dir_run, &basename)) {
                basename = format!("c-{}.jsonl", &file_digest()[..20]);
                if needs_hash(&dir_run)
                    || needs_hash(&format!("agents/{dir_run}"))
                    || needs_hash(&rel_path(&dir_run, &basename))
                {
                    dir_run = format!("r-{}", &run_digest("\0dir")[..16]);
                }
                if needs_hash(&rel_path(&dir_run, &basename)) {
                    basename = format!("{}.jsonl", &file_digest()[..24]);
                }
            }
        }
        let rel = rel_path(&dir_run, &basename);
        if needs_hash(&rel) {
            return Err(rt_err("PROJECTION_INVALID: child transcript path overlaps registered value"));
        }
        let path = Path::new(children_dir).join("agents").join(&dir_run).join(&basename);
        let messages: Option<&[Json]> = seed
            .map(|s| s.messages.as_slice())
            .or_else(|| spec.get("messages").and_then(Json::as_array).map(Vec::as_slice));
        let mut turn_ends = Vec::new();
        if let Some(seed) = seed {
            let count = messages.map_or(0, <[Json]>::len);
            for value in &seed.completed_turn_ends {
                let index = value.get();
                if index > count {
                    return Err(rt_err("invalid completed history boundary"));
                }
                if turn_ends.last().is_some_and(|last| *last >= index) {
                    return Err(rt_err("completed history boundaries must be ordered and unique"));
                }
                turn_ends.push(index);
            }
        }
        let now = mare_binding::task::now_ms();
        let seed_ids: Vec<_> = messages.into_iter().flatten().map(|_| uuid::Uuid::new_v4().to_string()).collect();
        let completed_ids: Vec<_> = turn_ends.iter().map(|index| seed_ids[index - 1].clone()).collect();
        let project_opt = |value: Option<&Json>| -> Option<Json> {
            value.cloned().map(|mut v| {
                if let Some(p) = projector {
                    p.project_json_with_keys(&mut v);
                }
                v
            })
        };
        let cwd_str = cwd.to_string_lossy();
        let projected_cwd = match projector {
            Some(p) => p.project_str(&cwd_str),
            None => cwd_str.into_owned(),
        };
        let mut entries = Vec::with_capacity(3 + seed_ids.len());
        entries.push(json!({"type": mare_store::record::CoreRecordType::Session.as_str(), "version":mare_store::CURRENT_VERSION, "session_id":id,
            "cwd":projected_cwd, "created_at_ms":now as i64, "parent_session_id":parent, "run_id":projected_run, "seq":seq,
            "label":project_opt(spec.get("label").or_else(|| spec.get("name"))),
            "meta":{
                "type":project_opt(spec.get("agent_type").or_else(|| spec.get("type"))),
                "phase":project_opt(spec.get("phase")),
                "task":project_opt(spec.get("task").or_else(|| spec.get("description"))),
            }}));
        entries.push(json!({"type":"state", "state":"running", "created_at_ms":now as i64}));
        if let Some((source_session_id, source_leaf_entry_id)) = origin {
            let mut data = json!({"source_session_id":source_session_id, "source_leaf_entry_id":source_leaf_entry_id});
            if let Some(last) = seed_ids.last() {
                data["inherited_through_entry_id"] = last.clone().into();
            }
            entries
                .push(json!({"type":"custom", "kind":"session/fork-origin", "provenance":"session-host", "data":data}));
        }
        if let Some(seed) = seed
            && let Some(model) = seed.source_model.as_deref().filter(|model| !model.is_empty())
        {
            let projected_model = match projector {
                Some(p) => p.project_str(model),
                None => model.to_owned(),
            };
            let mut record = json!({"type":"model", "model":projected_model, "at_entry_id":false});
            if let Some(effort) = seed.source_effort.as_deref().filter(|effort| !effort.is_empty()) {
                let projected_effort = match projector {
                    Some(p) => p.project_str(effort),
                    None => effort.to_owned(),
                };
                record["effort"] = projected_effort.into();
            }
            entries.push(record);
        }
        let mut last = None;
        let mut seen_ids = HashSet::new();
        if let Some(messages) = messages {
            for (message, msg_id) in messages.iter().zip(seed_ids) {
                seen_ids.insert(msg_id.clone());
                let mut msg = message.clone();
                if let Some(p) = projector {
                    p.project_message_json(&mut msg);
                }
                entries.push(message_entry(&msg_id, &last, msg));
                last = Some(msg_id);
            }
        }
        for (i, leaf) in completed_ids.iter().enumerate() {
            entries.push(json!({"type":"custom", "kind":"agent/run-end", "data":{
                "session_id":id, "run_id":format!("inherited-{i}"), "leaf_entry_id":leaf
            }}));
        }
        Ok(PreparedTranscript { id, path, entries, last, seen_ids })
    }

    fn finish_create(prepared: PreparedTranscript) -> Result<Self, String> {
        let PreparedTranscript { id, path, entries, last, seen_ids } = prepared;
        // The UUID makes paths independent of labels and repeated run/seq metadata.
        if path.exists() {
            return Err("child transcript identity collision".to_string());
        }
        let mut file = mare_store::SessionFile::create_new(&path).map_err(|e| e.to_string())?;
        #[cfg(test)]
        if let Some(hook) = AFTER_FINISH_CREATE_OPEN.with(|h| h.borrow_mut().take()) {
            hook(&path);
        }
        if let Err(err) = file.append_batch(&entries, true) {
            let cleanup = file.remove_if_empty_unwritten();
            drop(file);
            return match cleanup {
                Ok(true) | Ok(false) => Err(err.to_string()),
                Err(cleanup) => Err(format!("{err}; incomplete child {} could not be removed: {cleanup}", id)),
            };
        }
        Ok(Self {
            id,
            path,
            inner: Arc::new(TranscriptInner {
                op_gate: tokio::sync::Mutex::new(()),
                state: Arc::new(std::sync::Mutex::new(TranscriptState {
                    file: Some(file),
                    last,
                    seen_ids,
                    wrote_new_message: false,
                })),
            }),
        })
    }

    #[cfg(test)]
    pub(crate) fn create(
        children_dir: &str,
        parent: &str,
        cwd: &Path,
        spec: &Json,
        seed: Option<&crate::agent::ForkSeed>,
        projector: Option<&mare_shared::wire_projection::WireProjector>,
    ) -> mlua::Result<Self> {
        let prepared = Self::prepare(children_dir, parent, cwd, spec, seed, projector)?;
        Self::finish_create(prepared).map_err(rt_err)
    }

    pub async fn create_from_prepared_async(prepared: PreparedTranscript) -> Result<Self, String> {
        Self::create_from_prepared_async_inner(
            prepared,
            #[cfg(test)]
            None,
        )
        .await
    }

    async fn create_from_prepared_async_inner(
        prepared: PreparedTranscript,
        #[cfg(test)] mut hook: Option<tests::CreateRaceHook>,
    ) -> Result<Self, String> {
        struct PendingCreate {
            aborted: bool,
            created: Option<Transcript>,
        }

        struct CreateAbortGuard {
            pending: Arc<std::sync::Mutex<PendingCreate>>,
            completed: bool,
        }

        impl Drop for CreateAbortGuard {
            fn drop(&mut self) {
                if self.completed {
                    return;
                }
                let created = {
                    let mut state = self.pending.lock().unwrap_or_else(|e| e.into_inner());
                    state.aborted = true;
                    state.created.take()
                };
                if let Some(transcript) = created {
                    let path = transcript.release_and_take_path();
                    if let Ok(handle) = tokio::runtime::Handle::try_current() {
                        handle.spawn_blocking(move || {
                            let _ = delete_unpublished_sync(&path);
                        });
                    } else {
                        let _ = delete_unpublished_sync(&path);
                    }
                }
            }
        }

        let pending = Arc::new(std::sync::Mutex::new(PendingCreate { aborted: false, created: None }));
        let mut guard = CreateAbortGuard { pending: Arc::clone(&pending), completed: false };
        let worker_pending = Arc::clone(&pending);
        let worker_res = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            let _worker_done = hook.as_mut().and_then(|h| h.take_done_guard());
            #[cfg(test)]
            if let Some(h) = &hook {
                h.pause_before_create();
            }
            if worker_pending.lock().unwrap_or_else(|e| e.into_inner()).aborted {
                return Err("child transcript create cancelled".to_string());
            }
            let transcript = Self::finish_create(prepared)?;
            #[cfg(test)]
            if let Some(h) = &hook {
                h.pause_after_create();
            }
            let mut state = worker_pending.lock().unwrap_or_else(|e| e.into_inner());
            if state.aborted {
                drop(state);
                let path = transcript.release_and_take_path();
                let _ = delete_unpublished_sync(&path);
                return Err("child transcript create cancelled".to_string());
            }
            state.created = Some(transcript);
            drop(state);
            #[cfg(test)]
            if let Some(h) = &hook {
                h.pause_after_publish();
            }
            Ok(())
        })
        .await
        .map_err(|e| format!("child transcript create task failed: {e}"))?;
        guard.completed = true;
        match worker_res {
            Ok(()) => pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .created
                .take()
                .ok_or_else(|| "child transcript create cancelled".to_string()),
            Err(err) => Err(err),
        }
    }

    fn release_and_take_path(self) -> std::path::PathBuf {
        let path = self.path.clone();
        let file = self.inner.state.lock().unwrap_or_else(|e| e.into_inner()).file.take();
        drop(file);
        drop(self);
        path
    }

    /// Close and unlink a newly created transcript that was never published to `ChildBindings`,
    /// `ChildEvents`, `AgentRegistry`, or a child runtime thread.
    pub(crate) async fn discard_unpublished(self) -> Result<(), String> {
        let path = self.release_and_take_path();
        tokio::task::spawn_blocking(move || delete_unpublished_sync(&path))
            .await
            .map_err(|e| format!("child transcript discard task failed: {e}"))?
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    #[cfg(test)]
    fn append(&self, message: Json, external_id: Option<String>) -> anyhow::Result<String> {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner()).append(&self.id, message, external_id)
    }

    pub async fn append_async(&self, message: Json, external_id: Option<String>) -> anyhow::Result<String> {
        let _gate = self.inner.op_gate.lock().await;
        let state = Arc::clone(&self.inner.state);
        let id = self.id.clone();
        tokio::task::spawn_blocking(move || {
            state.lock().unwrap_or_else(|e| e.into_inner()).append(&id, message, external_id)
        })
        .await
        .map_err(|e| anyhow::anyhow!("child transcript append task failed: {e}"))?
    }

    pub fn close(&self, ok: bool) -> anyhow::Result<()> {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner()).close(&self.id, ok)
    }

    pub async fn close_async(&self, ok: bool) -> anyhow::Result<()> {
        let _gate = self.inner.op_gate.lock().await;
        let state = Arc::clone(&self.inner.state);
        let id = self.id.clone();
        tokio::task::spawn_blocking(move || state.lock().unwrap_or_else(|e| e.into_inner()).close(&id, ok))
            .await
            .map_err(|e| anyhow::anyhow!("child transcript close task failed: {e}"))?
    }

    /// Reopen an existing cleanly completed child transcript on disk for a follow-up turn.
    pub(crate) async fn reopen_async(
        path: std::path::PathBuf,
        expected_id: String,
        expected_parent_id: Option<String>,
    ) -> Result<ReopenedTranscript, ReopenTranscriptError> {
        tokio::task::spawn_blocking(move || Self::reopen_sync(&path, &expected_id, expected_parent_id.as_deref()))
            .await
            .map_err(|e| ReopenTranscriptError::Io(format!("child transcript reopen task failed: {e}")))?
    }

    fn reopen_sync(
        path: &Path,
        expected_id: &str,
        expected_parent_id: Option<&str>,
    ) -> Result<ReopenedTranscript, ReopenTranscriptError> {
        let mut file = mare_store::SessionFile::open_existing(path, None)
            .map_err(|e| ReopenTranscriptError::Io(format!("opening child transcript: {e}")))?;
        let entries = file
            .read_snapshot(None)
            .map_err(|e| ReopenTranscriptError::Io(format!("reading child transcript: {e}")))?;
        let Some(header) = entries.first() else {
            return Err(ReopenTranscriptError::Mismatch("child transcript is missing header".into()));
        };
        if header.get("type").and_then(Json::as_str) != Some(mare_store::record::CoreRecordType::Session.as_str())
            || header.get("session_id").and_then(Json::as_str) != Some(expected_id)
        {
            return Err(ReopenTranscriptError::Mismatch(format!(
                "child transcript does not match subagent {expected_id}"
            )));
        }
        if let Some(expected_parent) = expected_parent_id
            && header.get("parent_session_id").and_then(Json::as_str) != Some(expected_parent)
        {
            return Err(ReopenTranscriptError::Mismatch(format!(
                "child transcript {expected_id} does not belong to current session"
            )));
        }
        let mut last_state: Option<String> = None;
        let mut last_state_ok: Option<bool> = None;
        let mut last: Option<String> = None;
        let mut seen_ids = HashSet::new();
        let mut messages = Vec::new();
        let mut last_model: Option<String> = None;
        let mut last_effort: Option<String> = None;
        for entry in &entries {
            if let Some(eid) = entry.get("entry_id").and_then(Json::as_str) {
                seen_ids.insert(eid.to_string());
            }
            match entry.get("type").and_then(Json::as_str) {
                Some("state") => {
                    last_state = entry.get("state").and_then(Json::as_str).map(str::to_owned);
                    last_state_ok = entry.get("ok").and_then(Json::as_bool);
                }
                Some("model") => {
                    if let Some(m) = entry.get("model").and_then(Json::as_str).filter(|s| !s.is_empty()) {
                        last_model = Some(m.to_owned());
                        last_effort = entry.get("effort").and_then(Json::as_str).map(str::to_owned);
                    }
                }
                Some(key) if key == mare_shared::MESSAGE_KEY => {
                    if let Some(eid) = entry.get("entry_id").and_then(Json::as_str) {
                        last = Some(eid.to_owned());
                    }
                    if let Some(msg) = entry.get(mare_shared::MESSAGE_KEY) {
                        if msg.get("role").and_then(Json::as_str) == Some("assistant")
                            && let (Some(pid), Some(mid)) = (
                                msg.get("provider_id").and_then(Json::as_str),
                                msg.get("model_id").and_then(Json::as_str),
                            )
                            && !pid.is_empty()
                            && !mid.is_empty()
                        {
                            last_model = Some(format!("{pid}/{mid}"));
                        }
                        messages.push(msg.clone());
                    }
                }
                _ => {}
            }
        }
        if last_state.as_deref() != Some("closed") || last_state_ok != Some(true) {
            return Err(ReopenTranscriptError::Rejected(format!(
                "cannot resume subagent {expected_id}: child transcript did not complete cleanly"
            )));
        }
        file.append(
            &json!({"type":"state", "state":"running", "created_at_ms":mare_binding::task::now_ms() as i64}),
            true,
        )
        .map_err(|e| ReopenTranscriptError::Io(format!("reopening child transcript: {e}")))?;

        let cwd = header.get("cwd").and_then(Json::as_str).map(str::to_owned);
        let agent_type = header.pointer("/meta/type").and_then(Json::as_str).map(str::to_owned);
        let task = header.pointer("/meta/task").and_then(Json::as_str).map(str::to_owned);
        let label = header.get("label").and_then(Json::as_str).map(str::to_owned);
        let run_id = header.get("run_id").and_then(Json::as_str).map(str::to_owned);
        let seq = header.get("seq").and_then(Json::as_u64);
        let narrowing = header.pointer("/meta/narrowing").filter(|v| v.is_object()).cloned();

        let transcript = Self {
            id: expected_id.to_owned(),
            path: file.path().to_path_buf(),
            inner: Arc::new(TranscriptInner {
                op_gate: tokio::sync::Mutex::new(()),
                state: Arc::new(std::sync::Mutex::new(TranscriptState {
                    file: Some(file),
                    last,
                    seen_ids,
                    wrote_new_message: false,
                })),
            }),
        };
        Ok(ReopenedTranscript {
            transcript,
            messages,
            cwd,
            agent_type,
            label,
            task,
            run_id,
            seq,
            last_model,
            last_effort,
            narrowing,
        })
    }
}

fn delete_unpublished_sync(path: &Path) -> Result<(), String> {
    if let Err(err) = mare_store::delete_session(path) {
        let msg = format!("failed to delete unpublished child transcript {}: {err}", path.display());
        tracing::warn!("{msg}");
        return Err(msg);
    }
    Ok(())
}

fn message_entry(id: &str, parent: &Option<String>, message: Json) -> Json {
    let mut map = serde_json::Map::new();
    map.insert("type".into(), Json::String(mare_shared::MESSAGE_KEY.into()));
    map.insert("entry_id".into(), Json::String(id.into()));
    map.insert("parent_entry_id".into(), parent.clone().map(Json::String).unwrap_or(Json::Null));
    map.insert("created_at_ms".into(), Json::from(mare_binding::task::now_ms() as i64));
    map.insert(mare_shared::MESSAGE_KEY.into(), message);
    Json::Object(map)
}

/// Install the child transcript writer on the host's `session` service (`persist_message` SPI),
/// overriding the child VM's own ephemeral recorder so child messages always land in the host
/// transcript instead of listening on deleted bus events.
/// This transcript does not register a durable-start journal or provide tool recovery.
pub fn install(host: &Host, transcript: Transcript) -> mlua::Result<()> {
    let lua = host.lua();
    let f = mare_shared::lua::reg::internal_async_fn(lua, move |lua, args: mlua::Variadic<Value>| {
        let transcript = transcript.clone();
        let parsed = (|| -> anyhow::Result<(Json, Option<String>)> {
            mare_shared::session_barrier::barrier(&lua).check()?;
            let ev = match args.len() {
                0 => Value::Nil,
                1 => args[0].clone(),
                _ => args[args.len() - 1].clone(),
            };
            let Value::Table(ev) = ev else { anyhow::bail!("record is not a table") };
            let external_id = match ev.raw_get::<Value>("entry_id")? {
                Value::Nil => None,
                Value::String(s) => Some(s.to_str()?.to_owned()),
                _ => anyhow::bail!("child transcript entry id must be a non-empty string"),
            };
            let mut message = lua_to_json(&lua, ev.get::<Value>(mare_shared::MESSAGE_KEY)?)?;
            if let Some(p) = mare_shared::wire_projection::active_projector(&lua) {
                if let Some(ref id) = external_id
                    && p.project_str(id) != *id
                {
                    anyhow::bail!("child transcript entry id cannot contain sensitive values");
                }
                p.project_message_json(&mut message);
            }
            Ok((message, external_id))
        })();
        async move {
            let (message, external_id) = parsed.map_err(|e| rt_err(format!("child transcript write failed: {e:#}")))?;
            match transcript.append_async(message, external_id).await {
                Ok(id) => Ok(Value::String(lua.create_string(&id)?)),
                Err(e) => Err(rt_err(format!("child transcript write failed: {e:#}"))),
            }
        }
    })?;
    let Some(session_table) = host.service_table(mare_shared::SESSION_SERVICE_NAME) else {
        return Err(rt_err("child transcript requires the session service"));
    };
    session_table.raw_set("persist_message", f)?;
    Ok(())
}

// `#[path]` comes first so the event-registry emit scan (mare-cli tests/suite/event_registry.rs) still cuts this
// file at the test module, not at the earlier test-only items above.
#[path = "child_transcript_tests.rs"]
#[cfg(test)]
mod tests;
