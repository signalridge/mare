//! Remote environment support for the file snapshot journal (`/rewind`).
//!
//! Remote entries carry `"env"` and `"generation"` in `index.jsonl` and store their original
//! content blobs in the same local `<journal_dir>/blobs/<sha256>` store as local entries, so
//! the journal size cap (`cap_bytes`) and record cap (`MAX_RECORDS`) govern both together.
//!
//! A remote entry is never read from or restored to this machine, and a local entry is never
//! sent to a target. Restoring a remote entry requires a matching `(env, generation)` handle.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use mare_exec::client::{Connection, ExecError, WriteTargetOptions};
use serde_json::{Value as J, json};

use crate::target::RemoteTarget;

use super::{
    CurrentState, MAX_FILE, Outcome, SnapshotCapture, TurnRecord, append_journal_record, read_index,
    read_verified_backup_blob, trim, turn_order,
};

pub(super) fn entry_key(env: Option<&str>, path: &str) -> String {
    match env {
        Some(id) => format!("env:{id}\0{path}"),
        None => path.to_owned(),
    }
}

pub(super) fn display_label(env: Option<&str>, path: &str) -> String {
    match env {
        Some(id) => format!("{id}:{path}"),
        None => path.to_owned(),
    }
}

fn record_env(r: &J) -> Option<&str> {
    r.get("env").and_then(J::as_str).filter(|s| !s.is_empty() && *s != "local")
}

fn record_generation(r: &J) -> Option<&str> {
    r.get("generation").and_then(J::as_str).filter(|s| !s.is_empty())
}

fn store_blob(dir: &Path, bytes: &[u8]) -> Result<(String, u64), ()> {
    let hash = crate::hash::sha256_hex(bytes);
    let blobs = dir.join("blobs");
    let target = blobs.join(&hash);
    if target.exists() {
        return Ok((hash, 0));
    }
    mare_shared::private::create_dir_all(&blobs).map_err(|_| ())?;
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = blobs.join(format!(".blob.{}.{seq}.tmp", std::process::id()));
    let mut tmp_file = mare_shared::private::create_new(&tmp_path).map_err(|_| ())?;
    let res = tmp_file.write_all(bytes).and_then(|()| tmp_file.flush()).and_then(|()| tmp_file.sync_all());
    drop(tmp_file);
    if res.is_err() || mare_shared::paths::rename_retry(&tmp_path, &target).is_err() {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(());
    }
    Ok((hash, bytes.len() as u64))
}

fn is_linked_stat(stat: &mare_exec::protocol::Stat) -> bool {
    stat.kind != "file" || stat.nlink.unwrap_or(1) > 1
}

fn parent_posix(path: &str) -> Option<&str> {
    let idx = path.rfind('/')?;
    if idx == 0 { None } else { Some(&path[..idx]) }
}

impl SnapshotCapture {
    /// Capture the pre-edit state of a remote file once per turn. Never fails the write.
    pub async fn capture_remote(&self, conn: &Connection, env_id: &str, generation: &str, path: &str) {
        let key = entry_key(Some(env_id), path);
        let (dir, turn) = {
            let mut g = self.journal.0.lock().unwrap_or_else(|e| e.into_inner());
            let Some(j) = g.as_mut() else { return };
            let Some(turn) = self.journal.turn(j) else { return };
            let first = j.state.entry(turn.clone()).or_default().seen.insert(key.clone());
            let dir = j.dir.clone();
            if !first {
                self.captured.lock().unwrap_or_else(|e| e.into_inner()).insert(PathBuf::from(&key), (dir, turn));
                return;
            }
            (dir, turn)
        };
        let (before, mode, added_bytes) = capture_remote_before(&dir, conn, path).await;
        let rec = match before {
            Some(b) => json!({
                "turn": turn,
                "call": self.call.as_deref(),
                "env": env_id,
                "generation": generation,
                "path": path,
                "before": b,
                "mode": mode,
            }),
            None => json!({
                "turn": turn,
                "call": self.call.as_deref(),
                "env": env_id,
                "generation": generation,
                "path": path,
                "missing": true,
            }),
        };
        {
            let mut g = self.journal.0.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(j) = g.as_mut()
                && j.dir == dir
            {
                if added_bytes > 0
                    && let Some(t) = j.blob_bytes.as_mut()
                {
                    *t += added_bytes;
                }
                if let Err(e) = append_journal_record(j, &rec) {
                    tracing::warn!("snapshot journal: remote record for {env_id}:{path} not written: {e}");
                }
                trim(j);
            }
        }
        self.captured.lock().unwrap_or_else(|e| e.into_inner()).insert(PathBuf::from(&key), (dir, turn));
    }

    /// Record what a successful remote write, delete or rename left behind.
    /// When `known_bytes` is `Some(bytes)`, avoids an extra round-trip (pass `Some(&[])` is NOT
    /// for deletion; pass `known_absent = true` for `remove`).
    pub async fn after_remote(
        &self,
        conn: &Connection,
        env_id: &str,
        generation: &str,
        path: &str,
        known_bytes: Option<&[u8]>,
        known_absent: bool,
    ) {
        let key = entry_key(Some(env_id), path);
        let Some((dir, turn)) = self.captured.lock().unwrap_or_else(|e| e.into_inner()).remove(&PathBuf::from(&key))
        else {
            return;
        };
        {
            let g = self.journal.0.lock().unwrap_or_else(|e| e.into_inner());
            let Some(j) = g.as_ref() else { return };
            if j.dir != dir {
                return;
            }
        }
        let (after, unavailable, added_bytes) = if known_absent {
            (J::Null, false, 0)
        } else if let Some(bytes) = known_bytes {
            if bytes.len() as u64 > MAX_FILE {
                (J::Null, true, 0)
            } else {
                match store_blob(&dir, bytes) {
                    Ok((hash, added)) => (J::String(hash), false, added),
                    Err(()) => (J::Null, true, 0),
                }
            }
        } else {
            capture_remote_after(&dir, conn, path).await
        };
        let mut rec = json!({
            "turn": turn,
            "env": env_id,
            "generation": generation,
            "path": path,
            "after": after,
        });
        if unavailable {
            rec["unavailable"] = J::Bool(true);
        }
        let mut g = self.journal.0.lock().unwrap_or_else(|e| e.into_inner());
        let Some(j) = g.as_mut() else { return };
        if j.dir != dir {
            return;
        }
        if added_bytes > 0
            && let Some(total) = j.blob_bytes.as_mut()
        {
            *total += added_bytes;
        }
        if let Err(e) = append_journal_record(j, &rec) {
            tracing::warn!("snapshot journal: remote after record for {env_id}:{path} not written: {e}");
        }
        trim(j);
    }
}

async fn capture_remote_before(dir: &Path, conn: &Connection, path: &str) -> (Option<J>, Option<u32>, u64) {
    let stat = match conn.stat_nofollow(path).await {
        Ok(s) => s,
        Err(ExecError::Fs { kind, .. }) if kind == "not_found" => return (Some(J::Null), None, 0),
        Err(_) => return (None, None, 0),
    };
    let mode = stat.mode.map(|m| m & 0o7777);
    if is_linked_stat(&stat) || stat.size > MAX_FILE {
        return (None, mode, 0);
    }
    let bytes = match conn.read(path, Some(MAX_FILE)).await {
        Ok(b) => b,
        Err(_) => return (None, mode, 0),
    };
    if bytes.len() as u64 > MAX_FILE {
        return (None, mode, 0);
    }
    match store_blob(dir, &bytes) {
        Ok((hash, added)) => (Some(J::String(hash)), mode, added),
        Err(()) => (None, mode, 0),
    }
}

async fn capture_remote_after(dir: &Path, conn: &Connection, path: &str) -> (J, bool, u64) {
    let stat = match conn.stat_nofollow(path).await {
        Ok(s) => s,
        Err(ExecError::Fs { kind, .. }) if kind == "not_found" => return (J::Null, false, 0),
        Err(_) => return (J::Null, true, 0),
    };
    if stat.kind != "file" || stat.size > MAX_FILE {
        return (J::Null, true, 0);
    }
    let bytes = match conn.read(path, Some(MAX_FILE)).await {
        Ok(b) => b,
        Err(_) => return (J::Null, true, 0),
    };
    if bytes.len() as u64 > MAX_FILE {
        return (J::Null, true, 0);
    }
    if stat.nlink.unwrap_or(1) > 1 {
        return (J::String(crate::hash::sha256_hex(&bytes)), false, 0);
    }
    match store_blob(dir, &bytes) {
        Ok((hash, added)) => (J::String(hash), false, added),
        Err(()) => (J::Null, true, 0),
    }
}

pub(super) struct RemoteRestoreEntry {
    pub(super) env_id: String,
    pub(super) generation: Option<String>,
    pub(super) path: String,
    pub(super) before: J,
    pub(super) mode: Option<u32>,
    pub(super) missing: bool,
    pub(super) last_after: Option<J>,
    pub(super) last_unavailable: bool,
    pub(super) interleaved: bool,
}

pub(super) struct SplitPlan {
    pub(super) local_entries: Vec<(String, super::Plan)>,
    pub(super) remote_entries: Vec<RemoteRestoreEntry>,
}

/// Partition the snapshot plan for `from` into strictly separate local and remote entries,
/// keyed by `(env, path)` so local `/x` and remote `dev:/x` never collide.
pub(super) fn build_split_plan(dir: &Path, from: &str) -> Result<SplitPlan, String> {
    let idx = read_index(dir);
    let order = turn_order(&idx);
    let Some(start) = order.iter().position(|t| t == from) else {
        return Err(format!("no snapshots for turn {from}"));
    };
    let selected: HashSet<&str> = order[start..].iter().map(String::as_str).collect();
    let mut plan: BTreeMap<String, (Option<String>, Option<String>, String, super::Plan)> = BTreeMap::new();
    for r in &idx {
        let Some(t) = r["turn"].as_str() else { continue };
        let Some(p) = r["path"].as_str() else { continue };
        let env = record_env(r);
        let generation = record_generation(r);
        let key = entry_key(env, p);
        if !selected.contains(t) {
            if r.get("after").is_some()
                && let Some((_, _, _, slot)) = plan.get_mut(&key)
                && slot.seen_selected
            {
                slot.interleaved = true;
            }
            continue;
        }
        let (_, slot_gen, _, slot) = plan.entry(key).or_insert_with(|| {
            (
                env.map(str::to_owned),
                generation.map(str::to_owned),
                p.to_owned(),
                super::Plan {
                    before: J::Null,
                    missing: false,
                    mode: None,
                    first: false,
                    last_after: None,
                    last_unavailable: false,
                    interleaved: false,
                    seen_selected: false,
                },
            )
        });
        if slot_gen.is_none() && generation.is_some() {
            *slot_gen = generation.map(str::to_owned);
        }
        slot.seen_selected = true;
        if !slot.first && (r.get("before").is_some() || r.get("missing").is_some()) {
            slot.before = r.get("before").cloned().unwrap_or(J::Null);
            slot.missing = r.get("missing").is_some();
            slot.mode = r.get("mode").and_then(J::as_u64).map(|m| m as u32);
            slot.first = true;
        }
        if let Some(a) = r.get("after") {
            slot.last_after = Some(a.clone());
            slot.last_unavailable = r.get("unavailable").and_then(J::as_bool) == Some(true);
        }
    }
    let mut local_entries = Vec::new();
    let mut remote_entries = Vec::new();
    for (_key, (env, generation, path, p)) in plan {
        match env {
            None => local_entries.push((path, p)),
            Some(env_id) => remote_entries.push(RemoteRestoreEntry {
                env_id,
                generation,
                path,
                before: p.before,
                mode: p.mode,
                missing: p.missing,
                last_after: p.last_after,
                last_unavailable: p.last_unavailable,
                interleaved: p.interleaved,
            }),
        }
    }
    Ok(SplitPlan { local_entries, remote_entries })
}

pub(super) fn turns_with_env(dir: &Path) -> Vec<TurnRecord> {
    let idx = read_index(dir);
    let order = turn_order(&idx);
    let mut out: Vec<TurnRecord> =
        order.iter().map(|t| TurnRecord { turn: t.clone(), shell: false, files: vec![] }).collect();
    let slot_of: HashMap<String, usize> = order.iter().cloned().enumerate().map(|(i, t)| (t, i)).collect();
    let mut file_of: HashMap<(usize, String), usize> = Default::default();
    for r in &idx {
        let Some(t) = r["turn"].as_str() else { continue };
        let Some(&si) = slot_of.get(t) else { continue };
        if r.get("shell").and_then(J::as_bool) == Some(true) {
            out[si].shell = true;
        }
        let Some(p) = r["path"].as_str() else { continue };
        let env = record_env(r);
        let generation = record_generation(r);
        let key = entry_key(env, p);
        let files = &mut out[si].files;
        let fi = *file_of.entry((si, key)).or_insert_with(|| {
            let mut obj = json!({});
            if let Some(env_id) = env {
                obj["env"] = J::String(env_id.to_owned());
            }
            if let Some(g) = generation {
                obj["generation"] = J::String(g.to_owned());
            }
            files.push((p.to_string(), obj));
            files.len() - 1
        });
        let entry = &mut files[fi];
        let e = entry.1.as_object_mut().unwrap();
        if let Some(g) = generation {
            e.entry("generation").or_insert_with(|| J::String(g.to_owned()));
        }
        if r.get("before").is_some() || r.get("missing").is_some() {
            e.entry("before").or_insert(r.get("before").cloned().unwrap_or(J::Null));
            if let Some(m) = r.get("mode").filter(|m| !m.is_null()) {
                e.entry("mode").or_insert(m.clone());
            }
            if r.get("missing").is_some() {
                e.insert("missing".into(), J::Bool(true));
            }
        }
        if let Some(a) = r.get("after") {
            e.insert("after".into(), a.clone());
            e.remove("deleted");
            e.remove("unavailable");
            if a.is_null() {
                let key =
                    if r.get("unavailable").and_then(J::as_bool) == Some(true) { "unavailable" } else { "deleted" };
                e.insert(key.into(), J::Bool(true));
            }
        }
    }
    out
}

pub(super) struct ReadyRemote {
    entry: RemoteRestoreEntry,
    label: String,
    target: Arc<RemoteTarget>,
    conn: Connection,
    existing_mode: Option<u32>,
}

/// Phase 1 for remote entries: verify matching `(env, generation)` handle, check links, and
/// detect conflicts without mutating anything on any target.
pub(super) async fn preflight_remote(
    entries: Vec<RemoteRestoreEntry>,
    targets: &HashMap<String, Arc<RemoteTarget>>,
    force: bool,
    out: &mut Outcome,
) -> Vec<ReadyRemote> {
    let mut ready = Vec::new();
    for entry in entries {
        let label = display_label(Some(&entry.env_id), &entry.path);
        if entry.missing {
            out.missing.push(label);
            continue;
        }
        if entry.interleaved {
            out.interleaved.push(label);
            continue;
        }
        let Some(target) = targets.get(&entry.env_id) else {
            out.failed.push((label, format!("environment {} is not available in this session", entry.env_id)));
            continue;
        };
        if let Some(expected_gen) = &entry.generation
            && target.handle.generation() != expected_gen
        {
            out.failed.push((
                label,
                format!("environment {}'s configuration changed since this snapshot was taken", entry.env_id),
            ));
            continue;
        }
        let conn = match target.open_and_remember().await {
            Ok(c) => c,
            Err(e) => {
                out.failed.push((label, e.to_string()));
                continue;
            }
        };
        let stat_res = conn.stat_nofollow(&entry.path).await;
        let (existing_stat, existing_mode) = match stat_res {
            Ok(s) => {
                if is_linked_stat(&s) {
                    out.refused.push(label);
                    continue;
                }
                let m = s.mode.map(|x| x & 0o7777);
                (Some(s), m)
            }
            Err(ExecError::Fs { kind, .. }) if kind == "not_found" => (None, None),
            Err(e) => {
                out.failed.push((label, e.to_string()));
                continue;
            }
        };
        if !force && let Some(last_after) = entry.last_after.as_ref() {
            let current = if entry.last_unavailable {
                CurrentState::Unavailable
            } else {
                match existing_stat {
                    None => CurrentState::Value(J::Null),
                    Some(s) if s.size > MAX_FILE => CurrentState::Unavailable,
                    Some(_) => match conn.read(&entry.path, Some(MAX_FILE)).await {
                        Ok(bytes) if (bytes.len() as u64) <= MAX_FILE => {
                            CurrentState::Value(J::String(crate::hash::sha256_hex(&bytes)))
                        }
                        _ => CurrentState::Unavailable,
                    },
                }
            };
            let conflict = match &current {
                CurrentState::Value(v) => last_after != v,
                CurrentState::Unavailable => true,
            };
            if conflict {
                out.conflicts.push(label);
                continue;
            }
        }
        ready.push(ReadyRemote { entry, label, target: Arc::clone(target), conn, existing_mode });
    }
    ready
}

/// Phase 2 for remote entries: remove created files or atomically write restored bytes with
/// recorded/existing mode bits and executor-side symlink/hardlink refusal.
pub(super) async fn apply_remote(dir: &Path, ready: Vec<ReadyRemote>, out: &mut Outcome) {
    for item in ready {
        let ReadyRemote { entry, label, target, conn, existing_mode } = item;
        match &entry.before {
            J::Null => match conn.remove(&entry.path, false, true).await {
                Ok(()) => out.restored.push(label),
                Err(ExecError::Fs { kind, .. }) if kind == "not_found" => out.restored.push(label),
                Err(ExecError::Fs { kind, .. }) if kind == "denied" => out.refused.push(label),
                Err(e) => out.failed.push((label, e.to_string())),
            },
            J::String(hash) => {
                let bytes = match read_verified_backup_blob(&dir.join("blobs").join(hash), hash) {
                    Ok(b) => b,
                    Err(()) => {
                        out.missing.push(label);
                        continue;
                    }
                };
                if let Some(parent) = parent_posix(&entry.path)
                    && let Err(e) = conn.mkdir(parent, true).await
                {
                    out.failed.push((label, e.to_string()));
                    continue;
                }
                let opts = WriteTargetOptions {
                    append: false,
                    atomic: true,
                    create_new: false,
                    mode: existing_mode.or(entry.mode).map(|m| m & 0o7777),
                    expected_hash: None,
                    no_follow: true,
                    refuse_links: true,
                };
                let handle = &target.handle;
                let res = conn
                    .write_file(
                        &entry.path,
                        &bytes,
                        &opts,
                        |tmp| handle.record_orphan_temp(tmp.to_owned()),
                        |tmp| handle.clear_orphan_temp(tmp),
                    )
                    .await;
                match res {
                    Ok(()) => out.restored.push(label),
                    Err(ExecError::Fs { kind, .. }) if kind == "denied" => out.refused.push(label),
                    Err(e) => out.failed.push((label, e.to_string())),
                }
            }
            _ => out.failed.push((label, "bad record".into())),
        }
    }
}
