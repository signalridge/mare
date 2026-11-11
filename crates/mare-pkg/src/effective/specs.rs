//! Enabled and disabled packages in load order (dependencies first).

use crate::extras::enabled::implicit_extra_specs;
use crate::spec::{declarations, is_disabled, parse_any, parse_spec};
use crate::*;

/// Enabled packages in load order: dependencies (declared, or from a package's
/// `mare-pkg.toml`) before the packages that need them, otherwise declaration order (lazy.nvim;
/// no priority table). Includes the packages enabled extras need.
pub fn specs(cfg: &serde_json::Value) -> Vec<PackageSpec> {
    let o = PkgOptions::from_config(cfg);
    let decl = declarations(cfg);
    // an explicit `enabled = false` in init.lua wins over anything extras would add
    let disabled: BTreeSet<String> = decl
        .iter()
        .filter(|t| is_disabled(t))
        .filter_map(|t| t.get("name").and_then(|v| v.as_str()).map(str::to_string))
        .collect();
    let mut list: Vec<PackageSpec> = decl.iter().filter_map(|t| parse_spec(t, &o)).collect();
    for extra in implicit_extra_specs(cfg).0 {
        if disabled.contains(&extra.name) {
            continue;
        }
        match list.iter_mut().find(|s| s.name == extra.name) {
            // declared in init.lua too: keep that declaration, enable the extras' plugins as well
            Some(s) => {
                if let (Some(only), Some(add)) = (s.only.as_mut(), extra.only) {
                    for p in add {
                        if !only.contains(&p) {
                            only.push(p);
                        }
                    }
                }
            }
            None => list.push(extra),
        }
    }
    // a package's own manifest may name dependencies too: they order the load
    for s in &mut list {
        let root = s.root();
        if let Ok(Some(m)) = manifest(&root) {
            for d in m.dependencies {
                if !s.dependencies.contains(&d) {
                    s.dependencies.push(d);
                }
            }
        }
    }
    order(list)
}

/// Declared packages that are disabled (`enabled = false`, or only needed by a disabled one):
/// not installed or loaded, but listed and kept in the lock.
pub fn disabled_specs(cfg: &serde_json::Value) -> Vec<PackageSpec> {
    let o = PkgOptions::from_config(cfg);
    declarations(cfg).iter().filter(|t| is_disabled(t)).filter_map(|t| parse_any(t, &o)).collect()
}

/// Every declared package name, enabled or not (lock entries of these are kept).
pub(crate) fn declared_names(cfg: &serde_json::Value) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = specs(cfg).into_iter().filter(|s| s.dir.is_none()).map(|s| s.name).collect();
    out.extend(disabled_specs(cfg).into_iter().filter(|s| s.dir.is_none()).map(|s| s.name));
    out
}

/// Topological order over `dependencies`, stable for everything else.
fn order(list: Vec<PackageSpec>) -> Vec<PackageSpec> {
    let mut out: Vec<PackageSpec> = vec![];
    let mut visiting = BTreeSet::new();
    fn visit(i: usize, list: &[PackageSpec], out: &mut Vec<PackageSpec>, visiting: &mut BTreeSet<usize>) {
        if out.iter().any(|s| s.name == list[i].name) || !visiting.insert(i) {
            return; // done, or a cycle (keeps declaration order)
        }
        for d in &list[i].dependencies {
            if let Some(j) = list.iter().position(|s| &s.name == d) {
                visit(j, list, out, visiting);
            }
        }
        if !out.iter().any(|s| s.name == list[i].name) {
            out.push(list[i].clone());
        }
    }
    for i in 0..list.len() {
        visit(i, &list, &mut out, &mut visiting);
    }
    out
}
