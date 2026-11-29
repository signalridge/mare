use std::path::PathBuf;

pub(super) fn dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let t = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(t.path()).unwrap();
    let (ws, extra) = (root.join("ws"), root.join("extra"));
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&extra).unwrap();
    (t, ws, extra)
}
