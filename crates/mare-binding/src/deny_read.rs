//! Denied reads survive escalation (SPEC §5.9; user decision on PERMS2, after Codex
//! `core/src/tools/sandboxing.rs:247-252`, `:271-283` and
//! `sandbox_permissions_preserving_denied_reads`, `:285-299`).
//!
//! In mare the session's read restriction is `restrict_read` (reads limited to the readable and
//! writable roots plus the system roots). It exists only inside the OS sandbox, so running a call
//! outside it would silently grant every denied read. When the session's effective policy (its
//! current policy within any inherited ceiling) restricts reads, every tool call keeps them:
//! - an approved `all` / `danger-full-access` escalation, or a rule allowing one, runs with the
//!   session's own sandbox instead of none (Codex: `RequireEscalated` → `UseDefault`, and
//!   `NoOverride` for a rule's `bypass_sandbox`);
//! - any other per-call policy (an approved `network` / `write:` increment, a rule's scope, a
//!   sub-agent's lifted ceiling) keeps what it was granted — network, extra writable roots — with
//!   its read set pinned to the session's: granted writable roots don't add reads ([`Policy::
//!   reads_pinned`]), as a Codex deny entry wins over a write grant.
//!
//! Without a read restriction nothing changes: an approved escalation leaves the sandbox. A
//! backend that can't enforce `fs_read` refuses such a call ([`refusal`]) instead of dropping the
//! restriction.

use std::path::PathBuf;

use mlua::Lua;

use crate::ossandbox::{Backend, Cap, Policy, SANDBOX_INSUFFICIENT, SANDBOX_UNAVAILABLE, dedup};

impl Policy {
    /// The roots a process may read besides the system roots; `None` = reads unrestricted.
    pub fn read_roots(&self) -> Option<Vec<PathBuf>> {
        if !self.restrict_read {
            return None;
        }
        let mut v = self.readable.clone();
        if !self.reads_pinned {
            v.extend(self.writable.iter().cloned());
        }
        Some(dedup(v))
    }
}

/// Roots of `a` inside some root of `b`, and roots of `b` inside some root of `a`: the paths
/// both sides cover.
pub(crate) fn within(a: &[PathBuf], b: &[PathBuf]) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = a.iter().filter(|x| b.iter().any(|y| x.starts_with(y))).cloned().collect();
    v.extend(b.iter().filter(|y| a.iter().any(|x| y.starts_with(x))).cloned());
    dedup(v)
}

/// [`Policy::intersect`] with a pinned side: the result reads only where both sides read, and
/// stays pinned (a tool's own policy never widens an escalation's kept reads).
pub(crate) fn intersect_pinned(a: &Policy, b: &Policy, out: &mut Policy) {
    if !(a.reads_pinned || b.reads_pinned) {
        return;
    }
    let roots = match (a.read_roots(), b.read_roots()) {
        (Some(x), Some(y)) => within(&x, &y),
        (Some(x), None) | (None, Some(x)) => x,
        (None, None) => return,
    };
    out.restrict_read = true;
    out.readable = roots;
    out.reads_pinned = true;
}

/// A tool call's effective policy with the session's denied reads kept (called last by
/// [`crate::exec_ctx::active`]). `None` in and out = unconfined.
pub fn keep(lua: &Lua, effective: Option<Policy>) -> Option<Policy> {
    let session = crate::ossandbox::enforce_ceiling(lua, crate::ossandbox::current(lua));
    match session.filter(|s| s.restrict_read) {
        Some(s) => Some(preserve(effective, &s)),
        None => effective,
    }
}

/// `effective` under a session policy that restricts reads: unconfined becomes the session's own
/// policy; a policy reading more than the session keeps its other dimensions with the session's
/// read set pinned; anything already within it is returned as is.
pub fn preserve(effective: Option<Policy>, session: &Policy) -> Policy {
    match effective {
        None => pin(session.clone(), session),
        Some(p) if reads_within(&p, session) => p,
        Some(p) => pin(p, session),
    }
}

fn reads_within(p: &Policy, session: &Policy) -> bool {
    match (p.read_roots(), session.read_roots()) {
        (_, None) => true,
        (None, Some(_)) => false,
        (Some(pr), Some(sr)) => pr.iter().all(|r| sr.iter().any(|s| r.starts_with(s))),
    }
}

fn pin(mut p: Policy, session: &Policy) -> Policy {
    let sr = session.read_roots().unwrap_or_default();
    p.readable = match p.read_roots() {
        Some(pr) => within(&pr, &sr),
        None => sr,
    };
    p.restrict_read = true;
    p.reads_pinned = true;
    // the read dimension is the session's: so is whether it may go unenforced
    p.accept_partial.retain(|c| *c != Cap::FsRead);
    if session.accept_partial.contains(&Cap::FsRead) {
        p.accept_partial.push(Cap::FsRead);
        p.accept_partial.sort();
    }
    p
}

/// The refusal for a kept-sandboxed escalation on a backend that can't enforce `fs_read`.
pub fn refusal(b: Backend) -> String {
    format!(
        "{SANDBOX_INSUFFICIENT}: this call was approved to run with wider permissions, but the session restricts \
         reads, so it stays sandboxed to keep them (denied reads are never dropped by an escalation); the {} \
         sandbox can't enforce fs_read (reads restricted to the allowed roots) — refusing. Lift the read \
         restriction for this session (/permission) to run it, or accept unenforced reads explicitly: \
         mare.plugin(\"permissions\", {{ accept_partial = {{ \"fs_read\" }} }})",
        b.name()
    )
}

/// One line for `mare doctor` / `/permission caps`: what an approved escalation does here when
/// the session restricts reads. `ok` = it can run (kept sandboxed).
pub fn capability_line(b: Backend, caps: &[Cap]) -> (bool, String) {
    if b == Backend::None {
        return (
            false,
            format!(
                "escalations under restricted reads: refused — no sandbox backend can keep the denied reads \
                 ({SANDBOX_UNAVAILABLE})"
            ),
        );
    }
    if caps.contains(&Cap::FsRead) {
        (
            true,
            format!(
                "escalations under restricted reads: stay sandboxed with the denied reads kept ({} enforces fs_read); \
                 only the approved network / writable roots widen",
                b.name()
            ),
        )
    } else {
        (
            false,
            format!(
                "escalations under restricted reads: refused — {} can't enforce fs_read ({SANDBOX_INSUFFICIENT}); \
                 without a read restriction they leave the sandbox as approved",
                b.name()
            ),
        )
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::ossandbox::Network;
    use mlua::{Lua, Value};
    use std::path::Path;

    fn policy(lua: &Lua, spec: &str, cwd: &Path) -> Option<Policy> {
        let v: Value = lua.load(spec).eval().unwrap();
        Policy::from_lua(lua, &v, cwd).unwrap()
    }

    fn dirs() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(t.path()).unwrap();
        let (ws, extra) = (root.join("ws"), root.join("extra"));
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&extra).unwrap();
        (t, ws, extra)
    }

    #[test]
    fn an_unconfined_escalation_runs_with_the_session_policy() {
        let lua = Lua::new();
        let (_t, ws, _) = dirs();
        let session = policy(&lua, r#"{ level = "read-only", restrict_read = true }"#, &ws).unwrap();
        let kept = preserve(None, &session);
        assert!(kept.restrict_read && kept.reads_pinned);
        assert_eq!(kept.level, session.level);
        let home = PathBuf::from(std::env::var("HOME").unwrap()).join(".ssh");
        for p in [ws.join("f"), home] {
            assert_eq!(kept.can_read(&p), session.can_read(&p), "{}", p.display());
        }
    }

    #[test]
    fn an_increment_keeps_what_was_granted_but_not_the_reads() {
        let lua = Lua::new();
        let (_t, ws, extra) = dirs();
        lua.globals().set("EXTRA", extra.to_string_lossy().to_string()).unwrap();
        let session =
            policy(&lua, r#"{ level = "read-only", restrict_read = true, readable = { "." } }"#, &ws).unwrap();
        // what an approved `network` + `write:<extra>` increment asks for: no read restriction
        let esc = policy(&lua, r#"{ level = "workspace-write", writable = { EXTRA }, network = true }"#, &ws).unwrap();
        assert!(esc.can_read(&extra.join("secret")), "unrestricted before");
        let kept = preserve(Some(esc), &session);
        assert!(matches!(kept.network, Network::Open), "the approved network stays open");
        assert!(kept.can_write(&extra.join("out")), "the approved root stays writable");
        assert!(!kept.can_read(&extra.join("secret")), "a granted root adds no reads");
        assert!(kept.can_read(&ws.join("file")), "the session's readable roots stay readable");
        // a tool's own (unrestricted) policy can't widen them again
        let own = policy(&lua, r#"{ level = "workspace-write", network = true }"#, &ws).unwrap();
        let narrowed = kept.intersect(&own);
        assert!(narrowed.reads_pinned && !narrowed.can_read(&extra.join("secret")));
    }

    #[test]
    fn a_policy_within_the_session_reads_is_untouched() {
        let lua = Lua::new();
        let (_t, ws, _) = dirs();
        let session =
            policy(&lua, r#"{ level = "workspace-write", restrict_read = true, network = true }"#, &ws).unwrap();
        let same = preserve(Some(session.clone()), &session);
        assert!(!same.reads_pinned, "the session's own policy is not an escalation");
    }

    #[test]
    fn the_session_decides_whether_unenforced_reads_are_accepted() {
        let lua = Lua::new();
        let (_t, ws, _) = dirs();
        let session = policy(&lua, r#"{ restrict_read = true }"#, &ws).unwrap();
        let esc = policy(&lua, r#"{ network = true, accept_partial = { "fs_read", "network" } }"#, &ws).unwrap();
        let kept = preserve(Some(esc), &session);
        assert!(!kept.accept_partial.contains(&Cap::FsRead));
        assert!(kept.accept_partial.contains(&Cap::NetProxy));
    }

    #[test]
    fn a_backend_without_fs_read_reports_the_refusal() {
        let (ok, line) = capability_line(Backend::Landlock { partial: false }, &[Cap::FsWrite, Cap::NetBlock]);
        assert!(!ok && line.contains("refused") && line.contains("landlock") && line.contains("fs_read"), "{line}");
        let (ok, line) = capability_line(Backend::Bwrap, &[Cap::FsWrite, Cap::NetBlock, Cap::UnixSocket]);
        assert!(!ok && line.contains("bwrap"), "{line}");
        let (ok, line) = capability_line(Backend::WinAcl, &[Cap::FsWrite, Cap::UnixSocket]);
        assert!(!ok && line.contains("windows-acl"), "{line}");
        let (ok, line) = capability_line(Backend::Seatbelt, &[Cap::FsRead, Cap::FsWrite]);
        assert!(ok && line.contains("stay sandboxed"), "{line}");
        let (ok, _) = capability_line(Backend::WinUser, &Cap::ALL);
        assert!(ok);
        assert!(!capability_line(Backend::None, &[]).0);
        let r = refusal(Backend::Bwrap);
        assert!(r.starts_with(SANDBOX_INSUFFICIENT) && r.contains("fs_read") && r.contains("stays sandboxed"), "{r}");
    }
}
