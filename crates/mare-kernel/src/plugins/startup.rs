//! Which plugins start after the host is ready (CK-2 §13, `startup = "deferred"`).
//!
//! A definition asks for `startup = "deferred"` (or the user sets `plugins.<name>.startup`); the
//! loader then applies it only when the host calls `loader:start_deferred()` (after the TUI's
//! `ui/ready`, after `app/ready` in `-p`, at once under RPC/ACP). Two rules keep the eager part
//! working on its own:
//! - a `required = true` definition, a package's plugin, or one providing an essential service
//!   ([`ESSENTIAL_SERVICES`]) is always eager (their failures block requests, so they must have
//!   run before the first one);
//! - automatic promotion: a deferred definition that provides a service an eager plugin
//!   requires (its `inject`, not `optional`) is eager too, transitively, so no eager plugin is
//!   ever PENDING on a deferred provider. Optional injects tolerate absence and do not promote.

use std::collections::{BTreeMap, BTreeSet};

/// The services every request needs (SPEC §3.3): a plugin providing one of them — declared, or
/// inherited from the definition it replaced — is always eager (CK-2 §13.2: `startup = "deferred"`
/// is ignored for an essential definition), and its failure blocks requests (mare-host
/// `plugin_failures`). Without it a deferred `permissions` that never starts (a startup recovery
/// path) would leave no policy and no sandbox.
pub const ESSENTIAL_SERVICES: &[&str] = &["agent", "llm", "tools", "permissions", "approvals", "session"];

/// One definition as far as the startup phase is concerned.
#[derive(Clone, Debug)]
pub(crate) struct Candidate<'a> {
    pub name: &'a str,
    /// the definition or the config asked for `startup = "deferred"`
    pub deferred: bool,
    /// why it must be eager whatever it asked for (`required`, `package`, `essential`)
    pub forced: Option<&'static str>,
    pub inject: &'a [String],
    /// what it provides (declared, and what the definitions it replaced declared)
    pub provide: Vec<&'a str>,
    /// turned off: never started, so it neither needs nor promotes anything
    pub disabled: bool,
}

/// The phase of one plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Startup {
    Eager,
    Deferred,
    /// asked for deferred, but an eager plugin requires a service it provides
    Promoted {
        needed_by: String,
    },
    /// asked for deferred, but required, from a package, or providing an essential service
    Forced {
        reason: &'static str,
    },
}

/// The phase of every candidate, by name.
pub(crate) fn phases(candidates: &[Candidate<'_>]) -> BTreeMap<String, Startup> {
    let mut out: BTreeMap<String, Startup> = BTreeMap::new();
    for c in candidates {
        let phase = match (c.deferred, c.forced) {
            (false, _) => Startup::Eager,
            (true, Some(reason)) => Startup::Forced { reason },
            (true, None) => Startup::Deferred,
        };
        out.insert(c.name.to_string(), phase);
    }
    // the eager closure: until no deferred provider of a service an eager plugin requires is left
    let mut queue: Vec<&Candidate<'_>> =
        candidates.iter().filter(|c| !c.disabled && out[c.name] != Startup::Deferred).collect();
    let mut seen: BTreeSet<&str> = queue.iter().map(|c| c.name).collect();
    while let Some(eager) = queue.pop() {
        for service in eager.inject {
            for p in candidates.iter().filter(|p| !p.disabled && p.name != eager.name) {
                if out[p.name] == Startup::Deferred && p.provide.contains(&service.as_str()) {
                    out.insert(p.name.to_string(), Startup::Promoted { needed_by: eager.name.to_string() });
                    if seen.insert(p.name) {
                        queue.push(p);
                    }
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c<'a>(name: &'a str, deferred: bool, inject: &'a [String], provide: &[&'a str]) -> Candidate<'a> {
        Candidate { name, deferred, forced: None, inject, provide: provide.to_vec(), disabled: false }
    }

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn deferred_stays_deferred_when_nobody_eager_needs_it() {
        let none = s(&[]);
        let p = phases(&[c("ui", false, &none, &["ui"]), c("review", true, &none, &["review"])]);
        assert_eq!(p["ui"], Startup::Eager);
        assert_eq!(p["review"], Startup::Deferred);
    }

    #[test]
    fn a_deferred_provider_an_eager_plugin_requires_is_promoted_transitively() {
        let needs_review = s(&["review"]);
        let needs_query = s(&["query"]);
        let none = s(&[]);
        let p = phases(&[
            c("mine", false, &needs_review, &[]),
            c("review", true, &needs_query, &["review"]),
            c("query", true, &none, &["query"]),
            c("copy", true, &none, &["copy"]),
        ]);
        assert_eq!(p["review"], Startup::Promoted { needed_by: "mine".into() });
        assert_eq!(p["query"], Startup::Promoted { needed_by: "review".into() });
        assert_eq!(p["copy"], Startup::Deferred);
    }

    #[test]
    fn a_deferred_consumer_does_not_promote_and_disabled_plugins_count_for_nothing() {
        let needs_query = s(&["query"]);
        let none = s(&[]);
        let mut off = c("off", false, &needs_query, &[]);
        off.disabled = true;
        let p = phases(&[c("review", true, &needs_query, &[]), c("query", true, &none, &["query"]), off]);
        assert_eq!(p["review"], Startup::Deferred);
        assert_eq!(p["query"], Startup::Deferred);
    }

    #[test]
    fn required_and_package_plugins_stay_eager_and_promote_what_they_need() {
        let needs_query = s(&["query"]);
        let none = s(&[]);
        let mut pkg = c("pkg-plugin", true, &needs_query, &[]);
        pkg.forced = Some("package");
        let p = phases(&[pkg, c("query", true, &none, &["query"])]);
        assert_eq!(p["pkg-plugin"], Startup::Forced { reason: "package" });
        assert_eq!(p["query"], Startup::Promoted { needed_by: "pkg-plugin".into() });
    }
}
