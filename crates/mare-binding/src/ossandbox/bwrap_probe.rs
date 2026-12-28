//! Why an installed bubblewrap is not used: the backend probe's outcome, kept once per process
//! so the capability summary (`mare doctor`, `/permission caps`, `mare sandbox`) can name it.

use std::process::{Command, Stdio};
use std::sync::OnceLock;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum BwrapProbe {
    Ok,
    NotFound,
    Failed { status: Option<i32>, stderr_line: String },
}

static OUTCOME: OnceLock<BwrapProbe> = OnceLock::new();

const STDERR_LINE_MAX: usize = 200;

/// bubblewrap's messages (lowercased) when unprivileged user namespaces are unavailable.
const USERNS_FAILURES: [&str; 4] = [
    "setting up uid map: permission denied",
    "no permissions to create a new namespace",
    "loopback: failed rtm_newaddr",
    "loopback: failed rtm_newlink",
];

/// Run the bubblewrap probe `prog args` and classify how it ended.
pub(super) fn run(prog: &str, args: &[&str]) -> BwrapProbe {
    let out = Command::new(prog).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).output();
    match out {
        Ok(out) if out.status.success() => BwrapProbe::Ok,
        Ok(out) => BwrapProbe::Failed { status: out.status.code(), stderr_line: first_line(&out.stderr) },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => BwrapProbe::NotFound,
        Err(e) => BwrapProbe::Failed { status: None, stderr_line: first_line(e.to_string().as_bytes()) },
    }
}

/// Keep the backend probe's outcome (the first one wins: the backend is probed once).
pub(super) fn record(outcome: BwrapProbe) {
    let _ = OUTCOME.set(outcome);
}

/// Why bubblewrap was unusable, when it is installed and its probe failed.
pub(super) fn failure_note() -> Option<String> {
    OUTCOME.get().and_then(describe)
}

fn describe(outcome: &BwrapProbe) -> Option<String> {
    let BwrapProbe::Failed { status, stderr_line } = outcome else { return None };
    let reason = match (stderr_line.is_empty(), status) {
        (false, _) => stderr_line.clone(),
        (true, Some(code)) => format!("exit status {code}"),
        (true, None) => "terminated by a signal".to_owned(),
    };
    let mut note = format!("bubblewrap is installed but failed its probe: {reason}");
    if is_userns_failure(stderr_line) {
        note.push_str(
            " (unprivileged user namespaces are restricted here, e.g. by Ubuntu 23.10+ AppArmor \
             `kernel.apparmor_restrict_unprivileged_userns=1` or by a container)",
        );
    }
    Some(note)
}

fn is_userns_failure(line: &str) -> bool {
    let line = line.to_lowercase();
    USERNS_FAILURES.iter().any(|p| line.contains(p))
        // older bubblewrap releases word it "No permissions to creating new namespace"
        || (line.contains("no permissions to") && line.contains("new namespace"))
        || (line.contains("namespace") && line.contains("operation not permitted"))
}

/// The first non-empty line, control characters removed, at most [`STDERR_LINE_MAX`] bytes.
fn first_line(raw: &[u8]) -> String {
    let text = String::from_utf8_lossy(raw);
    let line = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
    let mut out = String::new();
    for c in line.chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > STDERR_LINE_MAX {
            break;
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    // same approach as Codex codex-rs/sandboxing/src/bwrap_tests.rs: a fake bwrap script
    fn fake_bwrap(dir: &tempfile::TempDir, stderr: &str) -> String {
        let path = dir.path().join("bwrap");
        std::fs::write(&path, format!("#!/bin/sh\ncat >&2 <<'EOF'\n{stderr}\nEOF\nexit 1\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn user_namespace_failures_are_named_with_a_hint() {
        for failure in [
            "bwrap: setting up uid map: Permission denied",
            "bwrap: No permissions to create a new namespace, likely because the kernel does not allow non-privileged user namespaces.",
            "bwrap: No permissions to creating new namespace, likely because the kernel does not allow non-privileged user namespaces.",
            "bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted",
            "bwrap: Creating new namespace failed: Operation not permitted",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let outcome = run(&fake_bwrap(&dir, failure), &["--", "true"]);
            assert_eq!(outcome, BwrapProbe::Failed { status: Some(1), stderr_line: first_line(failure.as_bytes()) });
            let (usable, summary) =
                super::super::report::summary_with(crate::ossandbox::Backend::None, describe(&outcome));
            assert!(!usable);
            assert!(summary.contains("bubblewrap is installed but failed its probe: bwrap: "), "{summary}");
            assert!(summary.contains("user namespaces are restricted"), "{failure}: {summary}");
        }
    }

    #[test]
    fn unrelated_failures_are_named_without_the_namespace_hint() {
        let dir = tempfile::tempdir().unwrap();
        let outcome = run(&fake_bwrap(&dir, "bwrap: Can't mount proc on /newroot/proc: Device or resource busy"), &[]);
        let note = describe(&outcome).unwrap();
        assert!(
            note.ends_with("failed its probe: bwrap: Can't mount proc on /newroot/proc: Device or resource busy"),
            "{note}"
        );
    }

    #[test]
    fn missing_bwrap_adds_nothing_to_the_summary() {
        let dir = tempfile::tempdir().unwrap();
        let outcome = run(&dir.path().join("bwrap").to_string_lossy(), &[]);
        assert_eq!(outcome, BwrapProbe::NotFound);
        let (_, summary) = super::super::report::summary_with(crate::ossandbox::Backend::None, describe(&outcome));
        assert!(!summary.contains("bubblewrap"), "{summary}");
    }
}
