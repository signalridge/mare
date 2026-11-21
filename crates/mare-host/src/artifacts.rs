//! Top-level aggregation of persistence artifact registries across all owner crates
//! (SPEC §3.6.1, M5 R6).

use std::fmt::Write as _;
use std::path::Path;

#[cfg(unix)]
use mare_shared::artifact::glob_match;
use mare_shared::artifact::{Artifact, ArtifactId, Root};

/// Every persistence artifact slice contributed by its owning crate.
const REGISTRY_SLICES: &[&[Artifact]] = &[
    mare_shared::ARTIFACTS,
    mare_store::ARTIFACTS,
    mare_config::ARTIFACTS,
    mare_pkg::ARTIFACTS,
    mare_kernel::ARTIFACTS,
    mare_binding::ARTIFACTS,
];

/// Aggregate every registered persistence artifact across the workspace.
pub fn all() -> Vec<&'static Artifact> {
    let mut out = Vec::new();
    for slice in REGISTRY_SLICES {
        out.extend(slice.iter());
    }
    out
}

/// Look up an artifact row by [`ArtifactId`].
pub fn get(id: ArtifactId) -> Option<&'static Artifact> {
    all().into_iter().find(|a| a.id == id)
}

/// Render the Markdown table embedded into `SPEC.md` §3.6.1 (`render_spec_table`).
pub fn render_spec_table() -> String {
    let mut out = String::from(
        "| ID | 根 / 模式（含旁路） | 归属 | 格式 · 版本 | 写入 · 锁 | 损坏策略 | 权限 | 上界 | 内容 |\n\
         |---|---|---|---|---|---|---|---|---|\n",
    );
    for a in all() {
        let version = a.version.map_or_else(|| "None".to_string(), |v| v.to_string());
        let sidecars =
            if a.sidecars.is_empty() { String::new() } else { format!(" (+ `{}`)", a.sidecars.join("`, `")) };
        let mode = match a.mode {
            mare_shared::paths::WriteMode::Private => "Private (0600)",
            mare_shared::paths::WriteMode::Shared => "Shared (0644)",
        };
        let _ = writeln!(
            out,
            "| `{}` | {} `{}`{} | `{}` | {} · {} | {} · {} | {} | {} | {} | {} |",
            a.id.as_str(),
            a.root.as_str(),
            a.pattern,
            sidecars,
            a.owner,
            a.format.as_str(),
            version,
            a.write.as_str(),
            a.lock.display(),
            a.corrupt.as_str(),
            mode,
            a.bound.display(),
            a.content.as_str(),
        );
    }
    out
}

/// C2 directory closure check: verify every file left under `home/state` and `home/cache` matches
/// a registered [`Artifact`] pattern and has Unix permissions consistent with its `mode`.
/// `known_mode_gaps` lists `(root, rel_glob, reason)` exceptions for legacy writers not yet fixed
/// in M5-R6 (must be shrunk and deleted as gaps close).
pub fn assert_registered(home: &Path, known_mode_gaps: &[(Root, &str, &str)]) -> Result<(), String> {
    let artifacts = all();
    let mut errors = Vec::new();
    for (root, sub) in [(Root::State, "state"), (Root::Cache, "cache")] {
        let base = home.join(sub);
        if !base.exists() {
            continue;
        }
        walk_root(&base, &base, root, &artifacts, known_mode_gaps, &mut errors)?;
    }
    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!("assert_registered({}) found violation(s):\n{}", home.display(), errors.join("\n")))
    }
}

fn walk_root(
    base: &Path,
    dir: &Path,
    root: Root,
    artifacts: &[&'static Artifact],
    known_mode_gaps: &[(Root, &str, &str)],
    errors: &mut Vec<String>,
) -> Result<(), String> {
    let entries = std::fs::read_dir(dir).map_err(|e| format!("read_dir {}: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("dir_entry {}: {e}", dir.display()))?;
        let path = entry.path();
        let meta = std::fs::symlink_metadata(&path).map_err(|e| format!("metadata {}: {e}", path.display()))?;
        let rel = path.strip_prefix(base).map_err(|e| e.to_string())?.to_string_lossy().replace('\\', "/");
        if meta.is_dir() {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let perm = meta.permissions().mode() & 0o777;
                let exempted = known_mode_gaps.iter().any(|(r, pat, _)| *r == root && glob_match(pat, &rel));
                if perm != 0o700 && !exempted {
                    errors.push(format!("dir {}:{rel} has mode {perm:04o} (expected 0700)", root.as_str()));
                }
            }
            walk_root(base, &path, root, artifacts, known_mode_gaps, errors)?;
            continue;
        }
        let matched: Vec<&'static Artifact> = artifacts.iter().copied().filter(|a| a.matches_rel(root, &rel)).collect();
        if matched.is_empty() {
            errors.push(format!("unregistered file {}:{rel}", root.as_str()));
            continue;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perm = meta.permissions().mode() & 0o777;
            let exempted = known_mode_gaps.iter().any(|(r, pat, _)| *r == root && glob_match(pat, &rel));
            let expected = matched[0].mode.unix_mode();
            if perm != expected && !exempted {
                errors.push(format!(
                    "file {}:{rel} (artifact {}) has mode {perm:04o} (expected {expected:04o})",
                    root.as_str(),
                    matched[0].id.as_str()
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_artifact_id_is_registered_once() {
        let items = all();
        assert_eq!(items.len(), 25, "update exhaustive count when adding/removing ArtifactId");
        let mut seen = HashSet::new();
        for a in items {
            assert!(seen.insert(a.id), "duplicate artifact registration for {:?}", a.id);
        }
    }
}
