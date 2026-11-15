use super::dir::list_dir_entries;
use super::read::read_capped;
use super::write::{WriteOptions, capture_directory_sync_plan, sync_parent_dirs, write_file};

#[test]
fn atomic_write_validates_boundary_and_propagates_directory_sync_failure() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let boundary = root.path().join("boundary");
    let objects = boundary.join("objects");
    std::fs::create_dir_all(&objects).unwrap();
    let path = objects.join("image.bin");
    let other = root.path().join("other");
    std::fs::create_dir(&other).unwrap();
    assert!(
        write_file(
            &path,
            b"bytes",
            WriteOptions { atomic: true, sync_boundary: Some(&other), ..Default::default() },
            &None
        )
        .is_err()
    );
    assert!(!path.exists(), "invalid boundary is rejected before writing");
    assert!(
        write_file(
            &path,
            b"bytes",
            WriteOptions { atomic: true, sync_boundary: Some(&boundary), ..Default::default() },
            &Some(vec![objects.clone()])
        )
        .is_err()
    );
    // The object directory already exists, possibly created by a concurrent first saver.
    // A write can succeed with execute/write permission while directory fsync cannot open
    // the vouched boundary. Publication must report that real OS error.
    std::fs::set_permissions(&boundary, std::fs::Permissions::from_mode(0o300)).unwrap();
    let result = write_file(
        &path,
        b"complete",
        WriteOptions { atomic: true, sync_boundary: Some(&boundary), ..Default::default() },
        &None,
    );
    std::fs::set_permissions(&boundary, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(result.is_err(), "directory sync failure must prevent acknowledgement");
    assert_eq!(std::fs::read(&path).unwrap(), b"complete");
    write_file(
        &path,
        b"retry",
        WriteOptions { atomic: true, sync_boundary: Some(&boundary), ..Default::default() },
        &None,
    )
    .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"retry");
}

#[test]
fn directory_sync_refuses_a_symlink_replaced_after_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(root.join("objects")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let physical = root.join("objects/image.bin");
    std::fs::remove_dir(root.join("objects")).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("objects")).unwrap();
    assert!(
        sync_parent_dirs(&physical, &root, &Some(vec![root.clone()])).is_err(),
        "sync must open relative to the controlled root without following a swapped symlink"
    );
}

#[test]
fn captured_directory_sync_plan_never_reopens_a_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let objects = dir.path().join("objects");
    let saved = dir.path().join("saved");
    std::fs::create_dir(&objects).unwrap();
    let plan = capture_directory_sync_plan(&objects.join("image.bin"), dir.path(), &None).unwrap();
    let held = plan.directories[0].1.metadata().unwrap();
    std::fs::rename(&objects, &saved).unwrap();
    std::fs::create_dir(&objects).unwrap();
    assert!(plan.sync().is_err(), "a new directory at the old name cannot stand in for the held publication directory");
    use std::os::unix::fs::MetadataExt;
    assert_eq!(plan.directories[0].1.metadata().unwrap().ino(), held.ino());
}

/// the cap holds at the size check and again while reading: exactly at the cap is fine, a
/// file that is bigger than its stat said (here a FIFO: size 0, then 100 bytes) is refused
#[test]
fn read_capped_checks_the_size_and_the_bytes_read() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("f");
    std::fs::write(&f, [b'x'; 64]).unwrap();
    assert_eq!(read_capped(&f, Some(64), "f").unwrap().len(), 64);
    assert!(read_capped(&f, Some(63), "f").unwrap_err().to_string().contains("(too_large)"));
    let fifo = dir.path().join("p");
    let c = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
    let w = fifo.clone();
    let t = std::thread::spawn(move || {
        use std::io::Write;
        let _ = std::fs::OpenOptions::new().write(true).open(w).and_then(|mut p| p.write_all(&[b'y'; 100]));
    });
    let e = read_capped(&fifo, Some(64), "p").unwrap_err().to_string();
    assert!(e.contains("the content exceeds") && e.contains("(too_large)"), "{e}");
    t.join().unwrap();
}

#[test]
fn list_dir_entries_strict_surfaces_missing_and_unreadable_dirs() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let empty = dir.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    assert_eq!(list_dir_entries(&empty, None, true).unwrap(), vec![]);

    let missing = dir.path().join("missing");
    assert!(list_dir_entries(&missing, None, false).unwrap().is_empty());
    assert_eq!(list_dir_entries(&missing, None, true).unwrap_err().kind(), std::io::ErrorKind::NotFound);

    let locked = dir.path().join("locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::write(locked.join("a.txt"), "hi").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let non_strict = list_dir_entries(&locked, None, false);
    let strict = list_dir_entries(&locked, None, true);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(non_strict.unwrap().is_empty());
    assert_eq!(strict.unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);
}
