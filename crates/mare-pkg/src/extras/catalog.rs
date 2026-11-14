//! The extras catalogs: their repositories, checkouts and entries; fetching them.

use crate::repo::checkout::{checkout, ensure_clone, fetch, resolve};
use crate::repo::legacy::migrate_legacy_one;
use crate::spec::parse_spec;
use crate::*;

/// The catalog and the packages it names are written by the catalog, not the user: they expand
/// with the default (GitHub) `url_format`, whatever `mare.o.pkg.url_format` says.
pub(super) fn catalog_spec(name: &str) -> Option<PackageSpec> {
    parse_spec(&serde_json::json!({ "name": name }), &PkgOptions::default())
}

/// The catalog repositories: signalridge/mare-plugins, then `mare.o.pkg.extras_sources`.
pub(super) fn catalog_sources(o: &PkgOptions) -> Vec<String> {
    let mut v = vec![EXTRAS_REPO.to_string()];
    for s in &o.extras_sources {
        if !v.contains(s) {
            v.push(s.clone());
        }
    }
    v
}

pub(super) fn catalog_dir_of(repo: &str) -> PathBuf {
    let url = source::expand(repo, DEFAULT_URL_FORMAT);
    migrate_legacy_one(repo, &url);
    checkout_dir(&url)
}

pub(crate) fn catalog_dirs(o: &PkgOptions) -> Vec<PathBuf> {
    catalog_sources(o).iter().map(|r| catalog_dir_of(r)).collect()
}

/// One extra of a catalog.
#[derive(Debug, Clone)]
pub struct CatalogEntry {
    pub name: String,
    pub repo: String,
    pub dir: PathBuf,
    pub manifest: Manifest,
}

impl CatalogEntry {
    pub(super) fn plugin(&self) -> String {
        self.dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
    }
}

/// Every catalog's extras (empty until a catalog is installed); a name seen twice keeps the
/// first catalog's.
pub fn catalog_for(cfg: &serde_json::Value) -> Vec<CatalogEntry> {
    let o = PkgOptions::from_config(cfg);
    let mut out: Vec<CatalogEntry> = vec![];
    for repo in catalog_sources(&o) {
        let root = catalog_dir_of(&repo).join("plugins");
        let mut dirs: Vec<PathBuf> =
            std::fs::read_dir(&root).into_iter().flatten().flatten().map(|e| e.path()).collect();
        dirs.sort();
        for d in dirs {
            let Ok(Some(m)) = manifest(&d) else { continue };
            let Some(cat) = m.category.clone() else { continue };
            let plugin = d.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            let name = format!("{cat}.{plugin}");
            if out.iter().any(|e| e.name == name) {
                continue;
            }
            out.push(CatalogEntry { name, repo: repo.clone(), dir: d, manifest: m });
        }
    }
    out
}

/// The default catalog as `(name, dir, manifest)`.
pub fn catalog() -> Vec<(String, PathBuf, Manifest)> {
    catalog_for(&serde_json::json!({})).into_iter().map(|e| (e.name, e.dir, e.manifest)).collect()
}

/// Fetch the catalogs (clone the extras repos without enabling anything) so `/pkg` can list
/// them.
pub fn fetch_catalog(log: Log) -> Result<()> {
    fetch_catalog_for(&serde_json::json!({}), log)
}

pub fn fetch_catalog_for(cfg: &serde_json::Value, log: Log) -> Result<()> {
    let o = PkgOptions::default();
    let mut first_err = None;
    for repo in catalog_sources(&PkgOptions::from_config(cfg)) {
        let s = catalog_spec(&repo).with_context(|| format!("{repo} is not a valid source"))?;
        let r = (|| {
            let _pkg_lock = crate::lock::checkout_lock(&checkout_dir(&s.url))?;
            let (dir, _) = ensure_clone(&o, &s, log)?;
            fetch(&o, &dir)?;
            let target = resolve(&o, &dir, &s.target)?;
            checkout(&o, &dir, &target, s.submodules)?;
            Ok::<_, anyhow::Error>(())
        })();
        if let Err(e) = r {
            log(format!("{repo}: {e:#}"));
            first_err.get_or_insert(e);
        }
    }
    first_err.map_or(Ok(()), Err)
}
