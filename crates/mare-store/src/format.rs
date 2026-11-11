//! The session format: current version, the header's version and the migration chain applied
//! to entries in memory.

use super::*;

/// Current session format version (written in the header by the session plugin).
pub const CURRENT_VERSION: u64 = 2;

type Migration = fn(&mut Vec<Value>);

/// Migration chain: `MIGRATIONS[i]` upgrades version `i + 1` to `i + 2`.
const MIGRATIONS: &[Migration] = &[
    // v1 → v2: same entry layout; the header gains an explicit version.
    |_entries| {},
];

pub(crate) fn header_version(entries: &[Value]) -> u64 {
    entries
        .first()
        .filter(|h| h.get("type").and_then(|t| t.as_str()) == Some("session"))
        .and_then(|h| h.get("version").and_then(|v| v.as_u64()))
        .unwrap_or(1)
}

pub(crate) fn migrate_entries(entries: &mut Vec<Value>) -> u64 {
    let from = header_version(entries);
    if from < CURRENT_VERSION {
        for m in &MIGRATIONS[(from as usize - 1).min(MIGRATIONS.len())..] {
            m(entries);
        }
        if let Some(h) = entries.first_mut().filter(|h| h.get("type").and_then(|t| t.as_str()) == Some("session")) {
            h["version"] = Value::from(CURRENT_VERSION);
        }
    }
    from
}
