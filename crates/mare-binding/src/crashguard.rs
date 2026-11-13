//! `mare.crash`: requests that crash mare (SPEC §3.6 part four "model requests that crash mare";
//! after pi `packages/durable` `generation.ts:508-548`, MIT). A core mechanism (layering rule ②):
//! it must hold even when the agent plugin is replaced.
//!
//! `begin(fp)` durably marks the request `fp` as in flight before it is sent; `fp` is the stable
//! request id (generated on the first submission and reused by network and crash retries, so the
//! count accumulates across a resume). `finish(fp)` ends the attempt normally (success or a
//! handled error): the entry is kept as *ended* with its count cleared. A mark still set at the
//! next `begin(fp)` means the previous process died while that request was in flight: one crash.
//! `begin` returns the crash count (persisted before it returns) so the caller can refuse to
//! resend after a limit. State lives in `<state>/crash-guard.json`; beyond [`MAX_ENTRIES`] only
//! ended entries are evicted (oldest first) — a request still recovering is never forgotten.
//! Written temp → fsync → rename → fsync dir.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use mlua::{Lua, Table};
use serde::{Deserialize, Serialize};

use mare_shared::lua::rt_err;

pub const MAX_ENTRIES: usize = 64;

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Entry {
    /// set between begin and finish; an entry with it unset has ended (evictable)
    pub inflight: bool,
    /// crashes of this request so far (cleared by a normal finish)
    pub crashes: u32,
    /// last begin, ms since the epoch (eviction order)
    pub at: u64,
}

#[derive(Serialize, Deserialize, Default)]
struct State {
    version: u32,
    entries: BTreeMap<String, Entry>,
}

fn path() -> PathBuf {
    mare_shared::paths::state_dir().join("crash-guard.json")
}

fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// The state; a missing file is empty. A corrupt one is also treated as empty (the guard must not
/// block every request), but not silently: the crash counts it held are lost.
fn load(p: &Path) -> State {
    let Ok(b) = std::fs::read(p) else { return State::default() };
    match serde_json::from_slice(&b) {
        Ok(s) => s,
        Err(e) => {
            tracing::warn!("crash guard: {} is unreadable ({e}); starting with empty crash counts", p.display());
            State::default()
        }
    }
}

fn save(p: &Path, s: &State) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = p.with_extension(format!("json.{}.tmp", std::process::id()));
    let mut f = std::fs::File::create(&tmp)?;
    f.write_all(&serde_json::to_vec(s).map_err(std::io::Error::other)?)?;
    f.sync_all()?;
    mare_shared::paths::replace_durable(&tmp, p)
}

/// Run a read-modify-write of the state under a cross-process lock (sub-agents are separate
/// processes sharing the file; concurrent requests in one process too).
fn locked<T>(p: &Path, f: impl FnOnce() -> std::io::Result<T>) -> std::io::Result<T> {
    static LOCAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _local = LOCAL.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(dir) = p.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(p.with_extension("lock"))?;
    lock.lock()?;
    let r = f();
    let _ = lock.unlock();
    r
}

/// Mark `fp` in flight; returns its crash count (including one for a mark left by a dead run).
pub fn begin(p: &Path, fp: &str) -> std::io::Result<u32> {
    locked(p, || begin_unlocked(p, fp))
}

fn begin_unlocked(p: &Path, fp: &str) -> std::io::Result<u32> {
    let mut s = load(p);
    s.version = 1;
    let e = s.entries.entry(fp.to_string()).or_default();
    if e.inflight {
        e.crashes += 1;
    }
    e.inflight = true;
    e.at = now_ms();
    let crashes = e.crashes;
    evict(&mut s);
    save(p, &s)?;
    Ok(crashes)
}

/// Bound the state: drop the oldest *ended* entries; entries still in flight (recovering) stay.
fn evict(s: &mut State) {
    while s.entries.len() > MAX_ENTRIES {
        let oldest = s.entries.iter().filter(|(_, e)| !e.inflight).min_by_key(|(_, e)| e.at).map(|(k, _)| k.clone());
        match oldest {
            Some(k) => s.entries.remove(&k),
            None => break,
        };
    }
}

/// The attempt ended normally: the request made progress, its crash count is cleared.
pub fn finish(p: &Path, fp: &str) -> std::io::Result<()> {
    end(p, fp, true)
}

/// The request was not sent (refused at the crash limit): it is no longer in flight — so it is
/// evictable and the next `begin` does not count another crash — but its count is kept, so the
/// same request stays refused.
pub fn release(p: &Path, fp: &str) -> std::io::Result<()> {
    end(p, fp, false)
}

fn end(p: &Path, fp: &str, clear: bool) -> std::io::Result<()> {
    locked(p, || {
        let mut s = load(p);
        let Some(e) = s.entries.get_mut(fp) else { return Ok(()) };
        e.inflight = false;
        if clear {
            e.crashes = 0;
        }
        e.at = now_ms();
        evict(&mut s);
        save(p, &s)
    })
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let t = lua.create_table()?;
    // begin(fingerprint) -> crashes so far (durable before the request is sent)
    t.set(
        "begin",
        lua.create_async_function(|lua, fp: String| async move {
            crate::exec_ctx::refuse_deny_read(&lua, "mare.crash.begin")?;
            tokio::task::spawn_blocking(move || begin(&path(), &fp)).await.map_err(rt_err)?.map_err(rt_err)
        })?,
    )?;
    // finish(fingerprint): the attempt ended normally
    t.set(
        "finish",
        lua.create_async_function(|lua, fp: String| async move {
            crate::exec_ctx::refuse_deny_read(&lua, "mare.crash.finish")?;
            tokio::task::spawn_blocking(move || finish(&path(), &fp)).await.map_err(rt_err)?.map_err(rt_err)
        })?,
    )?;
    // release(fingerprint): the request was refused, not sent (keeps its crash count)
    t.set(
        "release",
        lua.create_async_function(|lua, fp: String| async move {
            crate::exec_ctx::refuse_deny_read(&lua, "mare.crash.release")?;
            tokio::task::spawn_blocking(move || release(&path(), &fp)).await.map_err(rt_err)?.map_err(rt_err)
        })?,
    )?;
    mare.set("crash", t)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_mark_left_by_a_dead_run_counts_as_a_crash_and_finish_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("crash-guard.json");
        assert_eq!(begin(&p, "a").unwrap(), 0);
        // the process died here: the next begin of the same request sees the mark
        assert_eq!(begin(&p, "a").unwrap(), 1);
        assert_eq!(begin(&p, "a").unwrap(), 2);
        assert_eq!(begin(&p, "b").unwrap(), 0, "per fingerprint");
        finish(&p, "a").unwrap();
        assert!(!load(&p).entries["a"].inflight, "finished entries are kept as ended");
        assert_eq!(begin(&p, "a").unwrap(), 0, "a normal finish resets it");
    }

    #[test]
    fn a_refused_request_stays_refused_without_counting_more_crashes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("crash-guard.json");
        for _ in 0..3 {
            begin(&p, "a").unwrap();
        }
        assert_eq!(begin(&p, "a").unwrap(), 3, "at the limit");
        release(&p, "a").unwrap();
        assert!(!load(&p).entries["a"].inflight, "a refused request is not in flight (evictable)");
        assert_eq!(begin(&p, "a").unwrap(), 3, "still refused; the refusal is not another crash");
    }

    #[test]
    fn a_corrupt_state_file_starts_empty() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("crash-guard.json");
        std::fs::write(&p, b"{not json").unwrap();
        assert_eq!(begin(&p, "a").unwrap(), 0);
        assert!(load(&p).entries.contains_key("a"), "rewritten as valid state");
    }

    #[test]
    fn concurrent_updates_are_not_lost() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("crash-guard.json");
        std::thread::scope(|sc| {
            for i in 0..16 {
                let p = &p;
                sc.spawn(move || begin(p, &format!("fp{i}")).unwrap());
            }
        });
        assert_eq!(load(&p).entries.len(), 16);
    }

    #[test]
    fn only_ended_entries_are_evicted() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("crash-guard.json");
        // a request still recovering (in flight, crashed once)
        begin(&p, "recovering").unwrap();
        begin(&p, "recovering").unwrap();
        for i in 0..(MAX_ENTRIES + 10) {
            let fp = format!("fp{i}");
            begin(&p, &fp).unwrap();
            finish(&p, &fp).unwrap();
        }
        let s = load(&p);
        assert_eq!(s.entries.len(), MAX_ENTRIES, "bounded by evicting ended entries");
        assert_eq!(s.entries["recovering"].crashes, 1, "the recovering request is never evicted");
    }
}
