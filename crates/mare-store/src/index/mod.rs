//! Session index (`<sessions dir>/index.sqlite`, under STATE next to the session files) — what
//! `/resume`, `-c` and id lookups read, so they never open session files (SPEC §6.7 会话列表;
//! the metadata-index idea of Codex `rollout/src/list.rs` and `codex-rs/state`).
//!
//! * the session JSONL files stay the only source of truth: every row is derived from its file
//!   (`scan.rs`) and the whole database can be deleted and rebuilt; no transcript content, no
//!   full-text search — metadata only
//! * a write is "append the JSONL first, then catch the row up": the row keeps a watermark
//!   (`indexed_len`, `indexed_mtime`, physical file identity, and the session lock's rollback
//!   revision) and a catch-up parses only bytes appended to that same file generation.
//!   An index failure is reported to the caller, which logs it; it never fails the session
//! * sessions sort by `seq`, a counter handed out in the same transaction (`kv.seq`) whenever a
//!   row is new or gained messages — not by wall-clock times, which a clock step back misorders
//!   (SPEC §8.1). A rename, label or archive entry changes its column but not the order
//! * one connection per process and database (`shared`), WAL (DELETE where WAL can't be
//!   enabled, e.g. a network file system), `synchronous = NORMAL`, `busy_timeout = 5000`, writes
//!   in `BEGIN IMMEDIATE`; several mare processes share the file safely
//! * unsupported `user_version`: discard the derived index under an exclusive lock and rebuild
//!   from session files; corruption is set aside as `index.sqlite.bad-<unix ts>`
//! * old JSONL indexes are not imported or modified
//! * resume checkpoints (SPEC §3.6 part four) are the `verified_len` / `verified_mtime` columns

mod scan;
mod search;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::types::Value as Sql;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

pub use scan::{Row, git_branch, norm, project_root, session_files};
pub use search::{content_snippet, file_contains};

/// The database file's name in the sessions directory.
pub const DB_NAME: &str = "index.sqlite";
pub const SCHEMA_VERSION: i64 = 6;
const SOURCE_CHECK_TRIES: usize = 2;

/// A source file's physical identity and rollback generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointGeneration {
    pub file_dev: i64,
    pub file_ino: i64,
    pub lock_dev: i64,
    pub lock_ino: i64,
    pub lock_len: i64,
}

type CheckpointColumns = (Option<i64>, Option<i64>, i64, i64, i64, i64, i64, i64);

#[cfg(test)]
thread_local! {
    static AFTER_STALE_DELETE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static BEFORE_STALE_DELETE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static AFTER_BUILD_SCAN: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static AFTER_UNSUPPORTED_UPDATE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(all(test, unix))]
pub(super) fn after_next_build_scan(hook: impl FnOnce() + 'static) {
    AFTER_BUILD_SCAN.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(all(test, unix))]
pub(super) fn after_next_unsupported_update(hook: impl FnOnce() + 'static) {
    AFTER_UNSUPPORTED_UPDATE.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

#[cfg(test)]
fn build_scan_complete() {
    AFTER_BUILD_SCAN.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
}

#[cfg(test)]
fn unsupported_update_complete() {
    AFTER_UNSUPPORTED_UPDATE.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
}

#[cfg(test)]
fn before_stale_delete() {
    BEFORE_STALE_DELETE.with(|slot| {
        if let Some(hook) = slot.borrow_mut().take() {
            hook();
        }
    });
}

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS sessions (
  id TEXT PRIMARY KEY, path TEXT NOT NULL UNIQUE,
  kind TEXT NOT NULL,
  parent_id TEXT, run_id TEXT,
  cwd TEXT NOT NULL, project_root TEXT,
  title TEXT, preview TEXT, labels TEXT NOT NULL DEFAULT '[]', archived_at INTEGER,
  model TEXT, provider TEXT, git_branch TEXT,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, seq INTEGER NOT NULL UNIQUE,
  message_count INTEGER NOT NULL DEFAULT 0,
  tokens_in INTEGER NOT NULL DEFAULT 0, tokens_out INTEGER NOT NULL DEFAULT 0,
  format_version INTEGER NOT NULL,
  indexed_len INTEGER NOT NULL, indexed_mtime INTEGER NOT NULL,
  indexed_dev INTEGER NOT NULL, indexed_ino INTEGER NOT NULL,
  indexed_lock_dev INTEGER NOT NULL, indexed_lock_ino INTEGER NOT NULL, indexed_lock_len INTEGER NOT NULL,
  verified_len INTEGER, verified_mtime INTEGER,
  last_input TEXT
);
CREATE INDEX IF NOT EXISTS sessions_list ON sessions(kind, archived_at, seq DESC);
CREATE INDEX IF NOT EXISTS sessions_project ON sessions(project_root, seq DESC);
CREATE INDEX IF NOT EXISTS sessions_cwd ON sessions(cwd, seq DESC);
CREATE INDEX IF NOT EXISTS sessions_parent ON sessions(parent_id);
CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY, v);
INSERT OR IGNORE INTO kv (k, v) VALUES ('seq', 0);
";

const COLS: &str = "id, path, kind, parent_id, run_id, cwd, project_root, title, preview, labels, archived_at, \
    model, provider, git_branch, created_at, updated_at, seq, message_count, tokens_in, tokens_out, \
    format_version, indexed_len, indexed_mtime, verified_len, verified_mtime, last_input, indexed_dev, indexed_ino, \
    indexed_lock_dev, indexed_lock_ino, indexed_lock_len";

/// How the database was opened in this process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Ok,
    /// a new database (first run, or the file was missing)
    Created,
    /// the old file was unusable (reason) and was set aside
    Rebuilt(String),
}

/// Which kinds of session a [`Query`] returns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Kinds {
    /// what the picker lists: main sessions and forks
    #[default]
    Sessions,
    Main,
    Fork,
    Agent,
    Any,
}

/// A listing: newest first (`seq` descending).
#[derive(Debug, Clone, Default)]
pub struct Query {
    pub kinds: Kinds,
    /// `Some(false)` unarchived only, `Some(true)` archived only, `None` both
    pub archived: Option<bool>,
    pub cwd: Option<String>,
    pub project_root: Option<String>,
    /// only sessions with at least one message
    pub nonempty: bool,
    pub id: Option<String>,
    pub id_prefix: Option<String>,
    /// sessions whose parent (fork origin / sub-agent owner) is this id
    pub parent: Option<String>,
    pub limit: Option<i64>,
    pub offset: i64,
}

impl Query {
    fn filter(&self) -> (String, Vec<Sql>) {
        let mut w = String::from(" WHERE 1=1");
        let mut p: Vec<Sql> = vec![];
        w.push_str(match self.kinds {
            Kinds::Sessions => " AND kind IN ('main', 'fork')",
            Kinds::Main => " AND kind = 'main'",
            Kinds::Fork => " AND kind = 'fork'",
            Kinds::Agent => " AND kind = 'agent'",
            Kinds::Any => "",
        });
        match self.archived {
            Some(false) => w.push_str(" AND archived_at IS NULL"),
            Some(true) => w.push_str(" AND archived_at IS NOT NULL"),
            None => {}
        }
        let mut eq = |col: &str, v: &Option<String>| {
            if let Some(v) = v {
                w.push_str(" AND ");
                w.push_str(col);
                w.push_str(" = ?");
                p.push(Sql::Text(v.clone()));
            }
        };
        eq("cwd", &self.cwd);
        eq("project_root", &self.project_root);
        eq("id", &self.id);
        eq("parent_id", &self.parent);
        if let Some(pre) = &self.id_prefix {
            w.push_str(" AND substr(id, 1, ?) = ?");
            p.push(Sql::Integer(pre.chars().count() as i64));
            p.push(Sql::Text(pre.clone()));
        }
        if self.nonempty {
            w.push_str(" AND message_count > 0");
        }
        (w, p)
    }

    /// The same filter in memory (the degraded listing without a database).
    fn matches(&self, r: &Row) -> bool {
        let kind_ok = match self.kinds {
            Kinds::Sessions => r.kind != "agent",
            Kinds::Main => r.kind == "main",
            Kinds::Fork => r.kind == "fork",
            Kinds::Agent => r.kind == "agent",
            Kinds::Any => true,
        };
        let eq = |want: &Option<String>, have: Option<&str>| want.as_deref().is_none_or(|w| Some(w) == have);
        kind_ok
            && self.archived.is_none_or(|a| a == r.archived_at.is_some())
            && eq(&self.cwd, Some(&r.cwd))
            && eq(&self.project_root, r.project_root.as_deref())
            && eq(&self.id, Some(&r.id))
            && eq(&self.parent, r.parent_id.as_deref())
            && self.id_prefix.as_deref().is_none_or(|p| r.id.starts_with(p))
            && (!self.nonempty || r.message_count > 0)
    }
}

fn row_of(r: &rusqlite::Row) -> rusqlite::Result<Row> {
    let labels: String = r.get(9)?;
    Ok(Row {
        id: r.get(0)?,
        path: r.get(1)?,
        kind: r.get(2)?,
        parent_id: r.get(3)?,
        run_id: r.get(4)?,
        cwd: r.get(5)?,
        project_root: r.get(6)?,
        title: r.get(7)?,
        preview: r.get(8)?,
        labels: serde_json::from_str(&labels).unwrap_or_default(),
        archived_at: r.get(10)?,
        model: r.get(11)?,
        provider: r.get(12)?,
        git_branch: r.get(13)?,
        created_at: r.get(14)?,
        updated_at: r.get(15)?,
        seq: r.get(16)?,
        message_count: r.get(17)?,
        tokens_in: r.get(18)?,
        tokens_out: r.get(19)?,
        format_version: r.get(20)?,
        indexed_len: r.get(21)?,
        indexed_mtime: r.get(22)?,
        verified_len: r.get(23)?,
        verified_mtime: r.get(24)?,
        last_input: r.get(25)?,
        indexed_dev: r.get(26)?,
        indexed_ino: r.get(27)?,
        indexed_lock_dev: r.get(28)?,
        indexed_lock_ino: r.get(29)?,
        indexed_lock_len: r.get(30)?,
    })
}

fn write_row(c: &Connection, r: &Row) -> rusqlite::Result<()> {
    c.execute(
        &format!(
            "INSERT OR REPLACE INTO sessions ({COLS}) VALUES \
             (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, \
              ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31)"
        ),
        params![
            r.id,
            r.path,
            r.kind,
            r.parent_id,
            r.run_id,
            r.cwd,
            r.project_root,
            r.title,
            r.preview,
            serde_json::to_string(&r.labels).unwrap_or_else(|_| "[]".into()),
            r.archived_at,
            r.model,
            r.provider,
            r.git_branch,
            r.created_at,
            r.updated_at,
            r.seq,
            r.message_count,
            r.tokens_in,
            r.tokens_out,
            r.format_version,
            r.indexed_len,
            r.indexed_mtime,
            r.verified_len,
            r.verified_mtime,
            r.last_input,
            r.indexed_dev,
            r.indexed_ino,
            r.indexed_lock_dev,
            r.indexed_lock_ino,
            r.indexed_lock_len,
        ],
    )?;
    Ok(())
}

fn by_path(c: &Connection, path: &str) -> rusqlite::Result<Option<Row>> {
    c.query_row(&format!("SELECT {COLS} FROM sessions WHERE path = ?1"), [path], row_of).optional()
}

fn same_source_generation(a: &Row, b: &Row) -> bool {
    (a.indexed_dev, a.indexed_ino, a.indexed_lock_dev, a.indexed_lock_ino, a.indexed_lock_len)
        == (b.indexed_dev, b.indexed_ino, b.indexed_lock_dev, b.indexed_lock_ino, b.indexed_lock_len)
}

fn checkpoint_anchor_holds(len: u64, mtime_ns: u64, current: &Row) -> bool {
    len > 0
        && len <= current.indexed_len.max(0) as u64
        && (current.indexed_len as u64 > len || current.indexed_mtime as u64 == mtime_ns)
}

fn checkpoint_anchor_matches(previous: &Row, current: &Row) -> bool {
    match (previous.verified_len, previous.verified_mtime) {
        (Some(len), Some(mtime)) => checkpoint_anchor_holds(len.max(0) as u64, mtime.max(0) as u64, current),
        _ => false,
    }
}

fn checkpoint_generation_for_row(row: &Row) -> CheckpointGeneration {
    CheckpointGeneration {
        file_dev: row.indexed_dev,
        file_ino: row.indexed_ino,
        lock_dev: row.indexed_lock_dev,
        lock_ino: row.indexed_lock_ino,
        lock_len: row.indexed_lock_len,
    }
}

/// Stable file and rollback generation for binding a checkpoint produced by a live writer.
pub fn checkpoint_generation(path: &Path) -> Result<CheckpointGeneration> {
    let source = scan::source_generation(path)?;
    Ok(CheckpointGeneration {
        file_dev: source.stamp.dev as i64,
        file_ino: source.stamp.ino as i64,
        lock_dev: source.rollback.0,
        lock_ino: source.rollback.1,
        lock_len: source.rollback.2,
    })
}

fn generation_matches_row(generation: CheckpointGeneration, row: &Row) -> bool {
    generation == checkpoint_generation_for_row(row)
}

/// The next `seq` (inside the caller's write transaction).
fn next_seq(c: &Connection) -> rusqlite::Result<i64> {
    c.query_row("UPDATE kv SET v = v + 1 WHERE k = 'seq' RETURNING v", [], |r| r.get(0))
}

fn kv_get(c: &Connection, k: &str) -> rusqlite::Result<Option<String>> {
    c.query_row("SELECT CAST(v AS TEXT) FROM kv WHERE k = ?1", [k], |r| r.get(0)).optional()
}

fn kv_set(c: &Connection, k: &str, v: impl rusqlite::ToSql) -> rusqlite::Result<()> {
    c.execute("INSERT OR REPLACE INTO kv (k, v) VALUES (?1, ?2)", params![k, v])?;
    Ok(())
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Why opening failed: an unusable file (set it aside and rebuild) or anything else (busy,
/// permissions, I/O: leave the file alone and work without the index for now).
enum OpenError {
    Bad(String),
    Unsupported(String),
    Other(anyhow::Error),
}

impl From<rusqlite::Error> for OpenError {
    fn from(e: rusqlite::Error) -> Self {
        use rusqlite::ffi::ErrorCode;
        match e.sqlite_error_code() {
            Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => Self::Bad(e.to_string()),
            _ => Self::Other(e.into()),
        }
    }
}

/// Open (creating the schema when the file is new). Returns the connection, whether the
/// schema was just created, and the journal mode in effect.
fn connect(db: &Path) -> std::result::Result<(Connection, bool, String), OpenError> {
    let mut conn = Connection::open(db)?;
    conn.busy_timeout(Duration::from_millis(5000))?;
    let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |r| r.get(0))?;
    let journal = if mode.eq_ignore_ascii_case("wal") {
        "wal".to_string()
    } else {
        conn.query_row("PRAGMA journal_mode = DELETE", [], |r| r.get::<_, String>(0))?.to_lowercase()
    };
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let mut fresh = false;
    if version == 0 {
        // another process may be creating it at the same moment: one of us does, under the lock
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let v: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if v == 0 {
            let has_tables: i64 = tx.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))?;
            if has_tables > 0 {
                return Err(OpenError::Unsupported("schema version 0 with existing tables".into()));
            }
            tx.execute_batch(SCHEMA)?;
            tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            fresh = true;
        } else if v != SCHEMA_VERSION {
            return Err(OpenError::Unsupported(format!("schema version {v}, expected {SCHEMA_VERSION}")));
        }
        tx.commit()?;
    } else if version != SCHEMA_VERSION {
        return Err(OpenError::Unsupported(format!("schema version {version}, expected {SCHEMA_VERSION}")));
    } else {
        let check: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        if check != "ok" {
            return Err(OpenError::Bad(format!("quick_check: {check}")));
        }
    }
    Ok((conn, fresh, journal))
}

/// Remove derived index files only while holding the exclusive index lock.
fn remove_index(db: &Path) -> Result<()> {
    for ext in ["-wal", "-shm", ""] {
        let mut name = db.as_os_str().to_owned();
        name.push(ext);
        let path = PathBuf::from(name);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("removing session index {}", path.display())),
        }
    }
    Ok(())
}

/// Move an unusable database out of the way (`index.sqlite.bad-<unix ts>`).
fn set_aside(db: &Path) -> Result<PathBuf> {
    let ts = now_ms() / 1000;
    let mut bad = db.as_os_str().to_owned();
    bad.push(format!(".bad-{ts}"));
    let bad = PathBuf::from(bad);
    std::fs::rename(db, &bad).with_context(|| format!("setting aside {}", db.display()))?;
    for ext in ["-wal", "-shm"] {
        let mut p = db.as_os_str().to_owned();
        p.push(ext);
        let _ = std::fs::remove_file(p);
    }
    Ok(bad)
}

/// Assign `seq` 1..n: rows the previous order knew keep their relative order; the others
/// (never indexed) are merged in by time.
fn assign_seq(rows: &mut [Row], prior: &[Row]) {
    let pos: HashMap<&str, (usize, &str, i64)> =
        prior.iter().enumerate().map(|(i, r)| (r.path.as_str(), (i, r.id.as_str(), r.updated_at))).collect();
    let mut known: Vec<(usize, i64, usize)> = vec![];
    let mut new: Vec<(i64, usize)> = vec![];
    for (i, r) in rows.iter().enumerate() {
        match pos.get(r.path.as_str()) {
            Some(&(at, id, t)) if id == r.id => known.push((at, t, i)),
            None => new.push((r.updated_at, i)),
            Some(_) => new.push((r.updated_at, i)),
        }
    }
    known.sort();
    new.sort();
    let (mut a, mut b, mut seq) = (0, 0, 0);
    let mut order = Vec::with_capacity(rows.len());
    while a < known.len() || b < new.len() {
        let take_known = b >= new.len() || (a < known.len() && known[a].1 <= new[b].0);
        if take_known {
            order.push(known[a].2);
            a += 1;
        } else {
            order.push(new[b].1);
            b += 1;
        }
    }
    for i in order {
        seq += 1;
        rows[i].seq = seq;
    }
}

pub struct Index {
    conn: Connection,
    /// Shared for this connection lifetime; replacement requires the exclusive lock.
    _guard: std::fs::File,
    root: PathBuf,
    status: Status,
    journal: String,
    /// why the index had to be rebuilt, until [`Index::take_notice`] hands it out
    notice: Option<String>,
    unsupported: BTreeSet<String>,
}

type SessionWatermark = (i64, i64, i64, i64, i64, i64, i64);

/// What an index catch-up changed, separately from its public row-returning result. A duplicate
/// source may remove the path's old row and return no row, which still requires readers to refresh.
#[derive(Debug, Default)]
struct UpdateOutcome {
    row: Option<Row>,
    updated: usize,
    removed: usize,
}

impl UpdateOutcome {
    fn changed(&self) -> bool {
        self.updated > 0 || self.removed > 0
    }
}

impl Index {
    /// Open the index of the sessions under `root` (`root/index.sqlite`); an unusable file is set
    /// aside and a new one created. Does not build it: see [`Index::ensure_built`].
    pub fn open(root: &Path) -> Result<Self> {
        std::fs::create_dir_all(root).with_context(|| format!("creating {}", root.display()))?;
        let db = root.join(DB_NAME);
        let guard_path = root.join("index.sqlite.lock");
        let lock_file = || {
            crate::lock::open_private(
                std::fs::OpenOptions::new().read(true).write(true).truncate(false),
                &guard_path,
                true,
            )
        };
        let mut notice: Option<String> = None;
        loop {
            let guard = lock_file()?;
            guard.lock_shared().with_context(|| format!("locking {}", guard_path.display()))?;
            match connect(&db) {
                Ok((conn, fresh, journal)) => {
                    let status = if let Some(why) = &notice {
                        Status::Rebuilt(why.clone())
                    } else if fresh {
                        Status::Created
                    } else {
                        Status::Ok
                    };
                    return Ok(Self {
                        conn,
                        _guard: guard,
                        root: root.to_path_buf(),
                        status,
                        journal,
                        notice,
                        unsupported: BTreeSet::new(),
                    });
                }
                Err(OpenError::Other(e)) => return Err(e.context(format!("opening {}", db.display()))),
                Err(OpenError::Bad(_) | OpenError::Unsupported(_)) => {}
            }
            // Release our shared lock and try the exclusive lock; a live connection prevents
            // replacement. Re-check under the exclusive lock because another opener may win.
            drop(guard);
            let guard = lock_file()?;
            guard
                .try_lock()
                .map_err(|e| anyhow::anyhow!("session index is in use; cannot rebuild {}: {e}", db.display()))?;
            match connect(&db) {
                Ok((conn, _, _)) => drop(conn),
                Err(OpenError::Other(e)) => return Err(e.context(format!("opening {}", db.display()))),
                Err(OpenError::Unsupported(why)) => {
                    remove_index(&db)?;
                    notice = Some(why);
                }
                Err(OpenError::Bad(why)) => {
                    let bad = set_aside(&db)?;
                    notice = Some(format!("{why}; old file kept as {}", bad.display()));
                }
            }
            // Drop exclusive before reopening; no connection can outlive the lock transition.
            drop(guard);
        }
    }

    pub fn status(&self) -> &Status {
        &self.status
    }

    /// The reason the index was rebuilt in this process (corrupt, or a schema version change), once: the caller shows the user one notice.
    pub fn take_notice(&mut self) -> Option<String> {
        self.notice.take()
    }

    /// Unsupported session files skipped during the latest scan, in stable order.
    pub fn unsupported(&self) -> Vec<String> {
        self.unsupported.iter().cloned().collect()
    }

    /// "wal", or "delete" where WAL couldn't be enabled
    pub fn journal_mode(&self) -> &str {
        &self.journal
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn built(c: &Connection) -> rusqlite::Result<bool> {
        Ok(kv_get(c, "built")?.is_some())
    }

    /// Build the index from the session files unless it was built already. Returns whether it built.
    pub fn ensure_built(&mut self) -> Result<bool> {
        if Self::built(&self.conn)? {
            return Ok(false);
        }
        self.build(true)?;
        Ok(true)
    }

    /// Rebuild every row from the session files in one transaction, keeping what the files
    /// can't tell: the order (`seq`), resume checkpoints, and the directory a live writer
    /// recorded. Returns the row count.
    pub fn rebuild(&mut self) -> Result<usize> {
        self.build(false)
    }

    fn build(&mut self, initial: bool) -> Result<usize> {
        for _ in 0..SOURCE_CHECK_TRIES {
            // Parse outside the write lock (the slow part); ids seen twice keep the newest file.
            let paths = session_files(&self.root);
            let inventory: HashSet<String> = paths.iter().map(|path| norm(path)).collect();
            let mut seen = HashSet::new();
            let mut rows = Vec::new();
            let mut parsed_rows = Vec::new();
            let mut unsupported = BTreeSet::new();
            let mut unsupported_generations = HashMap::new();
            let mut empty_generations = HashMap::new();
            let mut unresolved: HashMap<String, Option<scan::SourceGeneration>> = HashMap::new();
            let mut rollback_pending = false;
            for path in &paths {
                let key = norm(path);
                let before = scan::source_generation(path).ok();
                match scan::parse_full(path) {
                    Ok(Some(row)) => {
                        parsed_rows.push(row.clone());
                        if seen.insert(row.id.clone()) {
                            rows.push(row);
                        }
                    }
                    Ok(None) => {
                        if let Some(generation) = before {
                            empty_generations.insert(key, generation);
                        } else {
                            unresolved.insert(key, None);
                        }
                    }
                    Err(e) if e.to_string().contains(crate::UNSUPPORTED_VERSION) => {
                        unsupported.insert(path.to_string_lossy().into_owned());
                        if let Some(generation) = before {
                            unsupported_generations.insert(key, generation);
                        } else {
                            unresolved.insert(key, None);
                        }
                    }
                    Err(e) if e.to_string().contains(crate::ROLLBACK_IN_PROGRESS) => rollback_pending = true,
                    Err(_) => {
                        unresolved.insert(key, before);
                    }
                }
            }
            #[cfg(test)]
            build_scan_complete();
            if rollback_pending {
                continue;
            }

            let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if initial && Self::built(&tx)? {
                self.unsupported = unsupported;
                return Ok(0); // another process built it meanwhile
            }
            let known: Vec<Row> = {
                let mut st = tx.prepare(&format!("SELECT {COLS} FROM sessions ORDER BY seq"))?;
                st.query_map([], row_of)?.collect::<rusqlite::Result<_>>()?
            };
            let known_by_path: HashMap<String, Row> = known.iter().cloned().map(|r| (r.path.clone(), r)).collect();
            for key in unresolved.keys() {
                if let Some(row) = known_by_path.get(key)
                    && !rows.iter().any(|candidate| candidate.id == row.id)
                {
                    rows.push(row.clone());
                }
            }
            assign_seq(&mut rows, &known);
            let known: HashMap<String, Row> = known.into_iter().map(|r| (r.path.clone(), r)).collect();
            for r in &mut rows {
                if let Some(k) = known.get(&r.path).filter(|k| k.id == r.id) {
                    if !k.cwd.is_empty() {
                        r.cwd = k.cwd.clone();
                        r.project_root = k.project_root.clone();
                    }
                    r.git_branch = k.git_branch.clone();
                    if same_source_generation(k, r) && checkpoint_anchor_matches(k, r) {
                        (r.verified_len, r.verified_mtime) = (k.verified_len, k.verified_mtime);
                    }
                }
            }
            tx.execute("DELETE FROM sessions", [])?;
            for r in &rows {
                write_row(&tx, r)?;
            }
            kv_set(&tx, "seq", rows.len() as i64)?;
            kv_set(&tx, "built", now_ms())?;
            // The scan and SQLite commit cannot be one filesystem transaction. Recheck every
            // candidate after writing the derived rows but before commit; a replacement during
            // scanning or the SQLite write rolls this transaction back and retries. Also check
            // paths excluded from `rows`: a replacement of an unsupported or unreadable source
            // must not make the rebuild commit a table with that still-valid row missing.
            let inventory_unchanged: HashSet<String> =
                session_files(&self.root).iter().map(|path| norm(path)).collect();
            let rows_unchanged =
                parsed_rows.iter().all(|row| scan::source_matches(Path::new(&row.path), row).is_ok_and(|same| same));
            let unsupported_unchanged = unsupported_generations.iter().all(|(path, expected)| {
                scan::source_generation(Path::new(path)).is_ok_and(|actual| actual == *expected)
            });
            let empty_unchanged = empty_generations.iter().all(|(path, expected)| {
                scan::source_generation(Path::new(path)).is_ok_and(|actual| actual == *expected)
            });
            let unresolved_unchanged = unresolved.iter().all(|(path, expected)| match expected {
                Some(expected) => scan::source_generation(Path::new(path)).is_ok_and(|actual| actual == *expected),
                None => scan::source_generation(Path::new(path)).is_err(),
            });
            if inventory_unchanged != inventory
                || !rows_unchanged
                || !unsupported_unchanged
                || !empty_unchanged
                || !unresolved_unchanged
            {
                drop(tx);
                continue;
            }
            tx.commit()?;
            self.unsupported = unsupported;
            return Ok(rows.len());
        }
        anyhow::bail!("session files changed repeatedly while the index was built; try again")
    }

    /// Bring the row of one session file up to date with the file (a catch-up from its
    /// watermark, or a full parse), after the caller appended to it. `cwd`: the directory a live
    /// writer runs in (else the row keeps its own, or the header's). The row moves to the top
    /// (`seq`) when it is new or gained messages. A file that is gone loses its row. Returns the
    /// row, or `None` when there is no session to index.
    pub fn update(&mut self, path: &Path, cwd: Option<&str>) -> Result<Option<Row>> {
        Ok(self.update_with_change(path, cwd)?.row)
    }

    fn update_with_change(&mut self, path: &Path, cwd: Option<&str>) -> Result<UpdateOutcome> {
        let key = norm(path);
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let old = by_path(&tx, &key)?;
        if !path.exists() {
            let removed = tx.execute("DELETE FROM sessions WHERE path = ?1", [&key])?;
            tx.commit()?;
            return Ok(UpdateOutcome { removed, ..Default::default() });
        }
        if path.metadata()?.len() == 0 {
            // A failed first batch can be indexed while its complete header is visible, then
            // rolled back to the newly-created empty file before the next reconcile.
            let removed = tx.execute("DELETE FROM sessions WHERE path = ?1", [&key])?;
            tx.commit()?;
            return Ok(UpdateOutcome { removed, ..Default::default() });
        }
        let mut scanned = None;
        for _ in 0..SOURCE_CHECK_TRIES {
            let candidate = match old.clone() {
                Some(mut r) => match scan::catch_up(&mut r, path)? {
                    scan::Progress::Grew(n) => (r, n),
                    scan::Progress::NeedFull => {
                        let Some(mut r) = scan::parse_full(path)? else {
                            let removed = tx.execute("DELETE FROM sessions WHERE path = ?1", [&key])?;
                            tx.commit()?;
                            return Ok(UpdateOutcome { removed, ..Default::default() });
                        };
                        let o = old.as_ref().expect("old row");
                        if r.id == o.id {
                            r.seq = o.seq;
                            r.git_branch = o.git_branch.clone();
                            if !o.cwd.is_empty() {
                                (r.cwd, r.project_root) = (o.cwd.clone(), o.project_root.clone());
                            }
                        }
                        let gained = r.message_count - o.message_count;
                        (r, gained)
                    }
                },
                None => match scan::parse_full(path)? {
                    Some(r) => (r, 1),
                    None => return Ok(UpdateOutcome::default()),
                },
            };
            if scan::source_matches(path, &candidate.0)? {
                scanned = Some(candidate);
                break;
            }
        }
        let Some((mut row, gained)) = scanned else {
            anyhow::bail!("session file {} changed repeatedly while it was indexed; try again", path.display());
        };
        if let Some(previous) = &old {
            if same_source_generation(previous, &row) && checkpoint_anchor_matches(previous, &row) {
                row.verified_len = previous.verified_len;
                row.verified_mtime = previous.verified_mtime;
            } else {
                row.verified_len = None;
                row.verified_mtime = None;
            }
        }
        row.path = key.clone();
        if let Some(c) = cwd.filter(|c| !c.is_empty()) {
            let root = project_root(c);
            row.git_branch = git_branch(&root);
            (row.cwd, row.project_root) = (c.to_string(), Some(root));
        }
        let id_changed = old.as_ref().is_some_and(|old| old.id != row.id);
        // The same id under another path is a copied file; keep the first row only while that
        // path's current header still names the ID. A stale row must not make a changed ID vanish.
        let other: Option<String> = tx
            .query_row("SELECT path FROM sessions WHERE id = ?1 AND path <> ?2", params![row.id, key], |r| r.get(0))
            .optional()?;
        let mut removed = 0;
        if let Some(o) = other {
            let other_path = Path::new(&o);
            let other_has_id = match scan::session_id(other_path) {
                Ok(other_id) => other_id.as_deref() == Some(row.id.as_str()),
                Err(e) => {
                    let detail = format!("{e:#}");
                    let unavailable_or_invalid = detail.contains(crate::UNSUPPORTED_VERSION)
                        || detail.contains(crate::CORRUPT)
                        || e.chain().any(|cause| {
                            cause
                                .downcast_ref::<std::io::Error>()
                                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                        });
                    if unavailable_or_invalid { false } else { return Err(e) }
                }
            };
            if other_has_id {
                // The source at this path no longer owns its previous id, or is a duplicate
                // copy. Keep the existing file's row and drop any row formerly tied to this path.
                if !scan::source_matches(path, &row)? {
                    anyhow::bail!(
                        "session file {} changed while its duplicate was resolved; try again",
                        path.display()
                    );
                }
                let removed = tx.execute("DELETE FROM sessions WHERE path = ?1", [&key])?;
                tx.commit()?;
                return Ok(UpdateOutcome { removed, ..Default::default() });
            }
            removed += tx.execute("DELETE FROM sessions WHERE path = ?1", [&o])?;
        }
        if old.is_none() || id_changed || gained > 0 {
            row.seq = next_seq(&tx)?;
        }
        if !scan::source_matches(path, &row)? {
            anyhow::bail!("session file {} changed before its index row was committed; try again", path.display());
        }
        let mut outcome = UpdateOutcome { row: None, updated: 0, removed };
        if old.as_ref() != Some(&row) {
            write_row(&tx, &row)?;
            outcome.updated = 1;
        }
        tx.commit()?;
        outcome.row = Some(row);
        Ok(outcome)
    }

    /// Drop a session's row (its file was deleted), with its sub-agents' rows.
    pub fn remove(&mut self, id: Option<&str>, path: Option<&Path>) -> Result<()> {
        self.remove_with_change(id, path).map(|_| ())
    }

    fn remove_with_change(&mut self, id: Option<&str>, path: Option<&Path>) -> Result<usize> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut removed = 0;
        if let Some(p) = path {
            removed += tx.execute("DELETE FROM sessions WHERE path = ?1", [norm(p)])?;
        }
        if let Some(id) = id {
            removed += tx.execute("DELETE FROM sessions WHERE id = ?1 OR (kind = 'agent' AND parent_id = ?1)", [id])?;
        }
        tx.commit()?;
        Ok(removed)
    }

    /// Delete only the observed row while its source remains unsupported or absent.
    /// `None` means the source changed and the deletion was rolled back; callers retry it.
    fn remove_path_if_watermark(
        &mut self,
        path: &Path,
        expected: SessionWatermark,
        source: Option<scan::SourceGeneration>,
    ) -> Result<Option<usize>> {
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let removed = tx.execute(
            "DELETE FROM sessions WHERE path = ?1 AND indexed_len = ?2 AND indexed_mtime = ?3 \
             AND indexed_dev = ?4 AND indexed_ino = ?5 AND indexed_lock_dev = ?6 \
             AND indexed_lock_ino = ?7 AND indexed_lock_len = ?8",
            params![norm(path), expected.0, expected.1, expected.2, expected.3, expected.4, expected.5, expected.6],
        )?;
        #[cfg(test)]
        AFTER_STALE_DELETE.with(|slot| {
            if let Some(hook) = slot.borrow_mut().take() {
                hook();
            }
        });
        // Keep the old row, including its order and checkpoint, if the source changed
        // during deletion. A separate index writer is fenced by the watermark predicate.
        let unchanged = match source {
            Some(expected) => scan::source_generation(path).is_ok_and(|current| current == expected),
            None => path.metadata().is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound),
        };
        if !unchanged {
            return Ok(None); // dropping the transaction restores the old row
        }
        tx.commit()?;
        Ok(Some(removed))
    }

    /// The resume checkpoint recorded for a session file, bound to the generation whose prefix
    /// was verified. A stale checkpoint or one beyond the current indexed watermark is ignored.
    pub fn checkpoint(&self, path: &Path) -> Result<Option<crate::Checkpoint>> {
        let r: Option<CheckpointColumns> = self
            .conn
            .query_row(
                "SELECT verified_len, verified_mtime, indexed_len, indexed_dev, indexed_ino, \
                 indexed_lock_dev, indexed_lock_ino, indexed_lock_len FROM sessions WHERE path = ?1",
                [norm(path)],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)),
            )
            .optional()?;
        let Some((Some(len), Some(m), indexed_len, dev, ino, lock_dev, lock_ino, lock_len)) = r else {
            return Ok(None);
        };
        if len > indexed_len {
            return Ok(None);
        }
        let checkpoint = crate::Checkpoint { len: len as u64, mtime_ns: m as u64 };
        let row_generation = CheckpointGeneration { file_dev: dev, file_ino: ino, lock_dev, lock_ino, lock_len };
        let Some(row) = by_path(&self.conn, &norm(path))? else { return Ok(None) };
        Ok((checkpoint_anchor_holds(checkpoint.len, checkpoint.mtime_ns, &row)
            && checkpoint_is_current_in(self, path, &checkpoint, row_generation))
        .then_some(checkpoint))
    }

    /// Record a resume checkpoint (catching the row up first, so it exists).
    pub fn set_checkpoint(&mut self, path: &Path, c: &crate::Checkpoint) -> Result<()> {
        let stamp = crate::stamp(path)?;
        if c.len != stamp.len || c.mtime_ns != stamp.mtime_ns {
            return Ok(());
        }
        let generation = checkpoint_generation(path)?;
        self.set_checkpoint_for_generation(path, c, generation)
    }

    /// Store a checkpoint only when the writer's observed generation still owns this path.
    pub fn set_checkpoint_for_generation(
        &mut self,
        path: &Path,
        c: &crate::Checkpoint,
        generation: CheckpointGeneration,
    ) -> Result<()> {
        self.update(path, None)?;
        let tx = self.conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(row) = by_path(&tx, &norm(path))?
            && checkpoint_anchor_holds(c.len, c.mtime_ns, &row)
            && generation_matches_row(generation, &row)
            && checkpoint_generation(path).is_ok_and(|current| current == generation)
        {
            tx.execute(
                "UPDATE sessions SET verified_len = ?2, verified_mtime = ?3 WHERE path = ?1",
                params![norm(path), c.len as i64, c.mtime_ns as i64],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    fn checkpoint_matches(&self, path: &Path, checkpoint: &crate::Checkpoint, file_id: (u64, u64)) -> Result<bool> {
        let Some(row) = by_path(&self.conn, &norm(path))? else { return Ok(false) };
        let generation = checkpoint_generation(path)?;
        Ok(row.verified_len == Some(checkpoint.len as i64)
            && row.verified_mtime == Some(checkpoint.mtime_ns as i64)
            && checkpoint_anchor_holds(checkpoint.len, checkpoint.mtime_ns, &row)
            && generation_matches_row(generation, &row)
            && (file_id.0 as i64, file_id.1 as i64) == (row.indexed_dev, row.indexed_ino))
    }

    /// One page of sessions, newest first, and how many match in all.
    pub fn list(&self, q: &Query) -> Result<(Vec<Row>, i64)> {
        let (w, mut p) = q.filter();
        let total: i64 =
            self.conn.query_row(&format!("SELECT count(*) FROM sessions{w}"), rusqlite::params_from_iter(&p), |r| {
                r.get(0)
            })?;
        p.push(Sql::Integer(q.limit.unwrap_or(-1)));
        p.push(Sql::Integer(q.offset.max(0)));
        let mut st =
            self.conn.prepare(&format!("SELECT {COLS} FROM sessions{w} ORDER BY seq DESC LIMIT ? OFFSET ?"))?;
        let rows = st.query_map(rusqlite::params_from_iter(&p), row_of)?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((rows, total))
    }

    /// Verify changed files on the requested page before exposing their indexed rows. A stale
    /// row whose file has become unsupported must not be selectable while reconcile is running.
    pub fn list_checked(&mut self, q: &Query) -> Result<(Vec<Row>, i64)> {
        for _ in 0..3 {
            let (rows, total) = self.list(q)?;
            let mut changed = false;
            for row in &rows {
                let path = Path::new(&row.path);
                let stamp = crate::stamp(path);
                if stamp.as_ref().is_ok_and(|s| {
                    s.len as i64 == row.indexed_len
                        && s.mtime_ns as i64 == row.indexed_mtime
                        && s.dev as i64 == row.indexed_dev
                        && s.ino as i64 == row.indexed_ino
                }) && scan::rollback_revision(path).is_ok_and(|revision| {
                    revision == (row.indexed_lock_dev, row.indexed_lock_ino, row.indexed_lock_len)
                }) {
                    continue;
                }
                let observed = scan::source_generation(path).ok();
                match self.update_with_change(path, None) {
                    Ok(outcome) => changed |= outcome.changed(),
                    Err(e) if e.to_string().contains(crate::UNSUPPORTED_VERSION) => {
                        if observed.is_some() && scan::source_generation(path).ok() == observed {
                            #[cfg(test)]
                            before_stale_delete();
                            let removed = self.remove_path_if_watermark(
                                path,
                                (
                                    row.indexed_len,
                                    row.indexed_mtime,
                                    row.indexed_dev,
                                    row.indexed_ino,
                                    row.indexed_lock_dev,
                                    row.indexed_lock_ino,
                                    row.indexed_lock_len,
                                ),
                                observed,
                            )?;
                            if removed.is_some() && scan::source_generation(path).ok() == observed {
                                self.unsupported.insert(row.path.clone());
                            } else {
                                self.unsupported.remove(&row.path);
                                self.update_with_change(path, None)?;
                            }
                        }
                        changed = true;
                    }
                    Err(_) => changed = true,
                }
            }
            if !changed {
                return Ok((rows, total));
            }
        }
        anyhow::bail!("session index changed repeatedly while listing; try again")
    }

    /// Number of rows.
    pub fn count(&self) -> Result<i64> {
        Ok(self.conn.query_row("SELECT count(*) FROM sessions", [], |r| r.get(0))?)
    }

    /// path → source watermark, physical identity, and rollback revision of every row.
    fn watermarks(&self) -> Result<HashMap<String, SessionWatermark>> {
        let mut st = self.conn.prepare(
            "SELECT path, indexed_len, indexed_mtime, indexed_dev, indexed_ino, indexed_lock_dev, indexed_lock_ino, indexed_lock_len FROM sessions",
        )?;
        let out = st
            .query_map([], |r| {
                Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?, r.get(7)?)))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(out)
    }
}

/// One connection per database per process, shared by the Lua bindings and the background
/// reconcile.
pub type Shared = Arc<Mutex<Index>>;

static OPEN: Mutex<Vec<(PathBuf, Shared)>> = Mutex::new(vec![]);

fn checkpoint_is_current_in(
    index: &Index,
    path: &Path,
    checkpoint: &crate::Checkpoint,
    generation: CheckpointGeneration,
) -> bool {
    index
        .checkpoint_matches(path, checkpoint, (generation.file_dev as u64, generation.file_ino as u64))
        .unwrap_or(false)
}

/// Recheck an index-provided checkpoint after the writer has opened the source. The binding's
/// indexed path always has a registered shared index; direct `SessionFile::open_with` callers
/// retain responsibility for the checkpoint they pass.
pub(crate) fn checkpoint_is_current(path: &Path, checkpoint: &crate::Checkpoint, file_id: (u64, u64)) -> Result<bool> {
    let shared = {
        let open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
        open.iter()
            .filter(|(root, _)| path.starts_with(root))
            .max_by_key(|(root, _)| root.components().count())
            .map(|(_, index)| index.clone())
    };
    let Some(shared) = shared else { return Ok(true) };
    shared.lock().unwrap_or_else(|e| e.into_inner()).checkpoint_matches(path, checkpoint, file_id)
}

/// The process's index of the sessions under `root` (opened on first use). An error means
/// the index can't be used now ("degraded": list by scanning the files instead).
pub fn shared(root: &Path) -> Result<Shared> {
    let mut open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((_, s)) = open.iter().find(|(r, _)| r == root) {
        return Ok(s.clone());
    }
    let s = Arc::new(Mutex::new(Index::open(root)?));
    open.push((root.to_path_buf(), s.clone()));
    Ok(s)
}

/// Close an idle cached index before its root is removed by an embedding owner.
/// Active users keep ownership: closing with any outstanding `Shared` fails.
/// Callers must stop work using this root before calling; later use may reopen it.
pub fn close_idle(root: &Path) -> Result<()> {
    let mut open = OPEN.lock().unwrap_or_else(|e| e.into_inner());
    let Some(position) = open.iter().position(|(path, _)| path == root) else { return Ok(()) };
    let (path, shared) = open.remove(position);
    // Weak owners can upgrade without taking OPEN's lock; try_unwrap makes the
    // ownership decision atomically instead of relying on a prior strong_count.
    let index = match Arc::try_unwrap(shared) {
        Ok(index) => index.into_inner().unwrap_or_else(|e| e.into_inner()),
        Err(shared) => {
            open.insert(position, (path, shared));
            anyhow::bail!("session index {} still has active owners", root.display());
        }
    };
    if let Err((conn, error)) = index.conn.close() {
        open.push((path, Arc::new(Mutex::new(Index { conn, ..index }))));
        return Err(error.into());
    }
    Ok(())
}

/// [`shared`], built from the session files on first use.
pub fn ready(root: &Path) -> Result<Shared> {
    let s = shared(root)?;
    s.lock().unwrap_or_else(|e| e.into_inner()).ensure_built()?;
    Ok(s)
}

/// What a reconcile did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Reconciled {
    /// session files seen
    pub files: usize,
    /// rows caught up or added
    pub updated: usize,
    /// indexed rows removed because their source vanished, became unsupported, or lost an ID collision
    pub removed: usize,
    /// files that could not be indexed (unreadable, no header)
    pub failed: usize,
    /// files whose session writer is currently rolling back; callers may retry later
    pub pending: usize,
    /// Files skipped because their session format version is unsupported.
    pub unsupported: Vec<String>,
}

/// Make the index agree with the session files: stat every file and its session lock (never parsed
/// when the source watermark, physical identity, and rollback revision match), catch up changed
/// rows, add files the index doesn't know, and drop rows whose file is gone. The index lock is
/// taken per file, so listings in this process keep working meanwhile.
pub fn reconcile(s: &Shared) -> Result<Reconciled> {
    let lock = || s.lock().unwrap_or_else(|e| e.into_inner());
    let (root, marks) = {
        let ix = lock();
        (ix.root.clone(), ix.watermarks()?)
    };
    let mut out = Reconciled::default();
    let mut on_disk = HashSet::new();
    let mut unsupported = BTreeSet::new();
    for f in session_files(&root) {
        out.files += 1;
        let key = norm(&f);
        on_disk.insert(key.clone());
        let source = match scan::source_generation(&f) {
            Ok(source) => source,
            Err(e) if e.to_string().contains(crate::ROLLBACK_IN_PROGRESS) => {
                out.pending += 1;
                continue;
            }
            Err(_) => {
                out.failed += 1;
                continue;
            }
        };
        let st = source.stamp;
        let rollback = source.rollback;
        if marks.get(&key).is_some_and(|&(len, m, dev, ino, lock_dev, lock_ino, lock_len)| {
            len == st.len as i64
                && m == st.mtime_ns as i64
                && dev == st.dev as i64
                && ino == st.ino as i64
                && rollback == (lock_dev, lock_ino, lock_len)
        }) {
            continue;
        }
        let result = { lock().update_with_change(&f, None) };
        match result {
            Ok(outcome) => {
                out.updated += outcome.updated;
                out.removed += outcome.removed;
            }
            Err(e) if e.to_string().contains(crate::UNSUPPORTED_VERSION) => {
                #[cfg(test)]
                unsupported_update_complete();
                if scan::source_generation(&f).is_ok_and(|current| current == source) {
                    unsupported.insert(f.to_string_lossy().into_owned());
                    if let Some(&expected) = marks.get(&key) {
                        let removed = lock().remove_path_if_watermark(&f, expected, Some(source))?;
                        out.removed += removed.unwrap_or(0);
                        // The filesystem and SQLite cannot share a transaction. If the path was
                        // replaced just after the generation check, immediately rebuild its row.
                        if removed.is_none() || scan::source_generation(&f).is_ok_and(|current| current != source) {
                            unsupported.remove(&f.to_string_lossy().into_owned());
                            out.removed -= removed.unwrap_or(0);
                            match lock().update_with_change(&f, None) {
                                Ok(outcome) => {
                                    out.updated += outcome.updated;
                                    out.removed += outcome.removed;
                                }
                                Err(error) if error.to_string().contains(crate::ROLLBACK_IN_PROGRESS) => {
                                    out.pending += 1;
                                }
                                Err(_) => out.failed += 1,
                            }
                        }
                    }
                } else {
                    // A valid replacement may have appeared after this scan's error. Retry it
                    // while preserving any newer row already committed by another reconciler.
                    match lock().update_with_change(&f, None) {
                        Ok(outcome) => {
                            out.updated += outcome.updated;
                            out.removed += outcome.removed;
                        }
                        Err(error) if error.to_string().contains(crate::ROLLBACK_IN_PROGRESS) => {
                            out.pending += 1;
                        }
                        Err(_) => out.failed += 1,
                    }
                }
            }
            Err(e) if e.to_string().contains(crate::ROLLBACK_IN_PROGRESS) => out.pending += 1,
            Err(_) => out.failed += 1,
        }
    }
    for path in marks.keys() {
        if !on_disk.contains(path) && !Path::new(path).exists() {
            #[cfg(test)]
            before_stale_delete();
            let source = Path::new(path);
            let removed = lock().remove_path_if_watermark(source, marks[path], None)?;
            out.removed += removed.unwrap_or(0);
            if removed.is_none() || source.exists() {
                // Recreated after inventory or deletion: catch up from the surviving row.
                out.removed -= removed.unwrap_or(0);
                match lock().update_with_change(source, None) {
                    Ok(outcome) => {
                        out.updated += outcome.updated;
                        out.removed += outcome.removed;
                    }
                    Err(error) if error.to_string().contains(crate::ROLLBACK_IN_PROGRESS) => out.pending += 1,
                    Err(_) => out.failed += 1,
                }
            }
        }
    }
    let mut ix = lock();
    ix.unsupported = unsupported;
    out.unsupported = ix.unsupported();
    kv_set(&ix.conn, "reconciled_at", now_ms())?;
    Ok(out)
}

/// Errors that must reach the caller rather than silently falling back to a directory scan.
pub fn must_report_error(error: &anyhow::Error) -> bool {
    let detail = format!("{error:#}");
    detail.contains(crate::UNSUPPORTED_VERSION)
        || detail.contains("cannot rebuild")
        || detail.contains("removing session index")
        || error.chain().any(|cause| {
            cause.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::PermissionDenied)
                || cause.downcast_ref::<rusqlite::Error>().is_some_and(|e| {
                    matches!(
                        e.sqlite_error_code(),
                        Some(rusqlite::ffi::ErrorCode::ReadOnly | rusqlite::ffi::ErrorCode::PermissionDenied)
                    )
                })
        })
}

/// The listing without a database (it can't be opened): every session file parsed, filtered
/// in memory, newest activity first. Slower; for the degraded mode only.
pub fn scan_list(root: &Path, q: &Query) -> Result<(Vec<Row>, i64)> {
    let (rows, total, _) = scan_list_with_unsupported(root, q)?;
    Ok((rows, total))
}

/// Scan without an index, retaining the paths skipped for an unsupported session version.
pub fn scan_list_with_unsupported(root: &Path, q: &Query) -> Result<(Vec<Row>, i64, Vec<String>)> {
    let mut rows = Vec::new();
    let mut unsupported = BTreeSet::new();
    for path in session_files(root) {
        match scan::parse_full(&path) {
            Ok(Some(row)) if q.matches(&row) => rows.push(row),
            Err(e) if e.to_string().contains(crate::UNSUPPORTED_VERSION) => {
                unsupported.insert(path.to_string_lossy().into_owned());
            }
            _ => {}
        }
    }
    rows.sort_by_key(|r| std::cmp::Reverse(r.updated_at));
    let total = rows.len() as i64;
    let rows =
        rows.into_iter().skip(q.offset.max(0) as usize).take(q.limit.map_or(usize::MAX, |l| l as usize)).collect();
    Ok((rows, total, unsupported.into_iter().collect()))
}

#[cfg(test)]
mod tests;
