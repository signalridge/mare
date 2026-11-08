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
