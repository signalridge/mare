//! Well-known directories. XDG-style on every platform (like pi / neovim):
//! config `~/.config/mare`, state `~/.local/state/mare`, data `~/.local/share/mare`.

use std::path::PathBuf;

fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

fn env_dir(var: &str, fallback: &[&str]) -> PathBuf {
    if let Ok(v) = std::env::var(var)
        && !v.is_empty()
    {
        return PathBuf::from(v).join("mare");
    }
    let mut p = home();
    for seg in fallback {
        p.push(seg);
    }
    p.push("mare");
    p
}

/// `MARE_HOME` overrides everything (used by tests): config/state/data become subdirs.
fn mare_home() -> Option<PathBuf> {
    std::env::var("MARE_HOME").ok().filter(|s| !s.is_empty()).map(PathBuf::from)
}

pub fn config_dir() -> PathBuf {
    mare_home().map(|h| h.join("config")).unwrap_or_else(|| env_dir("XDG_CONFIG_HOME", &[".config"]))
}

pub fn state_dir() -> PathBuf {
    mare_home().map(|h| h.join("state")).unwrap_or_else(|| env_dir("XDG_STATE_HOME", &[".local", "state"]))
}

pub fn data_dir() -> PathBuf {
    mare_home().map(|h| h.join("data")).unwrap_or_else(|| env_dir("XDG_DATA_HOME", &[".local", "share"]))
}

pub fn cache_dir() -> PathBuf {
    mare_home().map(|h| h.join("cache")).unwrap_or_else(|| env_dir("XDG_CACHE_HOME", &[".cache"]))
}

pub fn auth_file() -> PathBuf {
    config_dir().join("auth.json")
}

pub fn lock_file() -> PathBuf {
    config_dir().join("mare-lock.json")
}

pub fn packages_dir() -> PathBuf {
    data_dir().join("packages")
}

pub fn sessions_dir() -> PathBuf {
    state_dir().join("sessions")
}

/// Session index read by `/resume` (one line per session update; see mare-store::index).
pub fn session_index_file() -> PathBuf {
    data_dir().join("sessions").join("index.jsonl")
}

pub fn trust_file() -> PathBuf {
    state_dir().join("trust.json")
}

pub fn log_dir() -> PathBuf {
    state_dir().join("log")
}

pub fn user_plugins_dir() -> PathBuf {
    config_dir().join("plugins")
}

/// Expand a leading `~/`.
pub fn expand(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        return home().join(rest);
    }
    if p == "~" {
        return home();
    }
    PathBuf::from(p)
}

/// `rename(from, to)` that tolerates Windows' "file in use" errors (SPEC §2.2): an open file
/// (an editor, an indexer, antivirus) blocks replacing it for a moment, so the temp-file +
/// rename writes retry for up to ~1 s. Unix renames are atomic and never retried.
/// Durable file replacement (SPEC §3.6; dsh, Kimi): `tmp` must already be written and
/// fsynced; rename it over `to` (retrying Windows sharing violations), then fsync the directory
/// so the rename itself survives a crash (Unix; Windows has no directory fsync).
pub fn replace_durable(tmp: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    rename_retry(tmp, to)?;
    #[cfg(unix)]
    if let Some(dir) = to.parent() {
        let dir = if dir.as_os_str().is_empty() { std::path::Path::new(".") } else { dir };
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

pub fn rename_retry(from: &std::path::Path, to: &std::path::Path) -> std::io::Result<()> {
    let mut delay = 10u64;
    let mut waited = 0u64;
    loop {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            // ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32), ERROR_LOCK_VIOLATION (33)
            Err(e) if cfg!(windows) && matches!(e.raw_os_error(), Some(5 | 32 | 33)) && waited < 1000 => {
                std::thread::sleep(std::time::Duration::from_millis(delay));
                waited += delay;
                delay = (delay * 2).min(200);
            }
            Err(e) => return Err(e),
        }
    }
}
