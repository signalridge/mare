//! Directory listing, walking, and glob matching for `mare.fs`.

use std::path::Path;

use mare_shared::lua::rt_err;

pub(super) struct WalkOpts {
    pub(super) hidden: bool,
    pub(super) gitignore: bool,
    pub(super) max_depth: Option<usize>,
    pub(super) limit: usize,
    pub(super) glob: Option<globset::GlobSet>,
    pub(super) dirs: bool,
}

pub(super) fn walk(root: &Path, o: &WalkOpts) -> Vec<String> {
    let mut b = ignore::WalkBuilder::new(root);
    b.hidden(!o.hidden).git_ignore(o.gitignore).git_global(o.gitignore).git_exclude(o.gitignore).ignore(o.gitignore);
    b.max_depth(o.max_depth);
    b.filter_entry(|e| e.file_name() != ".git");
    let mut out = Vec::new();
    for e in b.build().flatten() {
        if e.depth() == 0 {
            continue;
        }
        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if is_dir && !o.dirs {
            continue;
        }
        let rel = e.path().strip_prefix(root).unwrap_or(e.path());
        let rel_s = rel.to_string_lossy().into_owned();
        if let Some(g) = &o.glob
            && !g.is_match(rel)
        {
            continue;
        }
        out.push(if is_dir { format!("{rel_s}/") } else { rel_s });
        if out.len() >= o.limit {
            break;
        }
    }
    out
}

pub(super) fn build_glob(patterns: &[String]) -> mlua::Result<globset::GlobSet> {
    let mut gb = globset::GlobSetBuilder::new();
    for p in patterns {
        let g = globset::GlobBuilder::new(p).literal_separator(false).build().map_err(rt_err)?;
        gb.add(g);
    }
    gb.build().map_err(rt_err)
}

pub(super) fn list_dir_entries(
    dir: &Path,
    policy: Option<&crate::ossandbox::Policy>,
    strict: bool,
) -> std::io::Result<Vec<(String, bool)>> {
    let rd = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if strict => return Err(e),
        Err(_) => return Ok(Vec::new()),
    };
    let mut v = Vec::new();
    for entry in rd {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) if strict => return Err(e),
            Err(_) => continue,
        };
        let path = entry.path();
        if policy.is_some_and(|p| !p.can_read(&path)) {
            if strict {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("read_dir blocked by policy for {}", path.display()),
                ));
            }
            continue;
        }
        v.push((entry.file_name().to_string_lossy().into_owned(), path.is_dir()));
    }
    Ok(v)
}
