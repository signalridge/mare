//! Static inject-cycle check: before the tree is built, a definition on a cycle of required
//! injects (`plugin` injects a service whose provider, following injects, leads back to it,
//! including a definition that injects its own service) would leave every member PENDING for good.
//! The host refuses cycle members statically (`rows.rs`, `reload.rs`).

use crate::PluginDef;

/// Where a definition came from, for the messages.
fn file(d: &PluginDef) -> String {
    match &d.source.path {
        Some(p) => p.display().to_string(),
        None => format!("<{}>", d.source.origin.as_str()),
    }
}

/// A definition on a cycle of required injects: `plugin`
/// injects a service whose provider, following injects, leads back to it (a definition that
/// injects its own service included). Cordis would leave every member PENDING for good, so the
/// host refuses them statically.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InjectCycle {
    pub plugin: String,
    pub file: String,
    /// the cycle as plugin names, starting and ending with `plugin`
    pub path: Vec<String>,
}

impl InjectCycle {
    pub fn message(&self) -> String {
        format!("plugin {} ({}) not loaded: dependency cycle {}", self.plugin, self.file, self.path.join(" -> "))
    }

    pub fn reason(&self) -> String {
        format!("dependency cycle {}", self.path.join(" -> "))
    }
}

/// The definitions of `defs` that sit on a cycle of required injects (each inject goes to the
/// definition providing that service; a service nobody provides is no edge).
pub(crate) fn cycles(defs: &[&PluginDef]) -> Vec<InjectCycle> {
    cycles_by(defs.iter().map(|d| (d.name.as_str(), file(d), d.services(), d.inject.clone())))
}

fn cycles_by<'a>(defs: impl Iterator<Item = (&'a str, String, Vec<String>, Vec<String>)>) -> Vec<InjectCycle> {
    let defs: Vec<_> = defs.collect();
    let mut providers: std::collections::HashMap<&str, Vec<usize>> =
        std::collections::HashMap::with_capacity(defs.len());
    for (idx, (_, _, services, _)) in defs.iter().enumerate() {
        for s in services {
            providers.entry(s.as_str()).or_default().push(idx);
        }
    }
    // Greatest-fixpoint activatability: a plugin can activate once every injected service either
    // has no declared provider (external/missing/disabled) or has at least one activatable provider.
    let mut activatable = vec![false; defs.len()];
    loop {
        let mut progressed = false;
        for (idx, (_, _, _, inject)) in defs.iter().enumerate() {
            if activatable[idx] {
                continue;
            }
            let ready = inject
                .iter()
                .all(|s| providers.get(s.as_str()).is_none_or(|list| list.iter().any(|&p| activatable[p])));
            if ready {
                activatable[idx] = true;
                progressed = true;
            }
        }
        if !progressed {
            break;
        }
    }
    let edges: Vec<Vec<usize>> = defs
        .iter()
        .enumerate()
        .map(|(idx, (_, _, _, inject))| {
            if activatable[idx] {
                return Vec::new();
            }
            let mut targets = Vec::new();
            for s in inject {
                if let Some(list) = providers.get(s.as_str()) {
                    for &p in list {
                        if !activatable[p] && !targets.contains(&p) {
                            targets.push(p);
                        }
                    }
                }
            }
            targets
        })
        .collect();
    let mut out = Vec::new();
    let mut stack: Vec<(usize, usize)> = Vec::new();
    let mut seen = vec![false; defs.len()];
    for start in 0..defs.len() {
        if activatable[start] || edges[start].is_empty() {
            continue;
        }
        // a path from `start` back to itself (depth-first, each node once per search)
        stack.clear();
        stack.push((start, 0));
        seen.fill(false);
        let mut found = None;
        while let Some(&(node, next)) = stack.last() {
            if next >= edges[node].len() {
                stack.pop();
                continue;
            }
            stack.last_mut().expect("non-empty").1 += 1;
            let to = edges[node][next];
            if to == start {
                found = Some(stack.iter().map(|(n, _)| *n).collect::<Vec<_>>());
                break;
            }
            if !seen[to] {
                seen[to] = true;
                stack.push((to, 0));
            }
        }
        if let Some(path) = found {
            let mut names: Vec<String> = path.iter().map(|&n| defs[n].0.to_string()).collect();
            names.push(defs[start].0.to_string());
            out.push(InjectCycle { plugin: defs[start].0.to_string(), file: defs[start].1.clone(), path: names });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn def(n: &'static str, provide: &[&str], inject: &[&str]) -> (&'static str, String, Vec<String>, Vec<String>) {
        (
            n,
            format!("<{n}>"),
            provide.iter().map(|s| s.to_string()).collect(),
            inject.iter().map(|s| s.to_string()).collect(),
        )
    }

    #[test]
    fn plugins_on_an_inject_cycle_are_found_with_their_path() {
        let found = cycles_by(
            vec![
                def("a", &["x"], &["y"]),
                def("b", &["y"], &["x"]),
                def("c", &["z"], &["x"]),
                def("self", &["s"], &["s"]),
            ]
            .into_iter(),
        );
        let names: Vec<_> = found.iter().map(|c| (c.plugin.as_str(), c.path.join(">"))).collect();
        assert_eq!(names, [("a", "a>b>a".to_string()), ("b", "b>a>b".to_string()), ("self", "self>self".to_string())]);
        assert!(cycles_by(vec![def("a", &["x"], &["missing"]), def("b", &["y"], &["x"])].into_iter()).is_empty());
    }

    #[test]
    fn enabled_cyclic_provider_plus_valid_alternative_provider_is_not_refused() {
        // `cyc_x` precedes `alt_x` in load order and would form `cyc_x -> y_prov -> cyc_x` if
        // only the first provider of `x` were considered, but `alt_x` provides `x` cleanly.
        let found = cycles_by(
            vec![
                def("cyc_x", &["x"], &["y"]),
                def("y_prov", &["y"], &["x"]),
                def("alt_x", &["x"], &[]),
                def("user", &[], &["x"]),
            ]
            .into_iter(),
        );
        assert!(found.is_empty(), "valid alternative provider keeps everyone activatable: {found:?}");
    }

    #[test]
    fn true_unactivatable_cycle_with_multiple_broken_providers_is_refused() {
        let found = cycles_by(
            vec![
                def("a1", &["x"], &["y"]),
                def("a2", &["x"], &["z"]),
                def("b", &["y"], &["x"]),
                def("c", &["z"], &["x"]),
                def("downstream", &["d"], &["x"]),
            ]
            .into_iter(),
        );
        let refused: Vec<_> = found.iter().map(|c| c.plugin.as_str()).collect();
        assert_eq!(refused, ["a1", "a2", "b", "c"]);
    }
}
