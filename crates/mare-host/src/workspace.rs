//! Workspace identity and trust/config state (BD-0c / SPEC §5.13.1).

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};

use anyhow::Result;

/// Canonical workspace identity (SPEC §5.13.1, `batch-2/fable-v2.md:514`).
/// `env_id` is always `"local"` in single-machine deployments.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct WorkspaceId {
    pub env_id: &'static str,
    pub cwd: PathBuf,
}

impl WorkspaceId {
    pub const LOCAL_ENV_ID: &'static str = "local";

    /// Build a canonical local [`WorkspaceId`] by resolving symlinks when possible.
    pub fn local(cwd: impl AsRef<Path>) -> Self {
        let cwd = cwd.as_ref();
        let canonical = dunce::canonicalize(cwd).unwrap_or_else(|_| dunce::simplified(cwd).to_path_buf());
        Self { env_id: Self::LOCAL_ENV_ID, cwd: canonical }
    }
}

/// Per-workspace trust and effective config snapshot held by a [`crate::Host`] (and shared by
/// `WorkspaceRegistry` in BD12).
pub struct WorkspaceState {
    pub id: WorkspaceId,
    pub root: PathBuf,
    pub trusted: Cell<bool>,
    pub config_snapshot: RefCell<serde_json::Value>,
}

impl WorkspaceState {
    pub fn new(cwd: PathBuf, trusted: bool, config_snapshot: serde_json::Value) -> Self {
        let id = WorkspaceId::local(&cwd);
        Self { id, root: cwd, trusted: Cell::new(trusted), config_snapshot: RefCell::new(config_snapshot) }
    }

    pub fn id(&self) -> &WorkspaceId {
        &self.id
    }

    pub fn is_trusted(&self) -> bool {
        self.trusted.get()
    }

    pub fn set_trusted(&self, trusted: bool) {
        self.trusted.set(trusted);
    }

    pub fn update_config(&self, config: serde_json::Value) {
        *self.config_snapshot.borrow_mut() = config;
    }

    pub fn trust_decision(&self) -> Option<bool> {
        mare_config::trust::decision(&self.root)
    }

    pub fn save_trust(&self, trusted: bool) -> Result<()> {
        mare_config::trust::set(&self.root, trusted)
    }

    pub fn summarize_resources(&self) -> Vec<(&'static str, usize)> {
        mare_config::trust::summarize(&self.root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let p = std::env::temp_dir().join(format!(
                "mare-ws-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
            ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn workspace_id_always_uses_local_env_id_and_canonicalizes_cwd() {
        let dir = TempDir::new();
        let real = dir.path().join("real");
        std::fs::create_dir_all(&real).unwrap();

        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let id_real = WorkspaceId::local(&real);
            let id_link = WorkspaceId::local(&link);
            assert_eq!(id_real.env_id, "local");
            assert_eq!(id_real, id_link, "symlink and target must resolve to the same WorkspaceId");
        }

        #[cfg(not(unix))]
        {
            let id = WorkspaceId::local(&real);
            assert_eq!(id.env_id, "local");
        }

        // Nonexistent child path falls back via dunce::simplified without panicking.
        let missing = dir.path().join("does-not-exist-yet");
        let id_missing = WorkspaceId::local(&missing);
        assert_eq!(id_missing.env_id, "local");
        assert_eq!(id_missing.cwd, dunce::simplified(&missing));
    }

    #[test]
    fn workspace_state_tracks_trust_and_config_snapshot() {
        let dir = TempDir::new();
        let ws = WorkspaceState::new(dir.path().to_path_buf(), false, serde_json::json!({"a": 1}));
        assert_eq!(ws.id().env_id, "local");
        assert!(!ws.is_trusted());
        ws.set_trusted(true);
        assert!(ws.is_trusted());
        ws.update_config(serde_json::json!({"a": 2}));
        assert_eq!(*ws.config_snapshot.borrow(), serde_json::json!({"a": 2}));
    }
}
