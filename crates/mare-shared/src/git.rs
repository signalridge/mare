//! Filesystem-only discovery of Git worktree markers.

use std::io::Read;
use std::path::{Path, PathBuf};

/// What a directory's `.git` entry means to Git's upward discovery (setup.c
/// `setup_git_directory_gently_1`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Marker {
    /// No `.git`, or one discovery passes over: a directory that is not a Git directory (an empty
    /// mount point), something neither a file nor a directory, or one that cannot be stat'ed.
    Skip,
    /// A valid repository: its (worktree-specific) Git directory.
    Found(PathBuf),
    /// A regular `.git` file that is not a gitfile naming a valid Git directory: Git stops here
    /// (`GIT_DIR_INVALID_GITFILE`, "not a git repository") instead of looking further up.
    Stop,
}

/// Return a worktree's validated Git directory, without consulting Git environment overrides.
pub fn git_dir(root: &Path) -> Option<PathBuf> {
    git_dir_checked(root, |_| true)
}

/// Like [`git_dir`], but check every path before accessing it (for sandboxed callers).
pub fn git_dir_checked(root: &Path, can_read: impl FnMut(&Path) -> bool) -> Option<PathBuf> {
    match marker_checked(root, can_read) {
        Marker::Found(dir) => Some(dir),
        Marker::Skip | Marker::Stop => None,
    }
}

/// The meaning of `root/.git` for discovery, without consulting Git environment overrides.
pub fn marker(root: &Path) -> Marker {
    marker_checked(root, |_| true)
}

/// Whether `dir/.git` is there at all (or cannot be told apart from missing): the guard for code
/// that must not replace or delete a directory holding any `.git` entry, valid or not.
pub fn marker_present(dir: &Path) -> bool {
    !matches!(std::fs::symlink_metadata(dir.join(".git")), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// Like [`marker`], but check every path before accessing it (for sandboxed callers).
pub fn marker_checked(root: &Path, mut can_read: impl FnMut(&Path) -> bool) -> Marker {
    let marker = root.join(".git");
    if !can_read(&marker) {
        return Marker::Skip;
    }
    let Ok(meta) = std::fs::metadata(&marker) else { return Marker::Skip };
    if meta.is_dir() {
        return if is_git_directory(&marker, &mut can_read) { Marker::Found(marker) } else { Marker::Skip };
    }
    if !meta.is_file() {
        return Marker::Skip;
    }
    // a regular file: a gitfile naming a valid Git directory, or the end of the walk
    let named = (meta.len() <= 1 << 20).then(|| read(&marker, 1 << 20)).flatten().and_then(|bytes| {
        let name = trim_newlines(bytes.strip_prefix(b"gitdir: ")?);
        if name.is_empty() { None } else { path(name).map(|p| root.join(p)) }
    });
    match named {
        Some(gitdir) if is_git_directory(&gitdir, &mut can_read) => Marker::Found(gitdir),
        _ => Marker::Stop,
    }
}

fn read(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path).ok()?.take(limit + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

fn path(bytes: &[u8]) -> Option<PathBuf> {
    if bytes.contains(&0) {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        Some(PathBuf::from(std::str::from_utf8(bytes).ok()?))
    }
}

fn trim_newlines(mut bytes: &[u8]) -> &[u8] {
    while bytes.last().is_some_and(|c| *c == b'\n' || *c == b'\r') {
        bytes = &bytes[..bytes.len() - 1];
    }
    bytes
}

/// Git setup.c `is_git_directory`: a valid HEAD in the worktree-specific directory, then `objects`
/// and `refs` in its common directory (named by a worktree's relative `commondir` file).
fn is_git_directory(gitdir: &Path, can_read: &mut impl FnMut(&Path) -> bool) -> bool {
    is_git_directory_inner(gitdir, can_read).is_some()
}

fn common_git_dir(gitdir: &Path, can_read: &mut impl FnMut(&Path) -> bool) -> Option<PathBuf> {
    let common_file = gitdir.join("commondir");
    if !can_read(&common_file) {
        return None;
    }
    if common_file.exists() {
        if !common_file.is_file() {
            return None;
        }
        let bytes = read(&common_file, 1 << 20)?;
        let name = trim_newlines(&bytes);
        if name.is_empty() {
            return None;
        }
        Some(gitdir.join(path(name)?))
    } else {
        Some(gitdir.to_path_buf())
    }
}

fn is_git_directory_inner(gitdir: &Path, can_read: &mut impl FnMut(&Path) -> bool) -> Option<()> {
    let head = gitdir.join("HEAD");
    if !can_read(&head) {
        return None;
    }
    let head_meta = std::fs::symlink_metadata(&head).ok()?;
    let valid_head = if head_meta.file_type().is_symlink() {
        std::fs::read_link(&head).ok()?.to_string_lossy().starts_with("refs/")
    } else if head_meta.is_file() {
        let mut content = Vec::new();
        std::fs::File::open(&head).ok()?.take(255).read_to_end(&mut content).ok()?;
        let symbolic = content.strip_prefix(b"ref:").is_some_and(|s| {
            let s = s.iter().position(|c| !c.is_ascii_whitespace()).map_or(&s[s.len()..], |i| &s[i..]);
            s.starts_with(b"refs/")
        });
        symbolic || content.len() >= 40 && content[..40].iter().all(u8::is_ascii_hexdigit)
    } else {
        false
    };
    if !valid_head {
        return None;
    }
    let common = common_git_dir(gitdir, can_read)?;
    let objects = common.join("objects");
    let refs = common.join("refs");
    (can_read(&objects) && objects.join(".").is_dir() && can_read(&refs) && refs.join(".").is_dir()).then_some(())
}

/// The nearest containing worktree, as Git discovers it: an invalid `.git` directory is passed
/// over, an invalid `.git` file ends the walk with no repository ([`Marker::Stop`]).
pub fn git_root(cwd: &Path) -> Option<PathBuf> {
    for dir in cwd.ancestors() {
        match marker(dir) {
            Marker::Found(_) => return Some(dir.to_path_buf()),
            Marker::Stop => return None,
            Marker::Skip => {}
        }
    }
    None
}

enum HeadState {
    Branch(String),
    Detached(String),
}

impl HeadState {
    fn into_display(self) -> String {
        match self {
            Self::Branch(b) | Self::Detached(b) => b,
        }
    }
}

/// Synchronously read the current branch name (or 7-character detached HEAD commit prefix) for the
/// nearest validated Git worktree containing `root`, without consulting Git environment overrides.
/// Uses pure filesystem reads for files-backend repos and falls back to a reftable-aware `git`
/// query when `HEAD` is the reftable compatibility stub (`ref: refs/heads/.invalid`).
pub fn git_branch(root: &Path) -> Option<String> {
    git_branch_checked(root, |_| true)
}

/// Synchronously read the current symbolic branch name for the nearest validated Git worktree
/// containing `root`, returning `None` when detached or not a repository.
pub fn git_symbolic_branch(root: &Path) -> Option<String> {
    match resolve_head_state(root, |_| true, run_git_head_query)? {
        HeadState::Branch(b) => Some(b),
        HeadState::Detached(_) => None,
    }
}

/// Like [`git_branch`], but check every path before accessing it (for sandboxed callers).
pub fn git_branch_checked(root: &Path, can_read: impl FnMut(&Path) -> bool) -> Option<String> {
    git_branch_checked_with_runner(root, can_read, run_git_head_query)
}

/// Like [`git_branch_checked`], using caller-supplied `run_git` for reftable HEAD queries so
/// sandboxed callers can confine the `git` subprocess under the caller's read policy.
pub fn git_branch_checked_with_runner(
    root: &Path,
    can_read: impl FnMut(&Path) -> bool,
    run_git: impl FnMut(&Path, &[&str]) -> Option<String>,
) -> Option<String> {
    resolve_head_state(root, can_read, run_git).map(HeadState::into_display)
}

fn resolve_head_state(
    root: &Path,
    mut can_read: impl FnMut(&Path) -> bool,
    mut run_git: impl FnMut(&Path, &[&str]) -> Option<String>,
) -> Option<HeadState> {
    for dir in root.ancestors() {
        match marker_checked(dir, &mut can_read) {
            Marker::Found(gitdir) => return read_head_branch(&gitdir, &mut can_read, &mut run_git),
            Marker::Stop => return None,
            Marker::Skip => {}
        }
    }
    None
}

const REFTABLE_STUB_BRANCH: &str = ".invalid";

/// Environment variables removed before invoking `git` on an explicit `--git-dir` so inherited
/// repository or config overrides cannot hijack the query.
pub const GIT_ENV_OVERRIDES: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_PREFIX",
    "GIT_NAMESPACE",
    "GIT_SUPER_PREFIX",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
];

#[cfg_attr(not(windows), allow(dead_code))]
const CREATE_NO_WINDOW_FLAG: u32 = 0x0800_0000;

trait GitCommandTarget {
    fn clear_git_env(&mut self, key: &str);
    fn push_git_head_args(&mut self, gitdir: &Path, args: &[&str]);
    fn apply_creation_flags(&mut self, flags: u32);
}

impl GitCommandTarget for std::process::Command {
    fn clear_git_env(&mut self, key: &str) {
        self.env_remove(key);
    }

    fn push_git_head_args(&mut self, gitdir: &Path, args: &[&str]) {
        self.arg("--no-optional-locks").arg("--git-dir").arg(gitdir).args(args);
    }

    fn apply_creation_flags(&mut self, flags: u32) {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
            debug_assert_eq!(flags, CREATE_NO_WINDOW);
            self.creation_flags(flags);
        }
        #[cfg(not(windows))]
        let _ = flags;
    }
}

fn populate_git_head_query_command(target: &mut impl GitCommandTarget, gitdir: &Path, args: &[&str]) {
    for key in GIT_ENV_OVERRIDES {
        target.clear_git_env(key);
    }
    target.push_git_head_args(gitdir, args);
    target.apply_creation_flags(CREATE_NO_WINDOW_FLAG);
}

/// Run a read-only `git --no-optional-locks --git-dir <gitdir> <args...>` query without
/// consulting inherited Git environment overrides.
pub fn run_git_head_query(gitdir: &Path, args: &[&str]) -> Option<String> {
    let mut cmd = std::process::Command::new("git");
    populate_git_head_query_command(&mut cmd, gitdir, args);
    let out = cmd.output().ok()?;
    parse_git_head_output(&out)
}

/// Extract the trimmed stdout of a successful `git` HEAD query (`symbolic-ref` / `rev-parse`).
pub fn parse_git_head_output(out: &std::process::Output) -> Option<String> {
    if !out.status.success() {
        return None;
    }
    let text = std::str::from_utf8(&out.stdout).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

fn check_reftable_dir_readable(reftable_dir: &Path, can_read: &mut impl FnMut(&Path) -> bool) -> bool {
    if !can_read(reftable_dir) || !can_read(&reftable_dir.join("tables.list")) {
        return false;
    }
    if let Ok(entries) = std::fs::read_dir(reftable_dir) {
        for entry in entries.flatten() {
            if !can_read(&entry.path()) {
                return false;
            }
        }
    }
    true
}

fn read_reftable_head(
    gitdir: &Path,
    can_read: &mut impl FnMut(&Path) -> bool,
    run_git: &mut impl FnMut(&Path, &[&str]) -> Option<String>,
) -> Option<HeadState> {
    let common = common_git_dir(gitdir, can_read)?;
    if !check_reftable_dir_readable(&gitdir.join("reftable"), can_read) {
        return None;
    }
    if !can_read(&common.join("config")) {
        return None;
    }
    let worktree_cfg = gitdir.join("config.worktree");
    if worktree_cfg.exists() && !can_read(&worktree_cfg) {
        return None;
    }
    if common != gitdir {
        if !check_reftable_dir_readable(&common.join("reftable"), can_read) {
            return None;
        }
        let wt_local_cfg = gitdir.join("config");
        if wt_local_cfg.exists() && !can_read(&wt_local_cfg) {
            return None;
        }
    }
    if let Some(sym) = run_git(gitdir, &["symbolic-ref", "--quiet", "HEAD"]) {
        let branch = sym.strip_prefix("refs/heads/")?.split_ascii_whitespace().next()?;
        if !branch.is_empty() && branch != REFTABLE_STUB_BRANCH {
            return Some(HeadState::Branch(branch.to_string()));
        }
        return None;
    }
    let oid = run_git(gitdir, &["rev-parse", "--verify", "--quiet", "HEAD"])?;
    if oid.len() >= 7 && oid.as_bytes()[..7].iter().all(u8::is_ascii_hexdigit) {
        return Some(HeadState::Detached(oid[..7].to_string()));
    }
    None
}

fn read_head_branch(
    gitdir: &Path,
    can_read: &mut impl FnMut(&Path) -> bool,
    run_git: &mut impl FnMut(&Path, &[&str]) -> Option<String>,
) -> Option<HeadState> {
    let head = gitdir.join("HEAD");
    if !can_read(&head) {
        return None;
    }
    let meta = std::fs::symlink_metadata(&head).ok()?;
    if meta.file_type().is_symlink() {
        let target = std::fs::read_link(&head).ok()?;
        let text = target.to_string_lossy();
        let branch = text.strip_prefix("refs/heads/")?.split_ascii_whitespace().next()?;
        if branch == REFTABLE_STUB_BRANCH {
            return read_reftable_head(gitdir, can_read, run_git);
        }
        return (!branch.is_empty()).then(|| HeadState::Branch(branch.to_string()));
    }
    if !meta.is_file() {
        return None;
    }
    let mut content = Vec::new();
    std::fs::File::open(&head).ok()?.take(1024).read_to_end(&mut content).ok()?;
    match parse_head_content(&content) {
        Some(HeadState::Branch(ref branch)) if branch == REFTABLE_STUB_BRANCH => {
            read_reftable_head(gitdir, can_read, run_git)
        }
        other => other,
    }
}

fn parse_head_content(bytes: &[u8]) -> Option<HeadState> {
    let text = String::from_utf8_lossy(bytes);
    if let Some(rest) = text.strip_prefix("ref:") {
        let target = rest.trim_start_matches(|c: char| c.is_ascii_whitespace());
        let branch = target.strip_prefix("refs/heads/")?.split_ascii_whitespace().next()?;
        return (!branch.is_empty()).then(|| HeadState::Branch(branch.to_string()));
    }
    let trimmed = text.trim();
    if trimmed.len() >= 7 && trimmed.as_bytes()[..7].iter().all(u8::is_ascii_hexdigit) {
        return Some(HeadState::Detached(trimmed[..7].to_string()));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_git_dir(root: &Path, head: &str) {
        let git = root.join(".git");
        std::fs::create_dir_all(git.join("objects")).unwrap();
        std::fs::create_dir_all(git.join("refs")).unwrap();
        std::fs::write(git.join("HEAD"), head).unwrap();
    }

    #[test]
    fn git_branch_reads_symbolic_detached_nested_and_stopped_markers() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(git_branch(dir.path()), None);

        let repo = dir.path().join("repo");
        let nested = repo.join("a/b");
        std::fs::create_dir_all(&nested).unwrap();
        make_git_dir(&repo, "ref: refs/heads/feat/sync-branch\n");
        assert_eq!(git_branch(&repo).as_deref(), Some("feat/sync-branch"));
        assert_eq!(git_branch(&nested).as_deref(), Some("feat/sync-branch"));

        // Detached HEAD returns the 7-character commit prefix.
        std::fs::write(repo.join(".git/HEAD"), "0123456789abcdef0123456789abcdef01234567\n").unwrap();
        assert_eq!(git_branch(&nested).as_deref(), Some("0123456"));

        // An invalid `.git` file stops upward discovery before reaching the outer repo.
        let blocked = repo.join("blocked/sub");
        std::fs::create_dir_all(&blocked).unwrap();
        std::fs::write(repo.join("blocked/.git"), "not a gitfile\n").unwrap();
        assert_eq!(git_branch(&blocked), None);

        // `can_read` returning false prevents reading HEAD.
        assert_eq!(git_branch_checked(&repo, |p| !p.ends_with("HEAD")), None);
    }

    #[cfg(unix)]
    #[test]
    fn git_branch_reads_symlink_head() {
        let dir = tempfile::tempdir().unwrap();
        let git = dir.path().join(".git");
        std::fs::create_dir_all(git.join("objects")).unwrap();
        std::fs::create_dir_all(git.join("refs")).unwrap();
        std::os::unix::fs::symlink("refs/heads/trunk", git.join("HEAD")).unwrap();
        assert_eq!(git_branch(dir.path()).as_deref(), Some("trunk"));
    }

    #[test]
    fn reftable_resolves_symbolic_branch_detached_head_and_linked_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("rt");
        let init = std::process::Command::new("git")
            .args(["init", "-q", "--ref-format=reftable", "-b", "feat/reftable"])
            .arg(&repo)
            .output();
        let Ok(init) = init else { return };
        if !init.status.success() {
            // Older git without --ref-format=reftable
            return;
        }
        assert_eq!(git_branch(&repo).as_deref(), Some("feat/reftable"));
        assert_eq!(git_branch_checked(&repo, |p| !p.to_string_lossy().contains("reftable")), None);

        for args in [
            vec!["config", "user.name", "Test"],
            vec!["config", "user.email", "test@example.com"],
            vec!["commit", "--allow-empty", "-q", "-m", "init"],
        ] {
            let out = std::process::Command::new("git").current_dir(&repo).args(args).output().unwrap();
            assert!(out.status.success(), "{out:?}");
        }
        let oid = String::from_utf8(
            std::process::Command::new("git")
                .current_dir(&repo)
                .args(["rev-parse", "--verify", "HEAD"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let short_oid = oid.trim()[..7].to_string();

        // Linked worktree on its own reftable branch
        let wt = dir.path().join("wt");
        let wt_out = std::process::Command::new("git")
            .current_dir(&repo)
            .args(["worktree", "add", "-q", "-b", "wt/branch"])
            .arg(&wt)
            .output()
            .unwrap();
        assert!(wt_out.status.success(), "{wt_out:?}");
        assert_eq!(git_branch(&wt).as_deref(), Some("wt/branch"));

        // Detached HEAD returns 7-char OID prefix
        let det = std::process::Command::new("git")
            .current_dir(&wt)
            .args(["checkout", "-q", "--detach", "HEAD"])
            .output()
            .unwrap();
        assert!(det.status.success(), "{det:?}");
        assert_eq!(git_branch(&wt).as_deref(), Some(short_oid.as_str()));
    }

    #[test]
    fn git_head_query_command_sets_create_no_window_and_sanitizes_env() {
        #[derive(Default)]
        struct SpyCommand {
            removed: Vec<String>,
            args: Vec<String>,
            flags: Option<u32>,
        }
        impl GitCommandTarget for SpyCommand {
            fn clear_git_env(&mut self, key: &str) {
                self.removed.push(key.to_string());
            }
            fn push_git_head_args(&mut self, gitdir: &Path, args: &[&str]) {
                self.args.push("--no-optional-locks".into());
                self.args.push("--git-dir".into());
                self.args.push(gitdir.to_string_lossy().into_owned());
                self.args.extend(args.iter().map(|s| s.to_string()));
            }
            fn apply_creation_flags(&mut self, flags: u32) {
                self.flags = Some(flags);
            }
        }

        let mut spy = SpyCommand::default();
        populate_git_head_query_command(&mut spy, Path::new("/tmp/repo/.git"), &["symbolic-ref", "--quiet", "HEAD"]);
        assert_eq!(spy.flags, Some(0x0800_0000), "Windows CREATE_NO_WINDOW must be applied");
        assert_eq!(spy.args, ["--no-optional-locks", "--git-dir", "/tmp/repo/.git", "symbolic-ref", "--quiet", "HEAD"]);
        assert_eq!(spy.removed, GIT_ENV_OVERRIDES);

        let mut cmd = std::process::Command::new("git");
        populate_git_head_query_command(&mut cmd, Path::new("/tmp/repo/.git"), &["symbolic-ref", "--quiet", "HEAD"]);
        assert_eq!(cmd.get_program(), "git");
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args, ["--no-optional-locks", "--git-dir", "/tmp/repo/.git", "symbolic-ref", "--quiet", "HEAD"]);
        let envs: std::collections::HashMap<_, _> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|x| x.to_string_lossy().into_owned())))
            .collect();
        for key in GIT_ENV_OVERRIDES {
            assert_eq!(envs.get(*key), Some(&None), "{key} must be removed from git query env");
        }
        #[cfg(windows)]
        assert_eq!(CREATE_NO_WINDOW_FLAG, windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);

        // Exercise `run_git_head_query` against a real repository.
        let dir = tempfile::tempdir().unwrap();
        let init = std::process::Command::new("git")
            .args(["init", "-q", "-b", "feat/query"])
            .arg(dir.path())
            .output()
            .unwrap();
        assert!(init.status.success(), "{init:?}");
        let gitdir = dir.path().join(".git");
        assert_eq!(
            run_git_head_query(&gitdir, &["symbolic-ref", "--quiet", "--short", "HEAD"]).as_deref(),
            Some("feat/query")
        );
    }
}
