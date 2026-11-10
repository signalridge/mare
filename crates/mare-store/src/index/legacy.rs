//! The JSONL index this database replaces (`index.jsonl`, one line per update, the last line
//! per id winning): read once on the first run after the upgrade for its order (`seq`) and its
//! resume checkpoints, then renamed to `index.jsonl.migrated`.

use std::collections::HashMap;
use std::path::Path;

use serde_json::Value;

/// What the old index knew.
#[derive(Default)]
pub struct Legacy {
    /// live sessions, oldest first: (normalized path, `updated` in ms)
    pub order: Vec<(String, i64)>,
    /// normalized session path → (len, mtime_ns)
    pub checkpoints: HashMap<String, (i64, i64)>,
}

/// Read one old index file (torn or malformed lines skipped).
pub fn read(index: &Path, into: &mut Legacy) {
    let Ok(data) = std::fs::read(index) else { return };
    let mut by_id: HashMap<String, (usize, Value)> = HashMap::new();
    let lines = data.split(|&b| b == b'\n').filter(|l| !l.is_empty());
    for (i, v) in lines.filter_map(|l| serde_json::from_slice::<Value>(l).ok()).enumerate() {
        if let Some(p) = v.get("checkpoint").and_then(Value::as_str) {
            let len = v.get("len").and_then(Value::as_i64).unwrap_or(0);
            let mtime = v.get("mtime_ns").and_then(Value::as_i64).unwrap_or(0);
            into.checkpoints.insert(super::scan::norm(Path::new(p)), (len, mtime));
        } else if let Some(id) = v.get("id").and_then(Value::as_str) {
            by_id.insert(id.to_string(), (i, v));
        }
    }
    // the old order: by `seq`; lines without one (older indexes) below, by `updated`; ties by
    // line order
    let mut live: Vec<(usize, Value)> =
        by_id.into_values().filter(|(_, v)| !v.get("deleted").and_then(Value::as_bool).unwrap_or(false)).collect();
    let key = |v: &Value| match v.get("seq").and_then(Value::as_u64) {
        Some(s) => (1u8, s as f64),
        None => (0u8, v.get("updated").and_then(Value::as_f64).unwrap_or(0.0)),
    };
    live.sort_by(|a, b| {
        let (ka, kb) = (key(&a.1), key(&b.1));
        ka.0.cmp(&kb.0).then(ka.1.total_cmp(&kb.1)).then(a.0.cmp(&b.0))
    });
    for (_, v) in live {
        if let Some(p) = v.get("path").and_then(Value::as_str) {
            let updated = v.get("updated").and_then(Value::as_f64).unwrap_or(0.0) as i64;
            let p = super::scan::norm(Path::new(p));
            into.order.retain(|(q, _)| *q != p);
            into.order.push((p, updated));
        }
    }
}

/// Rename an imported index out of the way (and drop its lock / seq sidecars).
pub fn retire(index: &Path) {
    let sibling = |ext: &str| {
        let mut p = index.as_os_str().to_owned();
        p.push(ext);
        std::path::PathBuf::from(p)
    };
    let _ = std::fs::rename(index, sibling(".migrated"));
    for ext in [".lock", ".seq"] {
        let _ = std::fs::remove_file(sibling(ext));
    }
}
