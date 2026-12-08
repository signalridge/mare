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
    let mut provider: std::collections::HashMap<&str, usize> = std::collections::HashMap::with_capacity(defs.len());
    for (idx, (_, _, services, _)) in defs.iter().enumerate() {
        for s in services {
            provider.entry(s.as_str()).or_insert(idx);
        }
    }
    let edges: Vec<Vec<usize>> = defs
        .iter()
        .map(|(_, _, _, inject)| inject.iter().filter_map(|s| provider.get(s.as_str()).copied()).collect())
        .collect();
    let mut out = Vec::new();
    let mut stack: Vec<(usize, usize)> = Vec::new();
    let mut seen = vec![false; defs.len()];
    for start in 0..defs.len() {
        if edges[start].is_empty() {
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

    #[test]
    fn plugins_on_an_inject_cycle_are_found_with_their_path() {
        let d = |n: &'static str, provide: &[&str], inject: &[&str]| {
            (
                n,
                format!("<{n}>"),
                provide.iter().map(|s| s.to_string()).collect(),
                inject.iter().map(|s| s.to_string()).collect(),
            )
        };
        let found = cycles_by(
            vec![d("a", &["x"], &["y"]), d("b", &["y"], &["x"]), d("c", &["z"], &["x"]), d("self", &["s"], &["s"])]
                .into_iter(),
        );
        let names: Vec<_> = found.iter().map(|c| (c.plugin.as_str(), c.path.join(">"))).collect();
        assert_eq!(names, [("a", "a>b>a".to_string()), ("b", "b>a>b".to_string()), ("self", "self>self".to_string())]);
        assert!(cycles_by(vec![d("a", &["x"], &["missing"]), d("b", &["y"], &["x"])].into_iter()).is_empty());
    }
}
