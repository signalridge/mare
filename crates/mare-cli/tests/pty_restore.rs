//! Invariant (SPEC §8 #6): the terminal is restored after quitting under a PTY. Driven by
//! `pty_restore.py` (stdlib only); skipped when python3 is unavailable.
// Unix shells, sockets and process groups; Windows has its own backends (SPEC §2.2)
#![cfg(unix)]

#[cfg(unix)]
#[test]
fn terminal_restored_after_quit() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/pty_restore.py");
    let out = match std::process::Command::new("python3").arg(script).arg(env!("CARGO_BIN_EXE_mare")).output() {
        Ok(o) => o,
        Err(_) => {
            eprintln!("python3 not found: skipping");
            return;
        }
    };
    assert!(
        out.status.success(),
        "stdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
