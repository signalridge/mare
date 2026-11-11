//! Session storage: append-only JSONL. Every entry is one JSON object per line.
//! The tree structure (id / parent) is interpreted by the `session` plugin; the store
//! guarantees durable appends and *strict* reads (SPEC §3.6 part four):
//!
//! * a trailing entry without '\n' is a torn write: readers ignore it, the writer truncates it
//!   before its next append (dsh `storage.ts`);
//! * a '\n'-terminated line that does not parse is corruption: the file is never opened for
//!   writing, migrated or rewritten (pi_agent_rust refuses appends; we don't skip like pi);
//! * readers take no lock: they freeze the end offset when they start and read only complete
//!   lines up to it (Codex `reverse_jsonl_scanner.rs`), with a stat before and after;
//! * one writer, holding a non-blocking flock on the sibling `<session>.lock`, re-checked
//!   against the inode at that path after locking (dsh `lease.ts`); within one process a
//!   session is open at most once (an in-process registry).
//!
//! Layout: `lock` (the writer's lock and private files), `stable` (stat-checked lock-free
//! reads), `validate` (strict line scans), `format` (version and migration chain), `entries`
//! (readers), `session_file` (the writer), `files` (a session's files, listing, deletion) and
//! `migrate` (in-place upgrade).

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;

pub mod index;
pub mod reverse;

mod entries;
mod files;
mod format;
mod lock;
mod migrate;
mod session_file;
mod stable;
mod validate;

pub use entries::{
    check_file, read_entries, read_entries_lenient, read_entries_lenient_stable, read_entries_stable, read_header,
};
pub use files::{SessionInfo, cwd_slug, delete_session, list_sessions, session_files};
pub use format::CURRENT_VERSION;
pub use lock::{LockGuard, file_identity, lock_path, lock_session, private_dir, sync_dir};
pub use migrate::migrate;
pub use session_file::SessionFile;
pub use stable::{FileStamp, STABLE_READ_TRIES, stable_read, stamp};
pub(crate) use validate::parse_line;
pub use validate::{Checkpoint, OpenStats};

/// Error marker for a session file locked by another process (SPEC §3.6: one writer per
/// session). Frontends offer "fork into a new session" or "read-only view".
pub const LOCKED: &str = "session locked by another process";

/// Error marker for a second open of a session this process already has open (SPEC §3.6 part
/// four: in-process registry — the second open is refused, never interleaved).
pub const OPEN_HERE: &str = "session is already open in this process";

/// Error marker for a session file with a '\n'-terminated line that does not parse (SPEC
/// §3.6). The file is left byte-for-byte untouched.
pub const CORRUPT: &str = "session file is corrupt";

/// Error marker for resuming a session whose file no longer exists (never re-created empty).
pub const NOT_FOUND: &str = "session file not found";

/// Tests that fork child processes and tests that assert on flock state must not overlap: a
/// forked child holds copies of every fd (close-on-exec only closes them at exec).
#[cfg(test)]
pub(crate) static FORK_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests;

#[cfg(test)]
mod migrate_fast_path {
    #[test]
    fn current_version_is_not_parsed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("s.jsonl");
        // header says current version; the rest isn't even JSON — must not be read
        let mut body = format!("{{\"type\":\"session\",\"version\":{}}}\n", super::CURRENT_VERSION);
        body.push_str("not json at all\n");
        std::fs::write(&p, &body).unwrap();
        assert!(!super::migrate(&p).unwrap());
        assert_eq!(std::fs::read_to_string(&p).unwrap(), body, "file untouched");
    }
}
