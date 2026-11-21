//! Shared reader for the versioned runtime choices in `state.json`.

use std::path::Path;

use serde_json::{Map, Value};

/// `state.json` v1 stores the runtime choices alongside this reserved metadata field.
pub const VERSION: u64 = 1;

/// A missing file has no choices. Any existing file must be a supported versioned object.
pub fn read(path: &Path) -> Result<Option<Map<String, Value>>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let mut raw = match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(raw)) => raw,
        Ok(_) => return Err(format!("{} is corrupt (not a JSON object)", path.display())),
        Err(e) => return Err(format!("{} is corrupt (not valid JSON: {e})", path.display())),
    };
    let Some(version) = raw.get("version").and_then(Value::as_u64) else {
        return Err(format!("{} is corrupt (missing or invalid version)", path.display()));
    };
    if version != VERSION {
        return Err(format!("{} is corrupt (unsupported version {version})", path.display()));
    }
    raw.remove("version");
    Ok(Some(raw))
}
