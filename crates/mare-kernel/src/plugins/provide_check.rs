//! Static single-slot check (batch-10 §2.3): before the tree is built, two enabled definitions
//! that are responsible for the same service ([`PluginDef::services`]: `provide` plus what an
//! `override = true` definition took over) are a conflict. The later one in load order is refused
//! (its row is disabled, `rows.rs`) and both files are named, instead of waiting for the runtime
//! `service "x" has been registered`, which stays as the backstop. Same-name replacement keeps its
//! C9 meaning (`overrides.rs`): it merges definitions before this check ever sees them.

use crate::PluginDef;

/// The later definition `refused` provides `service`, which `kept` (earlier in load order) provides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProvideConflict {
    pub service: String,
    pub refused: String,
    pub refused_file: String,
    pub kept: String,
    pub kept_file: String,
}

impl ProvideConflict {
    /// The problem shown in `mare doctor` / `/plugins`: both plugins and both files.
    pub fn message(&self) -> String {
        format!(
            "plugin {} ({}) not loaded: service {} is already provided by plugin {} ({})",
            self.refused, self.refused_file, self.service, self.kept, self.kept_file
        )
    }

    /// The short reason kept on the refused row (`--dump`).
    pub fn reason(&self) -> String {
        format!("provides {} already provided by {} ({})", self.service, self.kept, self.kept_file)
    }
}

/// Where a definition came from, for the messages.
fn file(d: &PluginDef) -> String {
    match &d.source.path {
        Some(p) => p.display().to_string(),
        None => format!("<{}>", d.source.origin.as_str()),
    }
}

/// Check `defs` (merged, in load order). A refused definition is out: it claims none of its
/// services, so a third definition providing the same name conflicts with the first, not with it.
pub(crate) fn check(defs: &[PluginDef]) -> Vec<ProvideConflict> {
    check_by(defs.iter().map(|d| (d.name.as_str(), file(d), d.services())))
}

fn check_by<'a>(defs: impl Iterator<Item = (&'a str, String, Vec<String>)>) -> Vec<ProvideConflict> {
    let mut owner: Vec<(String, &'a str, String)> = Vec::new(); // (service, plugin, file)
    let mut out = Vec::new();
    for (name, path, services) in defs {
        let clash = services.iter().find_map(|s| owner.iter().find(|(svc, _, _)| svc == s).map(|o| (s, o)));
        if let Some((service, (_, kept, kept_file))) = clash {
            out.push(ProvideConflict {
                service: service.clone(),
                refused: name.to_string(),
                refused_file: path,
                kept: kept.to_string(),
                kept_file: kept_file.clone(),
            });
            continue;
        }
        for s in services {
            owner.push((s, name, path.clone()));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn defs(list: &[(&'static str, &'static str, &[&str])]) -> Vec<(&'static str, String, Vec<String>)> {
        list.iter().map(|(n, f, s)| (*n, f.to_string(), s.iter().map(|x| x.to_string()).collect())).collect()
    }

    #[test]
    fn no_conflict_when_every_service_has_one_provider() {
        let d = defs(&[("a", "a.lua", &["x"]), ("b", "b.lua", &["y", "z"]), ("c", "c.lua", &[])]);
        assert!(check_by(d.into_iter()).is_empty());
    }

    #[test]
    fn the_later_provider_is_refused_and_both_files_are_named() {
        let d = defs(&[("builtin-x", "<builtin>", &["x"]), ("user-x", "/u/plugins/x/init.lua", &["w", "x"])]);
        let c = check_by(d.into_iter());
        assert_eq!(
            c,
            vec![ProvideConflict {
                service: "x".into(),
                refused: "user-x".into(),
                refused_file: "/u/plugins/x/init.lua".into(),
                kept: "builtin-x".into(),
                kept_file: "<builtin>".into(),
            }]
        );
        assert_eq!(
            c[0].message(),
            "plugin user-x (/u/plugins/x/init.lua) not loaded: service x is already provided by plugin builtin-x (<builtin>)"
        );
    }

    #[test]
    fn a_refused_definition_claims_none_of_its_services() {
        // b is refused for x, so its y stays free and c's y is fine; c's x conflicts with a
        let d = defs(&[("a", "a", &["x"]), ("b", "b", &["x", "y"]), ("c", "c", &["y"]), ("d", "d", &["x"])]);
        let c = check_by(d.into_iter());
        let pairs: Vec<(String, String, String)> = c.into_iter().map(|c| (c.refused, c.service, c.kept)).collect();
        assert_eq!(pairs, vec![("b".into(), "x".into(), "a".into()), ("d".into(), "x".into(), "a".into())]);
    }
}
