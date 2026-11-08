//! The log file (SPEC §3.3.1): `<state>/log/mare.log`, rotated by size to `mare.log.1` … `.N`
//! (file-rotate), files 0600 and the directory 0700. The level comes from `MARE_LOG`.

use std::path::Path;

/// Size limit of one log file (10 MB) and how many rotated files are kept (5).
pub const MAX_BYTES: usize = 10 * 1024 * 1024;
pub const KEEP: usize = 5;

pub type Writer = file_rotate::FileRotate<file_rotate::suffix::AppendCount>;

pub fn writer(dir: &Path, max_bytes: usize, keep: usize) -> Writer {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    let _ = b.create(dir);
    let mut open = std::fs::OpenOptions::new();
    open.read(true).create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open.mode(0o600);
    }
    file_rotate::FileRotate::new(
        dir.join("mare.log"),
        file_rotate::suffix::AppendCount::new(keep),
        file_rotate::ContentLimit::BytesSurpassed(max_bytes),
        file_rotate::compression::Compression::None,
        Some(open),
    )
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    #[test]
    fn the_log_rotates_by_size_and_keeps_a_bounded_number_of_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("log");
        let dir = dir.as_path();
        let mut w = super::writer(dir, 100, 2);
        for i in 0..20 {
            writeln!(w, "line {i:03} {}", "x".repeat(40)).unwrap();
        }
        w.flush().unwrap();
        let mut names: Vec<String> =
            std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        names.sort();
        assert_eq!(names, ["mare.log", "mare.log.1", "mare.log.2"], "rotated, at most 2 kept");
        assert!(std::fs::metadata(dir.join("mare.log")).unwrap().len() <= 200);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&dir.join("mare.log")), 0o600);
            assert_eq!(mode(dir), 0o700);
        }
    }
}
