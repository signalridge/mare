//! Shared session-address resolution for RPC (`session.resume`) and CLI (`mare session`).
//!
//! Resolves a session selector in order:
//! 1. an existing `.jsonl` file path (when `allow_path` is true);
//! 2. an exact session id;
//! 3. a unique session id prefix or case-insensitive normalized session title/name.
//!
//! Ambiguous matches and path substrings are rejected; archived sessions are rejected unless
//! `include_archived` is true.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use anyhow::Result;
use mare_host::Host;
use serde_json::{Value as J, json};

pub(crate) enum IndexResolution {
    Exact(Box<mare_store::index::Row>),
    Rows(Vec<mare_store::index::Row>),
}

#[cfg(test)]
pub(crate) static TEST_INDEX_HOOK: std::sync::Mutex<Option<Box<dyn Fn() + Send + Sync>>> = std::sync::Mutex::new(None);

#[cfg(test)]
pub(crate) static TEST_SESSIONS_ROOT: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn run_test_index_hook() {
    let hook = TEST_INDEX_HOOK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(f) = hook.as_ref() {
        f();
    }
}

/// Query `mare_store::index` for regular sessions (`Kinds::Sessions`) on a blocking thread:
/// tries a checked exact-ID lookup first so unrelated corrupt/child rows cannot block exact ID
/// resolution, then falls back to `reconcile` + `list_checked` for prefix/name resolution.
pub(crate) fn load_index_for_query(root: &Path, s: &str) -> Result<IndexResolution> {
    #[cfg(test)]
    run_test_index_hook();
    if !root.is_dir() {
        return Ok(IndexResolution::Rows(Vec::new()));
    }
    let exact_q = mare_store::index::Query {
        kinds: mare_store::index::Kinds::Sessions,
        archived: None,
        nonempty: false,
        id: Some(s.to_string()),
        ..Default::default()
    };
    let all_q = mare_store::index::Query {
        kinds: mare_store::index::Kinds::Sessions,
        archived: None,
        nonempty: false,
        ..Default::default()
    };
    match mare_store::index::ready(root) {
        Ok(ix) => {
            let exact_rows = {
                let mut index = ix.lock().unwrap_or_else(|e| e.into_inner());
                index.list_checked(&exact_q)?.0
            };
            if let Some(row) = exact_rows.into_iter().next() {
                return Ok(IndexResolution::Exact(Box::new(row)));
            }
            let _ = mare_store::index::reconcile(&ix);
            let mut index = ix.lock().unwrap_or_else(|e| e.into_inner());
            index.list_checked(&all_q).map(|(rows, _)| IndexResolution::Rows(rows))
        }
        Err(e) if !mare_store::index::must_report_error(&e) => {
            tracing::warn!("session index unavailable, scanning session files: {e:#}");
            let (exact_rows, _) = mare_store::index::scan_list(root, &exact_q)?;
            if let Some(row) = exact_rows.into_iter().next() {
                return Ok(IndexResolution::Exact(Box::new(row)));
            }
            mare_store::index::scan_list(root, &all_q).map(|(rows, _)| IndexResolution::Rows(rows))
        }
        Err(e) => Err(e),
    }
}

struct SessionCandidate {
    path: String,
    id: String,
    title: Option<String>,
    archived: bool,
}

/// A session selector the caller must fix (no match, ambiguous, archived, empty).
#[derive(Debug)]
pub(crate) struct SelectorError {
    pub(crate) detail: String,
    pub(crate) redacted: String,
    not_found: bool,
}

impl SelectorError {
    fn same(message: String) -> Self {
        Self { detail: message.clone(), redacted: message, not_found: false }
    }

    fn not_found(message: String) -> Self {
        Self { detail: message.clone(), redacted: message, not_found: true }
    }

    fn scoped(detail: String, redacted: String) -> Self {
        Self { detail, redacted, not_found: false }
    }

    pub(crate) fn is_not_found(&self) -> bool {
        self.not_found
    }

    pub(crate) fn for_caller(&self, can_list: bool) -> &str {
        if can_list { &self.detail } else { &self.redacted }
    }
}

impl std::fmt::Display for SelectorError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

impl std::error::Error for SelectorError {}

struct SessionHit {
    path: String,
    id: String,
    title: Option<String>,
    archived: bool,
}

fn check_archived(id: &str, exact_match: bool, archived: bool, include_archived: bool) -> Result<()> {
    if archived && !include_archived {
        let short: String = id.chars().take(8).collect();
        let detail = format!("session `{short}` is archived — unarchive it first");
        if exact_match {
            return Err(SelectorError::same(detail).into());
        }
        return Err(SelectorError::scoped(detail, "that session is archived — unarchive it first".into()).into());
    }
    Ok(())
}

/// Resolve a session selector against candidates: exact id wins, otherwise unique id prefix or
/// case-insensitive normalized session name; ambiguous matches and path substrings are rejected,
/// and archived sessions are rejected unless `include_archived` is true.
fn resolve_session_candidates<I>(candidates: I, s: &str, include_archived: bool) -> Result<String>
where
    I: IntoIterator<Item = SessionCandidate>,
{
    if s.is_empty() {
        return Err(SelectorError::same("no session given".into()).into());
    }
    let norm_query = mare_store::index::normalize_title(s).to_lowercase();
    let mut hits: Vec<SessionHit> = Vec::new();
    let mut seen_paths = HashSet::new();

    for c in candidates {
        if c.path.is_empty() {
            continue;
        }
        if !c.id.is_empty() && c.id == s {
            check_archived(&c.id, true, c.archived, include_archived)?;
            return Ok(c.path);
        }
        let by_id = !c.id.is_empty() && c.id.starts_with(s);
        let by_name = !norm_query.is_empty() && c.title.as_deref().is_some_and(|t| t.to_lowercase() == norm_query);
        if (by_id || by_name) && seen_paths.insert(c.path.clone()) {
            hits.push(SessionHit { path: c.path, id: c.id, title: c.title, archived: c.archived });
        }
    }

    match hits.len() {
        0 => Err(SelectorError::not_found(format!("no session matches `{s}`")).into()),
        1 => {
            let hit = hits.into_iter().next().expect("len == 1");
            check_archived(&hit.id, hit.id == s, hit.archived, include_archived)?;
            Ok(hit.path)
        }
        n => {
            let desc: Vec<String> = hits
                .iter()
                .take(5)
                .map(|h| {
                    let short: String = h.id.chars().take(8).collect();
                    match h.title.as_deref() {
                        Some(t) if !short.is_empty() => format!("{t} ({short})"),
                        Some(t) => t.to_string(),
                        None => short,
                    }
                })
                .collect();
            let suffix = if n > 5 { ", …" } else { "" };
            let detail = format!("`{s}` matches {n} sessions: {}{suffix} — give more of the id", desc.join(", "));
            let redacted = format!("`{s}` matches more than one session — give more of the id");
            Err(SelectorError::scoped(detail, redacted).into())
        }
    }
}

fn resolve_session_from_index_rows(rows: &[mare_store::index::Row], s: &str, include_archived: bool) -> Result<String> {
    resolve_session_candidates(
        rows.iter().map(|r| SessionCandidate {
            path: r.path.clone(),
            id: r.id.clone(),
            title: r.title.clone(),
            archived: r.archived_at.is_some(),
        }),
        s,
        include_archived,
    )
}

fn resolve_session_from_service_entries(entries: &[J], s: &str, include_archived: bool) -> Result<String> {
    resolve_session_candidates(
        entries.iter().map(|e| {
            let id = e.get("session_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let path = e.get("path").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let title = e
                .get("name")
                .and_then(|v| v.as_str())
                .filter(|t| !t.is_empty())
                .map(mare_store::index::normalize_title);
            let archived = e.get("archived").and_then(|v| v.as_bool()).unwrap_or(false);
            SessionCandidate { path, id, title, archived }
        }),
        s,
        include_archived,
    )
}

fn is_path_like_session_selector(s: &str) -> bool {
    s.contains('/') || s.contains('\\') || s.ends_with(".jsonl") || Path::new(s).is_absolute()
}

/// Resolve a session address to its `.jsonl` path: an existing file path (when `allow_path` is
/// true), or an exact id, case-insensitive normalized session name, or unique id prefix looked up
/// in the built-in session index (or `session.list` when a custom plugin replaces `session`).
pub(crate) async fn resolve_session(host: &Host, s: &str, allow_path: bool, include_archived: bool) -> Result<String> {
    if s.is_empty() {
        return Err(SelectorError::same("no session given".into()).into());
    }
    if is_path_like_session_selector(s) {
        if !allow_path {
            return Err(SelectorError::same(format!("no session matches `{s}`")).into());
        }
        let p = s.to_string();
        if tokio::task::spawn_blocking(move || Path::new(&p).is_file()).await? {
            return Ok(s.to_string());
        }
    }
    let is_builtin = matches!(
        host.kernel.service_provider("session"),
        Some((ref name, mare_kernel::Origin::Builtin)) if name == "session"
    );
    if !is_builtin {
        let extract = |val: J| match val {
            J::Object(mut obj) => obj.remove("data").and_then(|d| d.as_array().cloned()).unwrap_or_default(),
            _ => vec![],
        };
        let mut entries =
            extract(crate::rpc::call_service(host, "session", "list", vec![json!({ "all": true })]).await?);
        if include_archived {
            let archived = extract(
                crate::rpc::call_service(host, "session", "list", vec![json!({ "all": true, "archived": true })])
                    .await?,
            );
            let mut seen: BTreeSet<String> =
                entries.iter().filter_map(|e| e.get("path").and_then(J::as_str).map(str::to_owned)).collect();
            for entry in archived {
                let path = entry.get("path").and_then(J::as_str).unwrap_or("");
                if path.is_empty() || seen.insert(path.to_owned()) {
                    entries.push(entry);
                }
            }
        }
        return resolve_session_from_service_entries(&entries, s, include_archived);
    }
    #[cfg(test)]
    let test_root = TEST_SESSIONS_ROOT.lock().unwrap_or_else(|e| e.into_inner()).clone();
    #[cfg(not(test))]
    let test_root: Option<std::path::PathBuf> = None;
    if test_root.is_none()
        && let Ok(mare_tbl) = host.lua().globals().get::<mlua::Table>("mare")
        && let Ok(store) = mare_tbl.get::<mlua::Table>("store")
        && let Ok(index_read) = store.get::<mlua::Function>("index_read")
    {
        let opts =
            mare_shared::lua::json_to_lua(host.lua(), &json!({ "scope": "all", "archived": "any", "kind": "any" }))?;
        let rows_val: mlua::Value = index_read.call_async(opts).await?;
        let rows_json = mare_shared::lua::lua_to_json(host.lua(), rows_val)?;
        let entries = match rows_json {
            J::Array(items) => items,
            J::Object(ref map) if map.is_empty() => Vec::new(),
            _ => Vec::new(),
        };
        match resolve_session_from_service_entries(&entries, s, include_archived) {
            Ok(path) => return Ok(path),
            Err(e) if e.downcast_ref::<SelectorError>().is_some_and(SelectorError::is_not_found) => {
                // Newly written sibling session files may not yet be reconciled into the index; fall back to `load_index_for_query`.
            }
            Err(e) => return Err(e),
        }
    }
    let root = match test_root {
        Some(dir) => dir,
        None => mare_shared::paths::sessions_dir(),
    };
    let query = s.to_string();
    match tokio::task::spawn_blocking(move || load_index_for_query(&root, &query)).await?? {
        IndexResolution::Exact(row) => {
            check_archived(&row.id, true, row.archived_at.is_some(), include_archived)?;
            Ok(row.path)
        }
        IndexResolution::Rows(rows) => resolve_session_from_index_rows(&rows, s, include_archived),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn resolve_session_from_entries_matches_id_prefix_and_name_and_rejects_ambiguity() {
        let entries = vec![
            json!({ "session_id": "aaaa1111-0000-0000-0000-000000000001", "path": "/s/one.jsonl", "name": "bbbb2222-0000-0000-0000-000000000002" }),
            json!({ "session_id": "bbbb2222-0000-0000-0000-000000000002", "path": "/s/two.jsonl", "name": "Alpha" }),
            json!({ "session_id": "aaaa9999-0000-0000-0000-000000000003", "path": "/s/three.jsonl", "name": "alpha" }),
            json!({ "session_id": "cccc3333-0000-0000-0000-000000000004", "path": "/s/four.jsonl", "name": "old-work", "archived": true }),
            json!({ "session_id": "dddd4444-0000-0000-0000-000000000005", "path": "/s/five.jsonl", "name": "dddd4444", "archived": true }),
        ];

        // Exact id wins over colliding title on entry 0.
        assert_eq!(
            resolve_session_from_service_entries(&entries, "bbbb2222-0000-0000-0000-000000000002", false).unwrap(),
            "/s/two.jsonl"
        );
        // Unique id prefix succeeds.
        assert_eq!(resolve_session_from_service_entries(&entries, "aaaa9", false).unwrap(), "/s/three.jsonl");
        // Ambiguous id prefix is rejected.
        let amb_id = resolve_session_from_service_entries(&entries, "aaaa", false).unwrap_err().to_string();
        assert!(amb_id.contains("matches 2 sessions"), "{amb_id}");
        // Ambiguous case-insensitive name is rejected.
        let amb_name = resolve_session_from_service_entries(&entries, "ALPHA", false).unwrap_err().to_string();
        assert!(amb_name.contains("matches 2 sessions"), "{amb_name}");
        // Archived session matched only by name is rejected when include_archived is false.
        let arch_err = resolve_session_from_service_entries(&entries, "old-work", false).unwrap_err().to_string();
        assert!(arch_err.contains("archived"), "{arch_err}");
        // Archived session whose name overlaps its own id prefix is also rejected when include_archived is false.
        let arch_overlap = resolve_session_from_service_entries(&entries, "dddd4444", false).unwrap_err().to_string();
        assert!(arch_overlap.contains("archived"), "{arch_overlap}");
        // include_archived = true resolves archived sessions by name and by id prefix.
        assert_eq!(resolve_session_from_service_entries(&entries, "OLD-WORK", true).unwrap(), "/s/four.jsonl");
        assert_eq!(resolve_session_from_service_entries(&entries, "dddd4444", true).unwrap(), "/s/five.jsonl");
        // Path substring must not match.
        let path_sub = resolve_session_from_service_entries(&entries, "one.jsonl", false).unwrap_err().to_string();
        assert!(path_sub.contains("no session matches"), "{path_sub}");
        // Empty input is rejected.
        assert!(resolve_session_from_service_entries(&entries, "", false).is_err());
    }

    #[test]
    fn is_path_like_session_selector_identifies_paths_and_jsonl_files() {
        assert!(is_path_like_session_selector("/etc/passwd"));
        assert!(is_path_like_session_selector("sub/session.txt"));
        assert!(is_path_like_session_selector(r"sub\session.txt"));
        assert!(is_path_like_session_selector("session.jsonl"));
        assert!(!is_path_like_session_selector("Peer-Target"));
        assert!(!is_path_like_session_selector("aaaa1111-0000-0000-0000-000000000001"));
        assert!(!is_path_like_session_selector("aaaa1111"));
    }

    #[test]
    fn load_index_for_query_exact_id_and_prefix_ignore_corrupt_agent_session() {
        let dir = tempfile::tempdir().unwrap();
        let slug = dir.path().join("proj");
        let agent_dir = slug.join("agents/run-1");
        std::fs::create_dir_all(&agent_dir).unwrap();

        let healthy = slug.join("2026-01-01T00-00-00_healthy.jsonl");
        let healthy_id = "11111111-1111-1111-1111-111111111111";
        std::fs::write(
            &healthy,
            format!(
                "{}\n{}\n",
                json!({"type": "session", "version": 2, "id": healthy_id, "cwd": "/tmp"}),
                json!({"type": "message", "id": "m1", "role": "user", "content": "hi"}),
            ),
        )
        .unwrap();

        let child = agent_dir.join("2026-01-01T00-00-01_child.jsonl");
        let child_id = "22222222-2222-2222-2222-222222222222";
        std::fs::write(
            &child,
            format!(
                "{}\n{}\n",
                json!({"type": "session", "version": 2, "id": child_id, "cwd": "/tmp", "parent_session": healthy_id}),
                json!({"type": "message", "id": "m2", "role": "user", "content": "sub"}),
            ),
        )
        .unwrap();

        let ix = mare_store::index::ready(dir.path()).unwrap();
        let _ = mare_store::index::reconcile(&ix).unwrap();
        {
            let index = ix.lock().unwrap();
            let (rows, _) = index
                .list(&mare_store::index::Query {
                    kinds: mare_store::index::Kinds::Agent,
                    archived: None,
                    nonempty: false,
                    id: Some(child_id.to_string()),
                    ..Default::default()
                })
                .unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].kind, "agent");
        }
        std::fs::write(&child, "not valid json\n").unwrap();

        match load_index_for_query(dir.path(), healthy_id).unwrap() {
            IndexResolution::Exact(row) => assert_eq!(row.path, mare_store::index::norm(&healthy)),
            IndexResolution::Rows(_) => panic!("expected exact ID hit"),
        }

        match load_index_for_query(dir.path(), &healthy_id[..8]).unwrap() {
            IndexResolution::Rows(rows) => {
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].id, healthy_id);
            }
            IndexResolution::Exact(_) => panic!("expected prefix Rows hit"),
        }
    }
}
