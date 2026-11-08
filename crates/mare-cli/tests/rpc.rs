//! `mare --rpc` end to end through the stdlib Python client (skipped without python3).
// Unix shells, sockets and process groups; Windows has its own backends (SPEC §2.2)
#![cfg(unix)]

#[test]
fn rpc_python_client() {
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/rpc_client.py");
    let out = match std::process::Command::new("python3").arg(script).arg(env!("CARGO_BIN_EXE_mare")).output() {
        Ok(o) => o,
        Err(_) => {
            eprintln!("python3 not found; skipping");
            return;
        }
    };
    assert!(
        out.status.success(),
        "rpc client failed\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
