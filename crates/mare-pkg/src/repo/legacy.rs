//! The old name-only checkout layout: moved once, empty parents pruned.

use crate::*;

/// Move checkouts from the old name-only layout (`<data>/packages/<name>`) to
/// `<data>/packages/<host>/<path>`, once: afterwards the old directory is gone.
pub(crate) fn migrate_legacy(specs: &[PackageSpec]) {
    for s in specs.iter().filter(|s| s.dir.is_none()) {
        migrate_legacy_one(&s.name, &s.url);
    }
}

pub(crate) fn migrate_legacy_one(name: &str, url: &str) {
    let Some(old) = source::legacy_checkout_dir(name) else { return };
    let new = checkout_dir(url);
    if old == new || !old.join(".git").exists() || new.join(".git").exists() || new.starts_with(&old) {
        return;
    }
    // a move that fails leaves the old checkout: a fresh clone follows and `clean` removes it
    let moved = new.parent().is_some_and(|p| std::fs::create_dir_all(p).is_ok()) && std::fs::rename(&old, &new).is_ok();
    if moved {
        prune_empty_parents(&old);
    }
}

/// Remove now-empty directories from `p`'s parent up to the packages root.
pub(crate) fn prune_empty_parents(p: &Path) {
    let root = mare_shared::paths::packages_dir();
    let mut cur = p.parent();
    while let Some(d) = cur {
        if d == root || !d.starts_with(&root) || std::fs::remove_dir(d).is_err() {
            break;
        }
        cur = d.parent();
    }
}
