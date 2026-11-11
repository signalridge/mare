//! In-place format migration for writers holding the lock (backup, temp file, durable rename).

use super::*;
use crate::entries::parse_lines;
use crate::files::{backup_path, backups};
use crate::format::{header_version, migrate_entries};

/// Upgrade an old-format session in place, for writers holding the lock (SPEC §3.6 part four):
/// keep the original as `<session>.v<N>.bak` (only the latest backup is kept), write the migrated
/// entries to a temp file, fsync, rename over the session, fsync the directory. Returns whether
/// the file was migrated. Read-only access never migrates (old formats upgrade in memory).
pub fn migrate(path: &Path) -> Result<bool> {
    // fast path: only a session header with an older version migrates
    match read_header(path) {
        Some(h)
            if h.get("type").and_then(Value::as_str) == Some("session")
                && header_version(std::slice::from_ref(&h)) < CURRENT_VERSION => {}
        _ => return Ok(false),
    }
    let mut entries = parse_lines(path)?;
    let from = migrate_entries(&mut entries);
    if from >= CURRENT_VERSION {
        return Ok(false);
    }
    for old in backups(path) {
        let _ = std::fs::remove_file(old);
    }
    std::fs::copy(path, backup_path(path, from)).with_context(|| format!("backing up {}", path.display()))?;
    let tmp = path.with_extension(format!("jsonl.tmp-{}", std::process::id()));
    let written = (|| -> Result<()> {
        let mut f = File::create(&tmp)?;
        for e in &entries {
            let mut line = serde_json::to_string(e)?;
            line.push('\n');
            f.write_all(line.as_bytes())?;
        }
        f.sync_all()?;
        parse_lines(&tmp)?; // the replacement must read back before it replaces anything
        mare_shared::paths::replace_durable(&tmp, path)?;
        Ok(())
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written?;
    Ok(true)
}
