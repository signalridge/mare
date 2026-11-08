//! File snapshot journal (SPEC §5.4.1): before a tool writes, removes or renames a file, core
//! saves its original content, so `/rewind` can put files back to how they were before a turn —
//! whatever edit tool did the writing (layering rule ② in §1: replacing the edit tools must not
//! lose the snapshots), with or without git. Ideas from Claude Code's checkpoints and Codex's
//! ghost commits; the format is mare's own.
//!
//! Layout under the configured directory (the session plugin puts it next to the session file):
//! `index.jsonl` (one record per line, 0600) and `blobs/<sha256>` (original contents, 0600,
//! written atomically). Records: `{"turn": id}` starts a turn; `{"turn", "call", "path",
//! "before": sha|null}` is the first touch of a path in that turn (`null` = didn't exist);
//! `{"turn", "path", "after": sha|null}` is the content a write left behind (to detect later
//! outside edits). A size cap trims the backups of the oldest turns first; a trimmed backup is
//! reported as missing, never guessed.

use std::collections::{BTreeMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use mlua::{Lua, Table, Value};
use serde_json::{Value as J, json};
use sha2::{Digest, Sha256};

use mare_shared::lua::rt_err;

/// Default cap for stored backups (bytes); `configure{cap_bytes}` changes it.
pub const DEFAULT_CAP: u64 = 64 * 1024 * 1024;
/// Files larger than this are not backed up (recorded as missing; `/rewind` says so).
const MAX_FILE: u64 = 16 * 1024 * 1024;

struct Journal {
    dir: PathBuf,
    cap: u64,
    turn: Option<String>,
    /// paths already captured in the current turn (only the first touch matters)
    seen: HashSet<PathBuf>,
}

static JOURNAL: Mutex<Option<Journal>> = Mutex::new(None);

fn sha(bytes: &[u8]) -> String {
    let d = Sha256::digest(bytes);
    d.iter().fold(String::with_capacity(64), |mut s, b| {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
        s
    })
}

fn private_dir(p: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(p)
}

fn open_private(p: &Path, append: bool) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.create(true);
    if append {
        o.append(true);
    } else {
        o.write(true).truncate(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(p)
}

fn append(dir: &Path, rec: &J) -> std::io::Result<()> {
    private_dir(dir)?;
    let mut f = open_private(&dir.join("index.jsonl"), true)?;
    f.write_all((rec.to_string() + "\n").as_bytes())?;
    f.sync_data()
}

/// Store `bytes` as a blob (atomic: temp → fsync → rename). Returns its hash.
fn put_blob(dir: &Path, bytes: &[u8]) -> std::io::Result<String> {
    let h = sha(bytes);
    let blobs = dir.join("blobs");
    private_dir(&blobs)?;
    let target = blobs.join(&h);
    if !target.exists() {
        let tmp = blobs.join(format!(".{h}.{}.tmp", std::process::id()));
        {
            let mut f = open_private(&tmp, false)?;
            f.write_all(bytes)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp, &target)?;
    }
    Ok(h)
}

fn read_index(dir: &Path) -> Vec<J> {
    std::fs::read_to_string(dir.join("index.jsonl"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// A plain file we may back up and restore: not a symlink, not hard-linked (restoring through a
/// link would change another path too; Claude Code changelog).
fn linked(p: &Path) -> bool {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.file_type().is_symlink() => true,
        #[cfg(unix)]
        Ok(m) => {
            use std::os::unix::fs::MetadataExt;
            m.is_file() && m.nlink() > 1
        }
        #[cfg(not(unix))]
        Ok(_) => false,
        Err(_) => false,
    }
}

/// Before a tool touches `path`: save its original content once per turn. Never fails the write
/// (a snapshot problem is recorded as a missing backup, which `/rewind` reports).
pub fn capture(path: &Path, call: Option<&str>) {
    // mare's own files (spill output, sessions, packages) aren't user changes
    if path.starts_with(mare_shared::paths::state_dir()) || path.starts_with(mare_shared::paths::data_dir()) {
        return;
    }
    let mut g = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(j) = g.as_mut() else { return };
    let Some(turn) = j.turn.clone() else { return };
    if !j.seen.insert(path.to_path_buf()) {
        return;
    }
    let before = match std::fs::symlink_metadata(path) {
        Err(_) => Some(J::Null),
        Ok(m) if m.is_file() && m.len() <= MAX_FILE && !linked(path) => {
            std::fs::read(path).ok().and_then(|b| put_blob(&j.dir, &b).ok()).map(J::String)
        }
        Ok(_) => None, // too large, a link or not a regular file: no backup
    };
    let rec = match before {
        Some(b) => json!({ "turn": turn, "call": call, "path": path, "before": b }),
        None => json!({ "turn": turn, "call": call, "path": path, "missing": true }),
    };
    let _ = append(&j.dir, &rec);
    trim(j);
}

/// After a successful write: what it left behind (to tell later outside edits apart).
pub fn after(path: &Path) {
    let g = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(j) = g.as_ref() else { return };
    let Some(turn) = j.turn.clone() else { return };
    let after = std::fs::read(path).ok().map(|b| J::String(sha(&b))).unwrap_or(J::Null);
    let _ = append(&j.dir, &json!({ "turn": turn, "path": path, "after": after }));
}

/// The call id when a tool call is running on this thread and a journal is configured.
pub fn in_tool(lua: &Lua) -> Option<Option<String>> {
    let ctx = mare_shared::exec_ctx::current(lua)?;
    if JOURNAL.lock().map(|g| g.as_ref().is_none_or(|j| j.turn.is_none())).unwrap_or(true) {
        return None;
    }
    Some(ctx.get::<Option<String>>("id").ok().flatten())
}

/// Over the cap: delete the backups of the oldest turns (records stay; restores report them as
/// missing). Blobs still referenced by a newer turn are kept.
fn trim(j: &Journal) {
    let blobs = j.dir.join("blobs");
    let size = |p: &Path| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0);
    let total: u64 = std::fs::read_dir(&blobs).into_iter().flatten().flatten().map(|e| size(&e.path())).sum();
    if total <= j.cap {
        return;
    }
    let idx = read_index(&j.dir);
    let order = turn_order(&idx);
    let mut by_turn: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    for r in &idx {
        if let (Some(t), Some(b)) = (r["turn"].as_str(), r["before"].as_str())
            && let Some(i) = order.iter().position(|x| x == t)
        {
            by_turn.entry(i).or_default().push(b.to_string());
        }
    }
    let mut total = total;
    let newest = order.len().saturating_sub(1);
    let keep_newest: HashSet<String> = by_turn.get(&newest).cloned().unwrap_or_default().into_iter().collect();
    for (i, hashes) in &by_turn {
        if total <= j.cap || *i == newest {
            break;
        }
        // blobs still used by a later turn stay
        let later: HashSet<&String> = by_turn.range(i + 1..).flat_map(|(_, v)| v).collect();
        for h in hashes {
            if later.contains(h) || keep_newest.contains(h) {
                continue;
            }
            let p = blobs.join(h);
            let s = size(&p);
            if std::fs::remove_file(&p).is_ok() {
                total = total.saturating_sub(s);
            }
        }
    }
}

fn turn_order(idx: &[J]) -> Vec<String> {
    let mut order: Vec<String> = vec![];
    for r in idx {
        if r.get("path").is_none()
            && let Some(t) = r["turn"].as_str()
            && !order.iter().any(|x| x == t)
        {
            order.push(t.to_string());
        }
    }
    order
}

/// Per turn (oldest first): `{turn, files = {{path, before, missing, after}}}` with the file's
/// state before and after that turn.
fn turns(dir: &Path) -> Vec<(String, Vec<(String, J)>)> {
    let idx = read_index(dir);
    let order = turn_order(&idx);
    let mut out: Vec<(String, Vec<(String, J)>)> = order.iter().map(|t| (t.clone(), vec![])).collect();
    for r in &idx {
        let (Some(t), Some(p)) = (r["turn"].as_str(), r["path"].as_str()) else { continue };
        let Some(slot) = out.iter_mut().find(|(x, _)| x == t) else { continue };
        let files = &mut slot.1;
        let entry = match files.iter_mut().find(|(x, _)| x == p) {
            Some(e) => e,
            None => {
                files.push((p.to_string(), json!({})));
                files.last_mut().unwrap()
            }
        };
        let e = entry.1.as_object_mut().unwrap();
        if r.get("before").is_some() || r.get("missing").is_some() {
            e.entry("before").or_insert(r.get("before").cloned().unwrap_or(J::Null));
            if r.get("missing").is_some() {
                e.insert("missing".into(), J::Bool(true));
            }
        }
        if let Some(a) = r.get("after") {
            e.insert("after".into(), a.clone());
        }
    }
    out
}

#[derive(Default)]
struct Outcome {
    restored: Vec<String>,
    conflicts: Vec<String>,
    missing: Vec<String>,
    refused: Vec<String>,
    failed: Vec<(String, String)>,
}

/// Put every file touched in `from` or a later turn back to its content before `from`.
/// `force` restores files changed outside mare since; otherwise they're listed as conflicts and
/// left alone. Paths that are links now are refused.
fn restore(dir: &Path, from: &str, force: bool) -> Result<Outcome, String> {
    let all = turns(dir);
    let Some(start) = all.iter().position(|(t, _)| t == from) else {
        return Err(format!("no snapshots for turn {from}"));
    };
    // earliest "before" per path (from `start` on) and the latest "after" written by mare
    let mut plan: BTreeMap<String, (J, bool, Option<J>)> = BTreeMap::new();
    for (_, files) in &all[start..] {
        for (p, e) in files {
            let slot = plan
                .entry(p.clone())
                .or_insert_with(|| (e.get("before").cloned().unwrap_or(J::Null), e.get("missing").is_some(), None));
            if let Some(a) = e.get("after") {
                slot.2 = Some(a.clone());
            }
        }
    }
    let mut out = Outcome::default();
    for (p, (before, missing, last_after)) in plan {
        let path = PathBuf::from(&p);
        if missing {
            out.missing.push(p);
            continue;
        }
        if linked(&path) {
            out.refused.push(p);
            continue;
        }
        let current = std::fs::read(&path).ok().map(|b| J::String(sha(&b))).unwrap_or(J::Null);
        if !force && last_after.as_ref().is_some_and(|a| *a != current) {
            out.conflicts.push(p);
            continue;
        }
        let r = match &before {
            J::Null => match std::fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.to_string()),
                _ => Ok(()),
            },
            J::String(h) => match std::fs::read(dir.join("blobs").join(h)) {
                Err(_) => {
                    out.missing.push(p);
                    continue;
                }
                Ok(bytes) => write_atomic(&path, &bytes).map_err(|e| e.to_string()),
            },
            _ => Err("bad record".into()),
        };
        match r {
            Ok(()) => out.restored.push(p),
            Err(e) => out.failed.push((p, e)),
        }
    }
    Ok(out)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mode = std::fs::metadata(path).ok().map(|m| m.permissions());
    let tmp = path.with_file_name(format!(
        ".{}.mare-rewind.{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("f"),
        std::process::id()
    ));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    if let Some(m) = mode {
        let _ = std::fs::set_permissions(&tmp, m);
    }
    std::fs::rename(&tmp, path)
}

pub fn install(lua: &Lua, mare: &Table) -> mlua::Result<()> {
    let t = lua.create_table()?;
    // configure{dir, cap_bytes?} — where the journal lives (nil dir: off)
    t.set(
        "configure",
        lua.create_function(|_, opts: Option<Table>| {
            let dir = opts.as_ref().and_then(|o| o.get::<Option<String>>("dir").ok().flatten());
            let cap =
                opts.as_ref().and_then(|o| o.get::<Option<u64>>("cap_bytes").ok().flatten()).unwrap_or(DEFAULT_CAP);
            let mut g = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
            *g = dir.map(|d| Journal { dir: PathBuf::from(d), cap, turn: None, seen: HashSet::new() });
            Ok(())
        })?,
    )?;
    // begin_turn(id): later captures belong to this turn
    t.set(
        "begin_turn",
        lua.create_function(|_, id: String| {
            let mut g = JOURNAL.lock().unwrap_or_else(|e| e.into_inner());
            let Some(j) = g.as_mut() else { return Ok(false) };
            j.turn = Some(id.clone());
            j.seen.clear();
            append(&j.dir, &json!({ "turn": id })).map_err(rt_err)?;
            Ok(true)
        })?,
    )?;
    // turns() -> { {turn, files = {{path, before?, after?, missing?}}} } oldest first
    t.set(
        "turns",
        lua.create_function(|lua, ()| {
            let dir = JOURNAL.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|j| j.dir.clone());
            let Some(dir) = dir else { return Ok(Value::Nil) };
            let list: Vec<J> = turns(&dir)
                .into_iter()
                .map(|(t, files)| {
                    let files: Vec<J> = files
                        .into_iter()
                        .map(|(p, mut e)| {
                            e["path"] = J::String(p);
                            e
                        })
                        .collect();
                    json!({ "turn": t, "files": files })
                })
                .collect();
            mare_shared::lua::json_to_lua(lua, &J::Array(list))
        })?,
    )?;
    // before(hash) -> original content of a backup (nil when trimmed)
    t.set(
        "content",
        lua.create_function(|lua, h: String| {
            let dir = JOURNAL.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|j| j.dir.clone());
            let Some(dir) = dir else { return Ok(None) };
            if h.contains('/') || h.contains('.') {
                return Ok(None);
            }
            std::fs::read(dir.join("blobs").join(h)).ok().map(|b| lua.create_string(b)).transpose()
        })?,
    )?;
    // restore(turn, {force}) -> {restored, conflicts, missing, refused, failed}
    t.set(
        "restore",
        lua.create_async_function(|lua, (turn, opts): (String, Option<Table>)| async move {
            let force = opts.and_then(|o| o.get::<Option<bool>>("force").ok().flatten()).unwrap_or(false);
            let dir = JOURNAL.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|j| j.dir.clone());
            let Some(dir) = dir else { return Err(mlua::Error::runtime("no snapshot journal for this session")) };
            let out = tokio::task::spawn_blocking(move || restore(&dir, &turn, force))
                .await
                .map_err(rt_err)?
                .map_err(mlua::Error::runtime)?;
            let failed: Vec<J> = out.failed.into_iter().map(|(p, e)| json!({ "path": p, "error": e })).collect();
            mare_shared::lua::json_to_lua(
                &lua,
                &json!({
                    "restored": out.restored,
                    "conflicts": out.conflicts,
                    "missing": out.missing,
                    "refused": out.refused,
                    "failed": failed,
                }),
            )
        })?,
    )?;
    mare.set("snapshot", t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup(dir: &Path, cap: u64) {
        *JOURNAL.lock().unwrap() = Some(Journal { dir: dir.to_path_buf(), cap, turn: None, seen: HashSet::new() });
    }
    fn begin(id: &str) {
        let mut g = JOURNAL.lock().unwrap();
        let j = g.as_mut().unwrap();
        j.turn = Some(id.into());
        j.seen.clear();
        append(&j.dir, &json!({ "turn": id })).unwrap();
    }

    // one test: the journal is process-global
    #[test]
    fn restores_before_a_turn_refuses_links_reports_conflicts_and_trims() {
        let tmp = tempfile::tempdir().unwrap();
        let j = tmp.path().join("journal");
        let f = tmp.path().join("a.txt");
        let created = tmp.path().join("new.txt");
        std::fs::write(&f, "v1").unwrap();
        setup(&j, DEFAULT_CAP);
        begin("t1");
        capture(&f, Some("c1"));
        std::fs::write(&f, "v2").unwrap();
        after(&f);
        capture(&created, Some("c2"));
        std::fs::write(&created, "new").unwrap();
        after(&created);
        begin("t2");
        capture(&f, Some("c3"));
        std::fs::write(&f, "v3").unwrap();
        after(&f);
        // back to before t2: only a.txt (v2)
        let o = restore(&j, "t2", false).unwrap();
        assert_eq!(o.restored.len(), 1);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v2");
        // outside edit since: a conflict, left alone
        std::fs::write(&f, "edited outside").unwrap();
        let o = restore(&j, "t1", false).unwrap();
        assert_eq!(o.conflicts, vec![f.to_string_lossy().to_string()]);
        assert!(!created.exists() || o.restored.contains(&created.to_string_lossy().to_string()));
        // forced: back to before t1 — the created file is removed
        let o = restore(&j, "t1", true).unwrap();
        assert!(o.conflicts.is_empty());
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "v1");
        assert!(!created.exists());
        // a path that is a symlink now is refused, never written through
        #[cfg(unix)]
        {
            let target = tmp.path().join("elsewhere");
            std::fs::write(&target, "keep").unwrap();
            std::fs::remove_file(&f).unwrap();
            std::os::unix::fs::symlink(&target, &f).unwrap();
            let o = restore(&j, "t1", true).unwrap();
            assert!(o.refused.contains(&f.to_string_lossy().to_string()));
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
            std::fs::remove_file(&f).unwrap();
        }
        // over the cap: the oldest turn's backups go first and are reported missing
        let j2 = tmp.path().join("journal2");
        let g = tmp.path().join("g.bin");
        setup(&j2, 10);
        for (i, body) in ["0123456789abcdef", "fedcba9876543210", "zz"].iter().enumerate() {
            std::fs::write(&g, body).unwrap();
            begin(&format!("u{i}"));
            capture(&g, None);
            std::fs::write(&g, format!("{body}!")).unwrap();
            after(&g);
        }
        let o = restore(&j2, "u0", true).unwrap();
        assert_eq!(o.missing, vec![g.to_string_lossy().to_string()], "trimmed backup reported, not guessed");
        *JOURNAL.lock().unwrap() = None;
    }
}
