//! Dependency resolution: topological order of definitions and the dependents of a plugin.

use std::collections::HashSet;

use crate::{Kernel, PluginDef};

impl Kernel {
    /// Topologically sort definitions. Required injections are hard edges (every provider of
    /// an injected service applies first); optional injections only adjust the order and are
    /// skipped when they would close a cycle. Plugins caught in a required cycle (or depending
    /// on one) are returned as failures — the rest still start (error isolation, SPEC §3.2).
    pub fn resolve_partial(defs: &[PluginDef]) -> (Vec<usize>, Vec<(usize, String)>) {
        let n = defs.len();
        let mut adj: Vec<HashSet<usize>> = vec![HashSet::new(); n];
        let providers = |s: &String, i: usize| -> Vec<usize> {
            defs.iter().enumerate().filter(|(j, p)| *j != i && p.provide.contains(s)).map(|(j, _)| j).collect()
        };
        for (i, d) in defs.iter().enumerate() {
            for s in &d.inject {
                for j in providers(s, i) {
                    adj[j].insert(i);
                }
            }
        }
        fn kahn(adj: &[HashSet<usize>], alive: &[bool]) -> Vec<usize> {
            let n = adj.len();
            let mut indeg = vec![0usize; n];
            for (j, v) in adj.iter().enumerate() {
                if alive[j] {
                    for &k in v {
                        indeg[k] += 1;
                    }
                }
            }
            let mut ready: std::collections::BTreeSet<usize> = (0..n).filter(|&i| alive[i] && indeg[i] == 0).collect();
            let mut order = Vec::with_capacity(n);
            while let Some(&i) = ready.iter().next() {
                ready.remove(&i);
                order.push(i);
                for &k in &adj[i] {
                    indeg[k] -= 1;
                    if indeg[k] == 0 && alive[k] {
                        ready.insert(k);
                    }
                }
            }
            order
        }
        // pass 1: required edges only decide who fails (cycle members and their dependents)
        let all = vec![true; n];
        let ok_order = kahn(&adj, &all);
        let mut alive = vec![false; n];
        for &i in &ok_order {
            alive[i] = true;
        }
        let stuck: Vec<usize> = (0..n).filter(|&i| !alive[i]).collect();
        // pass 2: add optional edges between surviving plugins when they don't close a cycle
        fn reaches(adj: &[HashSet<usize>], from: usize, to: usize) -> bool {
            let mut stack = vec![from];
            let mut seen = HashSet::new();
            while let Some(x) = stack.pop() {
                if x == to {
                    return true;
                }
                if seen.insert(x) {
                    stack.extend(adj[x].iter().copied());
                }
            }
            false
        }
        for (i, d) in defs.iter().enumerate() {
            if !alive[i] {
                continue;
            }
            for s in &d.optional {
                for j in providers(s, i) {
                    if alive[j] && !adj[j].contains(&i) && !reaches(&adj, i, j) {
                        adj[j].insert(i);
                    }
                }
            }
        }
        let order = kahn(&adj, &alive);
        let names: Vec<&str> = stuck.iter().map(|&i| defs[i].name.as_str()).collect();
        let failed = stuck
            .iter()
            .map(|&i| (i, format!("circular plugin dependency (involving {})", names.join(", "))))
            .collect();
        (order, failed)
    }

    /// Strict variant: any cycle is an error.
    pub fn resolve(defs: &[PluginDef]) -> anyhow::Result<Vec<usize>> {
        let (order, failed) = Self::resolve_partial(defs);
        if let Some((_, e)) = failed.first() {
            anyhow::bail!("{e}");
        }
        Ok(order)
    }

    /// Names of active plugins that (transitively) depend on `name`.
    pub(crate) fn dependents(&self, name: &str) -> Vec<String> {
        let st = self.st();
        let defs = &st.defs;
        let mut out: Vec<String> = vec![];
        let mut frontier = vec![name.to_string()];
        while let Some(cur) = frontier.pop() {
            let Some(cd) = defs.iter().find(|d| d.name == cur) else { continue };
            for d in defs {
                if d.name == cur || out.contains(&d.name) || d.name == name {
                    continue;
                }
                if d.inject.iter().chain(d.optional.iter()).any(|s| cd.provide.contains(s)) {
                    out.push(d.name.clone());
                    frontier.push(d.name.clone());
                }
            }
        }
        out
    }
}
