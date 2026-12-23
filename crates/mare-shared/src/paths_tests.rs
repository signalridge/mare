use super::*;

fn temps(dir: &std::path::Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect()
}

#[test]
fn write_atomic_replaces_and_leaves_no_temp() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("f.json");
    write_atomic(&p, b"one", WriteMode::Shared).unwrap();
    write_atomic(&p, b"two", WriteMode::Shared).unwrap();
    assert_eq!(std::fs::read(&p).unwrap(), b"two");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o644);
    }
    assert!(temps(d.path()).is_empty());
}

/// The mode is set when the temp file is created (`OpenOptionsExt::mode`), so the new file
/// never exists with wider permissions; it does not inherit the old file's 0644 either.
/// Windows: the same for the private DACL (`crate::private`), below a directory open to
/// everyone (the old file inherits that).
#[test]
fn write_atomic_mode_is_private_from_creation() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("secret");
    #[cfg(windows)]
    crate::private::testing::open_to_everyone(d.path());
    std::fs::write(&p, b"old").unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    #[cfg(windows)]
    assert!(crate::private::check(&p).is_err(), "the old file is readable by everyone");
    write_atomic(&p, b"token", WriteMode::Private).unwrap();
    #[cfg(unix)]
    assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
    #[cfg(windows)]
    assert_eq!(crate::private::check(&p), Ok(()));
    // a watcher that catches temp files mid-write never sees one readable by others
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watcher = {
        let (dir, stop) = (d.path().to_path_buf(), stop.clone());
        std::thread::spawn(move || {
            let mut seen = 0;
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                for e in std::fs::read_dir(&dir).unwrap().flatten() {
                    if !e.file_name().to_string_lossy().ends_with(".tmp") {
                        continue;
                    }
                    #[cfg(unix)]
                    if let Ok(m) = e.metadata() {
                        assert_eq!(m.permissions().mode() & 0o077, 0, "temp file open to others");
                        seen += 1;
                    }
                    // (a temp file renamed away meanwhile can't be read: skipped)
                    #[cfg(windows)]
                    match crate::private::check(&e.path()) {
                        Ok(()) => seen += 1,
                        Err(err) => assert!(!err.contains("grants"), "temp file open to others: {err}"),
                    }
                }
            }
            seen
        })
    };
    let big = vec![b'x'; 256 * 1024];
    for _ in 0..40 {
        write_atomic(&p, &big, WriteMode::Private).unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = watcher.join().unwrap();
    #[cfg(unix)]
    assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
    #[cfg(windows)]
    assert_eq!(crate::private::check(&p), Ok(()));
}

#[test]
fn write_atomic_failure_leaves_no_temp() {
    let d = tempfile::tempdir().unwrap();
    // the target is a non-empty directory: the rename fails after the temp was written
    let p = d.path().join("dir");
    std::fs::create_dir_all(p.join("inner")).unwrap();
    assert!(write_atomic(&p, b"x", WriteMode::Private).is_err());
    assert!(temps(d.path()).is_empty(), "{:?}", temps(d.path()));
    // a missing directory fails before anything is created
    assert!(write_atomic(&d.path().join("nope/f"), b"x", WriteMode::Shared).is_err());
}

type AtomicWriter = fn(&Path, &[u8], WriteMode) -> std::io::Result<()>;

/// Concurrent writers of distinct, large payloads: every read sees one whole payload.
fn assert_concurrent_writers_never_tear(write: AtomicWriter, mode: WriteMode) {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("shared");
    write(&p, &vec![b'a'; 64 * 1024], mode).unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(5));
    let reader = {
        let (p, stop, barrier) = (p.clone(), stop.clone(), barrier.clone());
        std::thread::spawn(move || {
            let mut reads = 0;
            barrier.wait();
            loop {
                // Windows: a read can race a rename; that's a retry, not a torn file.
                if let Ok(data) = std::fs::read(&p) {
                    assert_eq!(data.len(), 64 * 1024);
                    assert!(data.iter().all(|&byte| byte == data[0]), "torn publication");
                    reads += 1;
                }
                if stop.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
            }
            reads
        })
    };
    let writers: Vec<_> = (0..4u8)
        .map(|i| {
            let (p, barrier) = (p.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..10 {
                    write(&p, &vec![b'b' + i; 64 * 1024], mode).unwrap();
                }
            })
        })
        .collect();
    for writer in writers {
        writer.join().unwrap();
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(reader.join().unwrap() > 0);
    assert!(temps(d.path()).is_empty());
}

#[test]
fn write_atomic_concurrent_writers_never_tear() {
    assert_concurrent_writers_never_tear(write_atomic, WriteMode::Shared);
}

#[test]
fn cache_write_uses_private_sibling_and_cleans_up_on_failure() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("cache");
    #[cfg(windows)]
    crate::private::testing::open_to_everyone(d.path());
    write_atomic_impl(&p, b"one", WriteMode::Private, false, || {
        let names = temps(d.path());
        assert_eq!(names.len(), 1);
        assert!(names[0].starts_with(".cache."));
        let tmp = d.path().join(&names[0]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&tmp).unwrap().permissions().mode() & 0o777, 0o600);
        }
        #[cfg(windows)]
        assert_eq!(crate::private::check(&tmp), Ok(()));
        Ok(())
    })
    .unwrap();
    assert_eq!(std::fs::read(&p).unwrap(), b"one");
    write_atomic_cache(&p, b"two", WriteMode::Private).unwrap();
    assert_eq!(std::fs::read(&p).unwrap(), b"two");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
    }
    #[cfg(windows)]
    assert_eq!(crate::private::check(&p), Ok(()));
    let occupied = d.path().join("directory");
    std::fs::create_dir_all(occupied.join("inner")).unwrap();
    assert!(write_atomic_cache(&occupied, b"x", WriteMode::Private).is_err());
    assert!(occupied.join("inner").is_dir());
    assert!(temps(d.path()).is_empty());
}

#[test]
fn concurrent_cache_publications_are_never_torn() {
    assert_concurrent_writers_never_tear(write_atomic_cache, WriteMode::Private);
}

#[cfg(unix)]
#[test]
fn atomic_writes_replace_symlinks_without_modifying_the_target() {
    let d = tempfile::tempdir().unwrap();
    let target = d.path().join("target");
    let link = d.path().join("link");
    std::fs::write(&target, b"original").unwrap();

    for write in [write_atomic as AtomicWriter, write_atomic_cache] {
        std::os::unix::fs::symlink(&target, &link).unwrap();
        write(&link, b"replacement", WriteMode::Private).unwrap();
        assert!(!std::fs::symlink_metadata(&link).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read(&link).unwrap(), b"replacement");
        assert_eq!(std::fs::read(&target).unwrap(), b"original");
        std::fs::remove_file(&link).unwrap();
    }
}

#[test]
fn normalize_workspace_path_handles_missing_ancestors_symlinks_and_wsl_case() {
    let d = tempfile::tempdir().unwrap();
    let real = d.path().join("real");
    std::fs::create_dir_all(&real).unwrap();
    std::fs::create_dir(real.join("sub")).unwrap();

    #[cfg(unix)]
    {
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let missing_via_real = normalize_workspace_path(&real.join("sub/../missing/leaf")).unwrap();
        let missing_via_link = normalize_workspace_path(&link.join("missing/leaf")).unwrap();
        assert_eq!(missing_via_real, missing_via_link);

        // Standard POSIX paths preserve ASCII case.
        let upper = normalize_workspace_path(&d.path().join("CaseDir")).unwrap();
        let lower = normalize_workspace_path(&d.path().join("casedir")).unwrap();
        assert_ne!(upper, lower);
    }

    #[cfg(target_os = "linux")]
    {
        // Linux WSL /mnt/<drive> paths normalize ASCII case when pointing to Windows mounts,
        // while non-drive /mnt/<dir> names remain case-sensitive.
        assert!(normalize_workspace_path(Path::new("/mnt/Z/Nonexistent-Ws/Sub/../Proj")).is_err());
        assert_ne!(normalize_workspace_path(Path::new("/mnt/cc/UpperDir")).unwrap(), PathBuf::from("/mnt/cc/upperdir"));
    }
}

#[test]
fn windows_component_validation_and_verbatim_stripping() {
    assert!(validate_windows_component("normal.txt").is_ok());
    assert!(validate_windows_component(".git").is_ok());
    assert!(validate_windows_component("foo:stream").is_err());
    assert!(validate_windows_component(".git::$DATA").is_err());
    assert!(validate_windows_component("foo.").is_err());
    assert!(validate_windows_component("foo ").is_err());
    assert!(validate_windows_component(".git.").is_err());
    assert_eq!(strip_windows_verbatim_str(r"\\?\C:\ws\.git"), r"C:\ws\.git");
    assert_eq!(strip_windows_verbatim_str(r"\\?\UNC\srv\share\.git"), r"\\srv\share\.git");
    assert_eq!(strip_windows_verbatim_str(r"\\?\unc\srv\share\.git"), r"\\srv\share\.git");
}

#[test]
fn stage_sibling_file_retries_already_exists_and_cleans_up_on_drop() {
    let d = tempfile::tempdir().unwrap();
    let mut attempts = 0usize;
    let staged = stage_sibling_file(d.path(), ".target.", ".tmp", |tmp| {
        attempts += 1;
        if attempts == 1 {
            return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists));
        }
        std::fs::OpenOptions::new().write(true).create_new(true).open(tmp)
    })
    .unwrap();
    assert_eq!(attempts, 2);
    let path = staged.path().to_path_buf();
    assert!(path.exists());
    assert!(temps(d.path()).len() == 1);
    drop(staged);
    assert!(!path.exists());
    assert!(temps(d.path()).is_empty());
}

#[test]
fn write_atomic_checked_failure_preserves_target_and_cleans_temp() {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().join("state.json");
    write_atomic(&p, b"old", WriteMode::Private).unwrap();
    let err = write_atomic_checked(&p, b"new", WriteMode::Private, || {
        assert_eq!(temps(d.path()).len(), 1);
        Err(std::io::Error::other("stale"))
    })
    .unwrap_err();
    assert_eq!(err.to_string(), "stale");
    assert_eq!(std::fs::read(&p).unwrap(), b"old");
    assert!(temps(d.path()).is_empty());
}

#[test]
fn open_regular_nonblocking_accepts_regular_files_and_rejects_non_regular() {
    let d = tempfile::tempdir().unwrap();
    let regular = d.path().join("ok.png");
    std::fs::write(&regular, b"png").unwrap();
    assert!(open_regular_nonblocking(&regular, "ok.png").is_ok());

    let dir = d.path().join("sub");
    std::fs::create_dir(&dir).unwrap();
    let err = open_regular_nonblocking(&dir, "sub").unwrap_err();
    assert!(err.to_string().contains("not a regular file"), "{err}");

    #[cfg(unix)]
    {
        use std::sync::mpsc;
        use std::time::Duration;

        let link_ok = d.path().join("link-ok.png");
        std::os::unix::fs::symlink(&regular, &link_ok).unwrap();
        assert!(open_regular_nonblocking(&link_ok, "link-ok.png").is_ok());

        let fifo = d.path().join("fifo.png");
        let c_fifo = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let link_fifo = d.path().join("link-fifo.png");
        std::os::unix::fs::symlink(&fifo, &link_fifo).unwrap();

        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let err_fifo = open_regular_nonblocking(&fifo, "fifo.png").unwrap_err();
            assert!(err_fifo.to_string().contains("not a regular file"), "{err_fifo}");
            let err_link_fifo = open_regular_nonblocking(&link_fifo, "link-fifo.png").unwrap_err();
            assert!(err_link_fifo.to_string().contains("not a regular file"), "{err_link_fifo}");
            let err_dev = open_regular_nonblocking(Path::new("/dev/null"), "/dev/null").unwrap_err();
            assert!(err_dev.to_string().contains("not a regular file"), "{err_dev}");
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_secs(2)).expect("open_regular_nonblocking blocked on FIFO/device");
    }
}

#[test]
fn strip_windows_verbatim_wide_preserves_unpaired_surrogates() {
    let encode = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
    let mut unc_a = encode(r"\\?\UNC\srv\share\");
    unc_a.push(0xD800);
    let mut unc_b = encode(r"\\?\unc\srv\share\");
    unc_b.push(0xD801);
    let mut unc_rep = encode(r"\\?\UNC\srv\share\");
    unc_rep.push(0xFFFD);

    let stripped_a = strip_windows_verbatim_wide(&unc_a);
    let stripped_b = strip_windows_verbatim_wide(&unc_b);
    let stripped_rep = strip_windows_verbatim_wide(&unc_rep);

    let mut expected_a = encode(r"\\srv\share\");
    expected_a.push(0xD800);
    assert_eq!(stripped_a.as_ref(), expected_a.as_slice());
    assert_ne!(stripped_a.as_ref(), stripped_b.as_ref());
    assert_ne!(stripped_a.as_ref(), stripped_rep.as_ref());

    let mut drive = encode(r"\\?\C:\Dir\");
    drive.push(0xDC00);
    let mut expected_drive = encode(r"C:\Dir\");
    expected_drive.push(0xDC00);
    assert_eq!(strip_windows_verbatim_wide(&drive).as_ref(), expected_drive.as_slice());

    let mut fw_unc = encode("//?/UNC/srv/share/");
    fw_unc.push(0xD802);
    let mut expected_fw_unc = encode("//srv/share/");
    expected_fw_unc.push(0xD802);
    assert_eq!(strip_windows_verbatim_wide(&fw_unc).as_ref(), expected_fw_unc.as_slice());
}

#[test]
fn expand_only_expands_unquoted_leading_tilde() {
    let h = home();
    assert_eq!(expand("~"), h);
    assert_eq!(expand("~/.ssh/config"), h.join(".ssh/config"));
    for literal in ["'~'", "\"~\"", "'~/.ssh/config'", "\"~/.ssh/config\"", "./~", "./~/.ssh/config"] {
        assert_eq!(expand(literal), PathBuf::from(literal), "must not expand {literal}");
    }
}

#[test]
fn resolve_path_survives_concurrent_atomic_rename() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let d = tempfile::tempdir().unwrap();
    let dir = dunce::canonicalize(d.path()).unwrap();
    let target = dir.join("shared.txt");
    std::fs::write(&target, b"init\n").unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let stop_writer = stop.clone();
    let target_writer = target.clone();
    let dir_writer = dir.clone();
    let writer = std::thread::spawn(move || {
        let mut seq = 0u64;
        while !stop_writer.load(Ordering::Relaxed) {
            seq += 1;
            let tmp = dir_writer.join(format!(".shared.txt.tmp-{seq}"));
            std::fs::write(&tmp, format!("round-{seq}\n")).unwrap();
            let _ = rename_retry(&tmp, &target_writer);
        }
    });

    for i in 0..400 {
        let res = resolve_path(&target);
        assert!(res.is_ok(), "resolve_path failed at iteration {i}: {:?}", res.err());
    }

    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
}

#[test]
fn lexical_normalizes_parent_dirs_without_popping_root_or_leading_parents() {
    assert_eq!(lexical(Path::new("")), PathBuf::from(""));
    assert_eq!(lexical(Path::new(".")), PathBuf::from("."));
    assert_eq!(lexical(Path::new("./a/./b/../c")), PathBuf::from("a/c"));
    assert_eq!(lexical(Path::new("a/..")), PathBuf::from("."));
    assert_eq!(lexical(Path::new("..")), PathBuf::from(".."));
    assert_eq!(lexical(Path::new("../a")), PathBuf::from("../a"));
    assert_eq!(lexical(Path::new("../../a")), PathBuf::from("../../a"));
    assert_eq!(lexical(Path::new("a/../../b")), PathBuf::from("../b"));
    assert_eq!(lexical(Path::new("a/../../../b")), PathBuf::from("../../b"));
    assert_eq!(lexical(Path::new("/..")), PathBuf::from("/"));
    assert_eq!(lexical(Path::new("/../../etc")), PathBuf::from("/etc"));
    assert_eq!(lexical(Path::new("/var/../tmp/a/../../..")), PathBuf::from("/"));
    #[cfg(windows)]
    {
        assert_eq!(lexical(Path::new(r"C:\..\a")), PathBuf::from(r"C:\a"));
        assert_eq!(lexical(Path::new(r"C:\..\..")), PathBuf::from(r"C:\"));
        assert_eq!(lexical(Path::new(r"C:a\..\..\b")), PathBuf::from(r"C:..\b"));
    }
}
