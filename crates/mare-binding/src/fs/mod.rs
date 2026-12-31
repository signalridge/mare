//! `mare.fs`: read/write, stat, list, walk (gitignore-aware), glob.

use std::path::{Path, PathBuf};

mod dir;
mod error;
mod lua_api;
mod no_follow;
mod path_glob;
mod read;
mod stat;
#[cfg(all(test, unix))]
mod tests;
#[cfg(test)]
mod tests_portable;
mod text_bom;
mod watch;
mod write;

#[cfg(all(test, unix))]
pub(crate) use dir::list_dir_entries;
pub(crate) use dir::{ListDirOpts, list_dir_entries_checked, walk_builder};
pub use error::{FsErrorKind, FsFailure, FsResult};
pub use lua_api::{install, resolve_policy_path};
pub use no_follow::{normalize_lexical, open_dir_no_follow, open_no_follow, open_no_follow_beneath, opened_path};
#[cfg(any(test, feature = "test-support"))]
pub(crate) use path_glob::register_userdata;
#[cfg(any(test, debug_assertions))]
pub use read::testing;
pub(crate) use read::{
    MAX_SNIFF_BYTES, ReadWindowOpts, check_read_with_symlink, open_regular_nonblocking, read_window_file,
    resolve_policies_key,
};
pub use read::{read_capped, read_file_capped};
pub(crate) use stat::FileStat;
pub(crate) use text_bom::sniff;
pub use watch::{MAX_WATCHES_PER_CONN, active_watch_count, check_policy};
#[cfg(target_os = "linux")]
pub(crate) use write::open_beneath_fd;
pub use write::{Beneath, WriteOptions, write_file};
pub(crate) use write::{DirectorySyncPlan, capture_directory_sync_plan};
#[cfg(unix)]
pub(crate) use write::{open_parent_dir_from_root, openat_nofollow, process_umask};
pub(crate) use write::{stale_missing_err, verify_file_sha256};

pub fn resolve_path(cwd: &Path, p: &str) -> PathBuf {
    resolve(cwd, p)
}

pub(super) fn resolve(cwd: &Path, p: &str) -> PathBuf {
    crate::realpath::expand(p, cwd)
}
