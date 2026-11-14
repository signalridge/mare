//! RPC handlers for `packages.*` (git-based package management & resource discovery) and
//! `flags.*` (extension CLI flags).

use std::path::Path;
use std::sync::Arc;

use mare_host::Host;
use mare_protocol::{self as proto, codes};
use serde_json::Value as J;

use super::{params, params_req};

#[derive(Clone, Copy)]
pub(super) enum PkgOp {
    Install,
    Update,
    Remove,
}

fn map_manifest(m: mare_pkg::Manifest) -> proto::PackageManifestInfo {
    proto::PackageManifestInfo {
        name: m.name,
        description: m.description,
        version: m.version,
        requires: m.requires,
        dependencies: m.dependencies,
        skills: m.skills,
        extensions: m.extensions,
        prompts: m.prompts,
        themes: m.themes,
        category: m.category,
        conflicts: m.conflicts,
        extras: m.extras,
    }
}

fn query_dirs(host: &Host, kind: Option<&str>) -> Result<Vec<proto::PackageDirEntry>, (i64, String)> {
    if let Some(k) = kind
        && !mare_pkg::CONTENT_KINDS.contains(&k)
    {
        return Err((
            codes::INVALID_PARAMS,
            format!("unknown kind `{k}` (expected {})", mare_pkg::CONTENT_KINDS.join(" | ")),
        ));
    }
    if host.no_user_plugins() {
        return Ok(vec![]);
    }
    let cfg = host.config();
    let dirs = mare_pkg::resource_dirs(&cfg, kind).map_err(|e| (codes::INVALID_PARAMS, e.to_string()))?;
    Ok(dirs
        .into_iter()
        .map(|(name, dir)| proto::PackageDirEntry { name, dir: dir.to_string_lossy().replace('\\', "/") })
        .collect())
}

pub(super) async fn packages_status(host: &Host, p: &Option<J>) -> Result<J, (i64, String)> {
    let args: proto::PackagesStatusParams = params(p).map_err(|e| (codes::INVALID_PARAMS, e))?;
    let dirs = query_dirs(host, args.kind.as_deref())?;
    let cfg = host.config();
    let token = super::request_cancel();
    if token.is_cancelled() {
        return Err((codes::INTERNAL_ERROR, "cancelled".into()));
    }
    let rows = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<proto::PackageStatusEntry>> {
        let list = mare_pkg::with_cancel(&token, || mare_pkg::status(&cfg))?;
        Ok(list
            .into_iter()
            .map(|s| {
                let manifest = if s.installed && !s.disabled {
                    mare_pkg::manifest(Path::new(&s.dir)).ok().flatten().map(map_manifest)
                } else {
                    None
                };
                proto::PackageStatusEntry {
                    name: s.name,
                    display: s.display,
                    url: s.url,
                    dir: s.dir,
                    local: s.local,
                    installed: s.installed,
                    disabled: s.disabled,
                    commit: s.commit,
                    locked: s.locked,
                    dirty: s.dirty,
                    problem: s.problem,
                    constraint: s.constraint,
                    branch: s.branch,
                    manifest,
                }
            })
            .collect())
    })
    .await
    .map_err(|e| (codes::INTERNAL_ERROR, e.to_string()))?
    .map_err(|e| (codes::INTERNAL_ERROR, format!("{e:#}")))?;

    Ok(serde_json::to_value(proto::PackagesStatusResult { packages: rows, dirs }).unwrap_or(J::Null))
}

pub(super) async fn packages_dirs(host: &Host, p: &Option<J>) -> Result<J, (i64, String)> {
    let args: proto::PackagesDirsParams = params(p).map_err(|e| (codes::INVALID_PARAMS, e))?;
    let dirs = query_dirs(host, args.kind.as_deref())?;
    Ok(serde_json::to_value(proto::PackagesDirsResult { dirs }).unwrap_or(J::Null))
}

pub(super) async fn packages_action(host: &Arc<Host>, op: PkgOp, p: &Option<J>) -> Result<J, (i64, String)> {
    let args: proto::PackagesActionParams = params(p).map_err(|e| (codes::INVALID_PARAMS, e))?;
    let cfg = host.config();
    let name = args.name.clone();
    let token = super::request_cancel();
    if token.is_cancelled() {
        return Ok(serde_json::to_value(proto::PackagesActionResult {
            ok: false,
            log: vec![],
            error: Some("cancelled".into()),
            reload: None,
        })
        .unwrap_or(J::Null));
    }
    let block_token = token.clone();
    let (res, log) = tokio::task::spawn_blocking(move || {
        let mut lines = vec![];
        let mut sink = |line: String| lines.push(line);
        let outcome = mare_pkg::with_cancel(&block_token, || match op {
            PkgOp::Install => mare_pkg::sync_only(&cfg, name.as_deref(), &mut sink),
            PkgOp::Update => mare_pkg::upgrade(&cfg, name.as_deref(), &mut sink),
            PkgOp::Remove => mare_pkg::clean_only(&cfg, name.as_deref(), &mut sink),
        });
        (outcome, lines)
    })
    .await
    .map_err(|e| (codes::INTERNAL_ERROR, e.to_string()))?;

    let (ok, error) = match res {
        Ok(()) if token.is_cancelled() => (false, Some("cancelled".into())),
        Ok(()) => (true, None),
        Err(e) => (false, Some(format!("{e:#}"))),
    };
    let reload = if ok && args.reload && !token.is_cancelled() {
        Some(host.reload_all().await.map_err(|e| (codes::INTERNAL_ERROR, format!("{e:#}")))?)
    } else {
        None
    };
    Ok(serde_json::to_value(proto::PackagesActionResult { ok, log, error, reload }).unwrap_or(J::Null))
}

pub(super) fn flags_list(host: &Host) -> J {
    let flags = host
        .flags()
        .list()
        .into_iter()
        .map(|info| proto::FlagEntry {
            name: info.spec.name,
            flag_type: info.spec.flag_type.as_str().to_string(),
            description: info.spec.description,
            default: info.spec.default.as_ref().map(|v| v.to_json()),
            value: info.value.as_ref().map(|v| v.to_json()),
            source: info.spec.source,
        })
        .collect();
    serde_json::to_value(proto::FlagsListResult { flags }).unwrap_or(J::Null)
}

pub(super) fn flags_get(host: &Host, p: &Option<J>) -> Result<J, (i64, String)> {
    let args: proto::FlagsGetParams = params_req(p).map_err(|e| (codes::INVALID_PARAMS, e))?;
    let store = host.flags();
    let registered = store.specs().iter().any(|s| s.name == args.name);
    let value = store.get(&args.name).map(|v| v.to_json());
    Ok(serde_json::to_value(proto::FlagsGetResult { name: args.name, registered, value }).unwrap_or(J::Null))
}
