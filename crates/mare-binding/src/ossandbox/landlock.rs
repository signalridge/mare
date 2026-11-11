//! Linux Landlock: the ABI probe and a policy's grants.

use std::path::PathBuf;

use super::Policy;
use super::level::Level;
use super::roots::{passthrough_dirs, temp_roots};

#[cfg(target_os = "linux")]
pub(super) fn landlock_abi() -> Option<i64> {
    // landlock_create_ruleset(NULL, 0, LANDLOCK_CREATE_RULESET_VERSION) → ABI version
    let v = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, std::ptr::null::<u8>(), 0usize, 1u32) };
    (v >= 1).then_some(v)
}
#[cfg(all(unix, not(target_os = "linux")))]
pub(super) fn landlock_abi() -> Option<i64> {
    None
}

impl Policy {
    /// Landlock grants: read everywhere (or only the allowed roots under restricted reads,
    /// [`crate::read_mask::landlock_grants`]), write `/dev/null` (+ `/tmp` and the roots under
    /// workspace-write).
    pub fn landlock_grants(&self) -> crate::read_mask::LandlockGrants {
        let mut rw: Vec<PathBuf> = vec!["/dev/null".into()];
        if self.level == Level::WorkspaceWrite {
            // the same temp roots every other backend grants (/tmp, temp_dir, $TMPDIR)
            rw.extend(temp_roots());
            rw.extend(self.workspace_roots());
        }
        rw.extend(passthrough_dirs());
        crate::read_mask::landlock_grants(self, rw)
    }
}
