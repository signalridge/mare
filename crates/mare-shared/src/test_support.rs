//! Cross-crate test helpers gated behind `feature = "test-support"`.

/// Count current-process Linux threads whose `/proc/self/task/*/comm` equals `name`.
#[cfg(target_os = "linux")]
pub fn count_proc_threads(name: &str) -> usize {
    std::fs::read_dir("/proc/self/task")
        .unwrap()
        .flatten()
        .filter(|e| std::fs::read_to_string(e.path().join("comm")).is_ok_and(|c| c.trim() == name))
        .count()
}

/// Return whether a `/proc/self/fd/*` entry refers to a Linux PTY master (`ptmx`) device.
#[cfg(target_os = "linux")]
fn is_ptmx_fd(fd_path: &std::path::Path, ptmx_meta: Option<(u64, u64, u64)>) -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    if let Ok(meta) = std::fs::metadata(fd_path)
        && meta.file_type().is_char_device()
    {
        if let Some((ptmx_dev, ptmx_ino, ptmx_rdev)) = ptmx_meta
            && (meta.rdev() == ptmx_rdev || (meta.dev(), meta.ino()) == (ptmx_dev, ptmx_ino))
        {
            return true;
        }
        // Linux kernel TTYAUX_MAJOR (5), PTMX_MINOR (2).
        if libc::major(meta.rdev()) == 5 && libc::minor(meta.rdev()) == 2 {
            return true;
        }
    }
    std::fs::read_link(fd_path).is_ok_and(|target| {
        target == std::path::Path::new("/dev/ptmx")
            || target == std::path::Path::new("/dev/pts/ptmx")
            || target == std::path::Path::new("pts/ptmx")
    })
}

/// Count current-process open Linux PTY master (`ptmx`) file descriptors under `/proc/self/fd`.
#[cfg(target_os = "linux")]
pub fn count_ptmx_fds() -> usize {
    use std::os::unix::fs::MetadataExt;
    let ptmx_meta = std::fs::metadata("/dev/ptmx")
        .or_else(|_| std::fs::metadata("/dev/pts/ptmx"))
        .ok()
        .map(|m| (m.dev(), m.ino(), m.rdev()));
    std::fs::read_dir("/proc/self/fd").unwrap().flatten().filter(|e| is_ptmx_fd(&e.path(), ptmx_meta)).count()
}
