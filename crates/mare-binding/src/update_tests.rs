use super::*;
use flate2::Compression;
use flate2::write::DeflateEncoder;

fn make_zip(entry_name: &str, content: &[u8]) -> Vec<u8> {
    let mut def = DeflateEncoder::new(Vec::new(), Compression::default());
    def.write_all(content).unwrap();
    let compressed = def.finish().unwrap();

    let mut out = Vec::new();
    // Local file header
    out.extend_from_slice(b"PK\x03\x04");
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes()); // deflate
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // crc
    out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
    out.extend_from_slice(&(content.len() as u32).to_le_bytes());
    out.extend_from_slice(&(entry_name.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(entry_name.as_bytes());
    out.extend_from_slice(&compressed);

    let cd_offset = out.len() as u32;
    // Central directory header
    out.extend_from_slice(b"PK\x01\x02");
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&8u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&(compressed.len() as u32).to_le_bytes());
    out.extend_from_slice(&(content.len() as u32).to_le_bytes());
    out.extend_from_slice(&(entry_name.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // local header offset
    out.extend_from_slice(entry_name.as_bytes());

    let cd_size = (out.len() as u32) - cd_offset;
    // EOCD
    out.extend_from_slice(b"PK\x05\x06");
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

#[test]
fn extracts_binary_from_tar_gz_and_zip_and_rejects_traversal() {
    let payload = b"#!/bin/sh\necho app 1.0.2\n";
    let tgz = mare_shared::lua::test_support::tar_gz("app-v1.0.2-x86_64-unknown-linux-gnu/app", payload);
    assert_eq!(extract_binary_from_tar_gz(&tgz, "app").unwrap(), payload);

    let zip_bytes = make_zip("app-v1.0.2-x86_64-pc-windows-msvc/app.exe", payload);
    assert_eq!(extract_binary_from_zip(&zip_bytes, "app.exe").unwrap(), payload);

    let bad_tgz = mare_shared::lua::test_support::tar_gz("../evil/app", payload);
    assert!(extract_binary_from_tar_gz(&bad_tgz, "app").is_err());
}

#[test]
fn checksum_parser_matches_exact_filename() {
    let hash = "a".repeat(64);
    let txt = format!("{hash}  ./app-v1.0.2-linux.tar.gz\n");
    assert_eq!(parse_checksum_for(&txt, "app-v1.0.2-linux.tar.gz").as_deref(), Some(hash.as_str()));
    assert_eq!(parse_checksum_for(&txt, "other.tar.gz"), None);
}

#[test]
fn stage_and_apply_swap_respects_managed_flag_checksum_and_semver_release_policy() {
    let tmp = tempfile::tempdir().unwrap();
    let staging = tmp.path().join("staging");
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let exe = bin_dir.join("app");
    std::fs::write(&exe, b"old-binary").unwrap();

    // Managed install must refuse staging
    assert!(stage_binary_bytes(b"new", "app", "v1.0.2", "1.0.2", "app", &staging, &exe, true, |_, _| Ok(())).is_err());
    assert_eq!(std::fs::read(&exe).unwrap(), b"old-binary");

    // Stable 1.0.0 must NOT apply a staged prerelease 1.0.1-rc.1 (shared SemVer release policy)
    stage_binary_bytes(b"rc-binary", "app", "v1.0.1-rc.1", "1.0.1-rc.1", "app", &staging, &exe, false, |_, _| Ok(()))
        .unwrap();
    assert!(apply_staged_update_with(&staging, &exe, "1.0.0", false, |_, _| Ok(())).unwrap().is_none());
    assert_eq!(std::fs::read(&exe).unwrap(), b"old-binary");

    // Prerelease 1.0.0-rc.1 DOES apply stable 1.0.0
    stage_binary_bytes(b"stable-100", "app", "v1.0.0", "1.0.0", "app", &staging, &exe, false, |_, _| Ok(())).unwrap();
    let promoted = apply_staged_update_with(&staging, &exe, "1.0.0-rc.1", false, |_, _| Ok(())).unwrap().unwrap();
    assert_eq!(promoted.to_version, "1.0.0");
    assert_eq!(std::fs::read(&exe).unwrap(), b"stable-100");
    std::fs::write(&exe, b"old-binary").unwrap();

    // Stage for standalone
    let staged = stage_binary_bytes(
        b"new-binary-payload",
        "app",
        "v1.0.2",
        "1.0.2",
        "app",
        &staging,
        &exe,
        false,
        |_, _| Ok(()),
    )
    .unwrap();
    assert_eq!(staged.version, "1.0.2");

    // Managed flag on swap refuses and preserves binary
    assert!(apply_staged_update_with(&staging, &exe, "1.0.0", true, |_, _| Ok(())).unwrap().is_none());
    assert_eq!(std::fs::read(&exe).unwrap(), b"old-binary");

    // Corrupt checksum fails and clears stage without touching exe
    let staged_file = staging.join(&staged.exe_file_name);
    std::fs::write(&staged_file, b"tampered-bytes!!!!").unwrap();
    assert!(apply_staged_update_with(&staging, &exe, "1.0.0", false, |_, _| Ok(())).is_err());
    assert_eq!(std::fs::read(&exe).unwrap(), b"old-binary");
    assert!(!staging.join(STAGED_FILE_NAME).exists());

    // Re-stage & apply succeeds cleanly
    stage_binary_bytes(b"new-binary-payload", "app", "v1.0.2", "1.0.2", "app", &staging, &exe, false, |_, _| Ok(()))
        .unwrap();
    let applied = apply_staged_update_with(&staging, &exe, "1.0.0", false, |_, _| Ok(())).unwrap().unwrap();
    assert_eq!(applied.to_version, "1.0.2");
    assert_eq!(std::fs::read(&exe).unwrap(), b"new-binary-payload");
    assert!(!staging.join(STAGED_FILE_NAME).exists());
}

#[test]
fn windows_swap_failure_retries_restores_discoverable_stage_and_cleans_stale_bak() {
    let tmp = tempfile::tempdir().unwrap();
    let staging = tmp.path().join("staging");
    let bin_dir = tmp.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let exe = bin_dir.join("app.exe");
    std::fs::write(&exe, b"old-binary").unwrap();
    // Stale leftover .bak from a previous locked Windows swap
    let stale_bak = bin_dir.join("app.exe.99999.bak");
    std::fs::write(&stale_bak, b"stale").unwrap();

    let staged = stage_binary_bytes(
        b"new-binary-payload",
        "app",
        "v1.0.2",
        "1.0.2",
        "app.exe",
        &staging,
        &exe,
        false,
        |_, _| Ok(()),
    )
    .unwrap();

    // 1. Transient sharing error on first two backup-rename attempts recovers cleanly on attempt 3
    let mut attempts = 0usize;
    let transient = apply_staged_update_with_rename(
        &staging,
        &exe,
        "1.0.0",
        false,
        |_, _| Ok(()),
        |a, b| {
            attempts += 1;
            if attempts <= 2 {
                return Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "sharing violation"));
            }
            std::fs::rename(a, b)
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(transient.to_version, "1.0.2");
    assert_eq!(std::fs::read(&exe).unwrap(), b"new-binary-payload");
    assert!(!stale_bak.exists(), "stale .bak must be swept during swap");

    // 2. Permanent failure on target-rename after backup rolls back exe AND restores discoverable stage
    std::fs::write(&exe, b"old-binary").unwrap();
    stage_binary_bytes(
        b"new-binary-payload",
        "app",
        "v1.0.2",
        "1.0.2",
        "app.exe",
        &staging,
        &exe,
        false,
        |_, _| Ok(()),
    )
    .unwrap();
    let mut calls = 0usize;
    let err = apply_staged_update_with_rename(
        &staging,
        &exe,
        "1.0.0",
        false,
        |_, _| Ok(()),
        |a, b| {
            calls += 1;
            // Call 1: backup rename succeeds; subsequent target rename fails cleanly; rollback call succeeds.
            if calls == 1 || b == exe && a.to_string_lossy().ends_with(".bak") {
                return std::fs::rename(a, b);
            }
            Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "locked target"))
        },
    )
    .unwrap_err();
    assert!(err.to_string().contains("moving staged binary"));
    assert_eq!(std::fs::read(&exe).unwrap(), b"old-binary", "original binary must be rolled back");
    assert!(staging.join(STAGED_FILE_NAME).is_file(), "staged.json must remain discoverable for retry");
    assert!(staging.join(&staged.exe_file_name).is_file(), "staged binary must remain intact for retry");

    // Next start without lock now picks up the restored staged state cleanly
    let retried = apply_staged_update_with(&staging, &exe, "1.0.0", false, |_, _| Ok(())).unwrap().unwrap();
    assert_eq!(retried.to_version, "1.0.2");
    assert_eq!(std::fs::read(&exe).unwrap(), b"new-binary-payload");
}

#[test]
fn other_binary_with_different_release_policy_does_not_delete_staged_prerelease() {
    let tmp = tempfile::tempdir().unwrap();
    let staging = tmp.path().join("staging");
    let bin_a = tmp.path().join("bin-a");
    let bin_b = tmp.path().join("bin-b");
    std::fs::create_dir_all(&bin_a).unwrap();
    std::fs::create_dir_all(&bin_b).unwrap();
    let exe_a = bin_a.join("mare");
    let exe_b = bin_b.join("mare");
    std::fs::write(&exe_a, b"rc1-binary").unwrap();
    std::fs::write(&exe_b, b"stable-binary").unwrap();

    // Prerelease binary A (1.0.1-rc.1) stages 1.0.1-rc.2 in the shared staging dir.
    let staged = stage_binary_bytes(
        b"rc2-binary",
        "mare",
        "v1.0.1-rc.2",
        "1.0.1-rc.2",
        "mare",
        &staging,
        &exe_a,
        false,
        |_, _| Ok(()),
    )
    .unwrap();

    // Stable binary B (1.0.0) starts first sharing the state dir: its release policy rejects rc.2,
    // but because target_exe != exe_b, it must restore staged.json intact without deleting A's update.
    assert!(apply_staged_update_with(&staging, &exe_b, "1.0.0", false, |_, _| Ok(())).unwrap().is_none());
    assert_eq!(std::fs::read(&exe_b).unwrap(), b"stable-binary");
    assert!(staging.join(STAGED_FILE_NAME).is_file(), "binary B must preserve binary A's staged.json");
    assert!(staging.join(&staged.exe_file_name).is_file(), "binary B must preserve binary A's staged binary");

    // Binary A (1.0.1-rc.1) starts next and applies 1.0.1-rc.2 cleanly.
    let applied = apply_staged_update_with(&staging, &exe_a, "1.0.1-rc.1", false, |_, _| Ok(())).unwrap().unwrap();
    assert_eq!(applied.to_version, "1.0.1-rc.2");
    assert_eq!(std::fs::read(&exe_a).unwrap(), b"rc2-binary");
}

#[test]
fn separate_installs_get_isolated_staging_slots() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("update-staging");
    let bin_a = tmp.path().join("install-a");
    let bin_b = tmp.path().join("install-b");
    std::fs::create_dir_all(&bin_a).unwrap();
    std::fs::create_dir_all(&bin_b).unwrap();
    let exe_a = bin_a.join("mare");
    let exe_b = bin_b.join("mare");
    std::fs::write(&exe_a, b"bin-a-old").unwrap();
    std::fs::write(&exe_b, b"bin-b-old").unwrap();

    let slot_a = staging_dir_for_base(&base, &exe_a);
    let slot_b = staging_dir_for_base(&base, &exe_b);
    assert_ne!(slot_a, slot_b, "separate installs must use distinct staging slots");

    stage_binary_bytes(b"bin-a-new", "mare", "v1.0.1", "1.0.1", "mare", &slot_a, &exe_a, false, |_, _| Ok(())).unwrap();
    stage_binary_bytes(b"bin-b-new", "mare", "v1.0.2", "1.0.2", "mare", &slot_b, &exe_b, false, |_, _| Ok(())).unwrap();

    assert!(slot_a.join(STAGED_FILE_NAME).is_file());
    assert!(slot_b.join(STAGED_FILE_NAME).is_file());
    let applied_a = apply_staged_update_with(&slot_a, &exe_a, "1.0.0", false, |_, _| Ok(())).unwrap().unwrap();
    assert_eq!(applied_a.to_version, "1.0.1");
    assert_eq!(std::fs::read(&exe_a).unwrap(), b"bin-a-new");
    assert!(slot_b.join(STAGED_FILE_NAME).is_file(), "applying A must leave B's staged record intact");
}
