//! Enabled extras: extras.json plus init.lua's hand declarations, closed over what each needs,
//! conflicts skipped; recommendations; toggling; the packages they bring along.

use super::catalog::catalog_spec;
use super::state::write_extras;
use crate::spec::{declarations, is_disabled, parse_any};
use crate::*;

/// One extra: a plugin of a catalog with its manifest.
#[derive(Debug, Clone, Serialize)]
pub struct Extra {
    /// `category.name`
    pub name: String,
    pub plugin: String,
    /// the catalog repository it comes from
    pub source: String,
    pub category: String,
    pub description: String,
    pub required: Vec<String>,
    pub optional: Vec<String>,
    pub conflicts: Vec<String>,
    /// extras this one needs
    pub extras: Vec<String>,
    /// enabled extras that need this one
    pub needed_by: Vec<String>,
    pub enabled: bool,
    /// false when init.lua declares it by hand (the panel doesn't toggle it)
    pub managed: bool,
    pub recommended: bool,
    /// a Lua file returning `function(ctx) -> bool` (evaluated by the pkg plugin)
    pub recommend_lua: Option<String>,
    pub version: Option<String>,
    pub news: Option<String>,
}

/// A marker file of the project, from `cwd` up to the filesystem root; `.git` as Git discovers a
/// repository (an invalid `.git` file means none).
fn has_root_marker(cwd: &Path, markers: &[String]) -> bool {
    markers.iter().any(|m| {
        if m == ".git" {
            mare_shared::git::git_root(cwd).is_some()
        } else {
            cwd.ancestors().any(|d| d.join(m).exists())
        }
    })
}

fn on_path(cmd: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| {
        std::env::split_paths(&p).any(|d| {
            let f = d.join(cmd);
            f.is_file() || (cfg!(windows) && d.join(format!("{cmd}.exe")).is_file())
        })
    })
}

/// Extras enabled by hand in init.lua: a catalog repository declared with `only` naming the
/// extra's plugin (or without `only`: all of them). Not managed by the panel.
fn hand_enabled(cfg: &serde_json::Value, cat: &[CatalogEntry]) -> BTreeSet<String> {
    let o = PkgOptions::from_config(cfg);
    let mut out = BTreeSet::new();
    for t in declarations(cfg) {
        if is_disabled(&t) {
            continue;
        }
        let Some(s) = parse_any(&t, &o) else { continue };
        for e in cat {
            let repo_url = source::expand(&e.repo, DEFAULT_URL_FORMAT);
            if (s.name == e.repo || s.url == repo_url) && s.only.as_ref().is_none_or(|only| only.contains(&e.plugin()))
            {
                out.insert(e.name.clone());
            }
        }
    }
    out
}

/// Enabled extras with the reasons: the extras.json list plus init.lua's hand declarations,
/// closed over the extras each needs; conflicting ones are skipped (the later one, with a
/// notice). Returns (enabled, needed_by, notices).
#[allow(clippy::type_complexity)]
fn effective_extras(
    cfg: &serde_json::Value,
    cat: &[CatalogEntry],
    listed: &[String],
) -> (Vec<String>, BTreeMap<String, Vec<String>>, Vec<String>) {
    let mut wanted: Vec<String> = listed.to_vec();
    wanted.extend(hand_enabled(cfg, cat));
    let mut needed_by: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut i = 0;
    while i < wanted.len() {
        let e = wanted[i].clone();
        if let Some(c) = cat.iter().find(|c| c.name == e) {
            for dep in &c.manifest.extras {
                needed_by.entry(dep.clone()).or_default().push(e.clone());
                if !wanted.contains(dep) {
                    wanted.push(dep.clone());
                }
            }
        }
        i += 1;
    }
    let conflicts_of =
        |n: &str| cat.iter().find(|c| c.name == n).map(|c| c.manifest.conflicts.clone()).unwrap_or_default();
    let mut on: Vec<String> = vec![];
    let mut notices = vec![];
    for e in wanted {
        if on.contains(&e) {
            continue;
        }
        let clash = on.iter().find(|o| conflicts_of(&e).contains(o) || conflicts_of(o).contains(&e)).cloned();
        match clash {
            Some(o) => notices.push(format!("extra {e} skipped: it conflicts with the enabled extra {o}")),
            None => on.push(e),
        }
    }
    (on, needed_by, notices)
}

/// The catalog with enabled / recommended flags for this project. Recommended: its `root`
/// markers are found from `cwd` up, or a `cmd` is on PATH; never one that conflicts with an
/// enabled extra (LazyVim `util/extras.lua:118`). Only a mark — nothing is installed.
pub fn extras(cwd: &Path) -> Result<Vec<Extra>> {
    extras_for(cwd, &serde_json::json!({}))
}

pub fn extras_for(cwd: &Path, cfg: &serde_json::Value) -> Result<Vec<Extra>> {
    let listed = read_extras()?.extras;
    let cat = catalog_for(cfg);
    let hand = hand_enabled(cfg, &cat);
    let (enabled, needed_by, _) = effective_extras(cfg, &cat, &listed);
    let conflicts_enabled = |name: &str, m: &Manifest| {
        m.conflicts.iter().any(|c| enabled.contains(c))
            || cat.iter().any(|o| enabled.contains(&o.name) && o.manifest.conflicts.iter().any(|c| c == name))
    };
    Ok(cat
        .iter()
        .map(|c| {
            let (name, dir, m) = (&c.name, &c.dir, &c.manifest);
            let on = enabled.contains(name);
            let rec = m.recommended.as_ref().is_some_and(|r| {
                (!r.root.is_empty() && has_root_marker(cwd, &r.root)) || r.cmd.iter().any(|c| on_path(c))
            }) && !on
                && !conflicts_enabled(name, m);
            let news = dir.join("NEWS.md");
            Extra {
                name: name.clone(),
                plugin: c.plugin(),
                source: c.repo.clone(),
                category: m.category.clone().unwrap_or_default(),
                description: m.description.clone().unwrap_or_default(),
                required: m.packages.required.clone(),
                optional: m.packages.optional.clone(),
                conflicts: m.conflicts.clone(),
                extras: m.extras.clone(),
                needed_by: needed_by.get(name).cloned().unwrap_or_default(),
                enabled: on,
                managed: !hand.contains(name),
                recommended: rec,
                recommend_lua: m
                    .recommended
                    .as_ref()
                    .and_then(|r| r.lua.as_ref())
                    .map(|l| dir.join(l).to_string_lossy().into_owned()),
                version: m.version.clone(),
                news: news.exists().then(|| news.to_string_lossy().into_owned()),
            }
        })
        .collect())
}

/// Turn an extra on or off in extras.json. Enabling one that conflicts with an enabled extra is
/// refused with the conflict named.
pub fn set_extra(name: &str, on: bool) -> Result<()> {
    set_extra_for(name, on, &serde_json::json!({}))
}

/// [`set_extra`] seeing init.lua: hand-declared extras aren't toggled here, an extra another
/// enabled one needs can't be turned off, conflicts are checked both ways (and for the extras
/// the new one brings along).
pub fn set_extra_for(name: &str, on: bool, cfg: &serde_json::Value) -> Result<()> {
    let _guard = crate::lock::extras_lock_guard()?;
    let mut f = read_extras()?;
    let cat = catalog_for(cfg);
    if hand_enabled(cfg, &cat).contains(name) {
        bail!("{name} is enabled in init.lua (not managed by the panel) — change it there");
    }
    let (enabled, needed_by, _) = effective_extras(cfg, &cat, &f.extras);
    if on {
        let Some(entry) = cat.iter().find(|e| e.name == name) else {
            bail!("no extra named {name} (is {EXTRAS_REPO} installed?)");
        };
        let mut bring = vec![name.to_string()];
        bring.extend(entry.manifest.extras.iter().cloned());
        let conflicts_of =
            |n: &str| cat.iter().find(|c| c.name == n).map(|c| c.manifest.conflicts.clone()).unwrap_or_default();
        for b in &bring {
            for other in enabled.iter().filter(|o| *o != b) {
                if conflicts_of(b).contains(other) || conflicts_of(other).contains(b) {
                    bail!("{b} conflicts with the enabled extra {other} — turn that off first");
                }
            }
        }
        if !f.extras.iter().any(|e| e == name) {
            f.extras.push(name.to_string());
        }
    } else {
        let needers: Vec<&String> =
            needed_by.get(name).map(|v| v.iter().filter(|n| enabled.contains(n)).collect()).unwrap_or_default();
        if !needers.is_empty() {
            let list: Vec<&str> = needers.iter().map(|s| s.as_str()).collect();
            bail!("{name} is needed by {} — turn that off first", list.join(", "));
        }
        f.extras.retain(|e| e != name);
    }
    write_extras(&f)
}

/// Packages the enabled extras need: each catalog repo with just those plugins, plus each
/// extra's required packages (explicit init.lua declarations take precedence in [`specs`]).
/// Also returns notices (conflicting extras skipped). An unreadable extras.json enables
/// nothing (reported by [`problems`]).
pub(crate) fn implicit_extra_specs(cfg: &serde_json::Value) -> (Vec<PackageSpec>, Vec<String>) {
    let Ok(f) = read_extras() else { return (vec![], vec![]) };
    if f.extras.is_empty() {
        return (vec![], vec![]);
    }
    let cat = catalog_for(cfg);
    let (enabled, _, notices) = effective_extras(cfg, &cat, &f.extras);
    let hand = hand_enabled(cfg, &cat);
    let mut plugins: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut required: Vec<String> = vec![];
    for e in enabled.iter().filter(|e| !hand.contains(*e)) {
        match cat.iter().find(|c| &c.name == e) {
            Some(c) => {
                plugins.entry(c.repo.clone()).or_default().push(c.plugin());
                for r in &c.manifest.packages.required {
                    if !required.contains(r) {
                        required.push(r.clone());
                    }
                }
            }
            // catalog not installed yet: enable by the plugin part of the name
            None => plugins
                .entry(EXTRAS_REPO.to_string())
                .or_default()
                .push(e.split_once('.').map(|(_, p)| p).unwrap_or(e).to_string()),
        }
    }
    let mut out: Vec<PackageSpec> = required.iter().filter_map(|r| catalog_spec(r)).collect();
    for (repo, list) in plugins {
        if let Some(mut s) = catalog_spec(&repo) {
            s.only = Some(list);
            s.dependencies = required.clone();
            out.push(s);
        }
    }
    (out, notices)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trust_git_recommendation_requires_a_real_marker() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        assert!(!has_root_marker(&root, &[".git".into()]));
        std::fs::write(root.join("custom.marker"), "").unwrap();
        assert!(has_root_marker(&root, &["custom.marker".into()]));
        std::fs::create_dir_all(root.join(".git/objects")).unwrap();
        std::fs::create_dir_all(root.join(".git/refs")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
        assert!(has_root_marker(&root, &[".git".into()]));
    }
}
