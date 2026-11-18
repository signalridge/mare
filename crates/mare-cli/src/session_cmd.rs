//! CLI `mare session <subcommand>` handlers, sharing the session service and address resolver.

use std::collections::HashMap;
use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use mare_host::{Host, HostOptions};
use mare_shared::lua::{json_to_lua, lua_to_json};
use mare_shared::ui::Mode;
use mlua::{MultiValue, Value};
use serde_json::{Value as J, json};

use crate::cli::SessionCmd;
use crate::session_addr::{SelectorError, resolve_session};

pub(crate) async fn run(action: &SessionCmd, cwd: &Path, name: Option<String>) -> Result<i32> {
    match action {
        SessionCmd::New => session_new(cwd, name).await,
        SessionCmd::List { all, archived, limit, json } => session_list(cwd, *all, *archived, *limit, *json).await,
        SessionCmd::Fork { session } => session_fork(cwd, session, name).await,
        SessionCmd::Archive { session } => session_archive(cwd, session).await,
        SessionCmd::Unarchive { session } => session_unarchive(cwd, session).await,
        SessionCmd::Delete { session, yes } => session_delete(cwd, session, *yes).await,
    }
}

async fn session_host(cwd: &Path, args: J) -> Result<Arc<Host>> {
    Host::new(HostOptions {
        cwd: cwd.to_path_buf(),
        mode: Mode::Print,
        config: json!({}),
        load_init: false,
        project_trusted: false,
        args,
        no_user_plugins: true,
    })
    .await
}

async fn call_session(host: &Host, method: &str, args: Vec<J>) -> Result<J> {
    let lua = host.lua();
    let mut mv = MultiValue::new();
    for a in args {
        mv.push_back(json_to_lua(lua, &a)?);
    }
    let result = host.call_service("session", method, mv).await?;
    let mut iter = result.into_iter();
    let first = iter.next();
    let second = iter.next();
    if matches!(first, None | Some(Value::Nil) | Some(Value::Boolean(false)))
        && let Some(Value::String(err)) = second
    {
        anyhow::bail!("{}", err.to_string_lossy());
    }
    match first {
        Some(Value::Nil) | None => Ok(J::Null),
        Some(v) => Ok(lua_to_json(lua, v)?),
    }
}

async fn resolve_or_exit(
    host: &Host,
    session: &str,
    include_archived: bool,
) -> Result<std::result::Result<String, i32>> {
    match resolve_session(host, session, true, include_archived).await {
        Ok(path) => Ok(Ok(path)),
        Err(err) => {
            if let Some(sel) = err.downcast_ref::<SelectorError>() {
                eprintln!("mare: {}", sel.detail);
                return Ok(Err(2));
            }
            Err(err)
        }
    }
}

/// `mare session new`: the session plugin creates the session file (header only) and indexes it;
/// its id goes to stdout (Cursor `create-chat`).
async fn session_new(cwd: &Path, name: Option<String>) -> Result<i32> {
    let host = session_host(cwd, json!({ "session_new": true, "name": name })).await?;
    let mut id = None;
    if let Ok(info) = call_session(&host, "info", vec![]).await
        && info.get("path").and_then(J::as_str).is_some()
    {
        id = info.get("id").and_then(J::as_str).map(str::to_owned);
    }
    host.shutdown().await;
    match id {
        Some(id) => {
            println!("{id}");
            Ok(0)
        }
        None => {
            eprintln!("mare: no session created (sessions are off?)");
            Ok(1)
        }
    }
}

fn format_updated_ms(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms)
        .ok()
        .map(|ts| ts.to_zoned(jiff::tz::TimeZone::system()).strftime("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "-".to_string())
}

fn index_rows_by_key() -> HashMap<String, mare_store::index::Row> {
    let mut map = HashMap::new();
    let root = mare_shared::paths::sessions_dir();
    let q = mare_store::index::Query {
        kinds: mare_store::index::Kinds::Sessions,
        archived: None,
        nonempty: false,
        ..Default::default()
    };
    let rows = match mare_store::index::ready(&root) {
        Ok(ix) => {
            let mut index = ix.lock().unwrap_or_else(|e| e.into_inner());
            index.list_checked(&q).map(|(r, _)| r).unwrap_or_default()
        }
        Err(_) => mare_store::index::scan_list(&root, &q).map(|(r, _)| r).unwrap_or_default(),
    };
    for r in rows {
        if !r.id.is_empty() {
            map.insert(r.id.clone(), r.clone());
        }
        if !r.path.is_empty() {
            map.insert(r.path.clone(), r);
        }
    }
    map
}

fn unique_short_ids<'a>(ids: impl IntoIterator<Item = &'a str>) -> HashMap<String, String> {
    let mut sorted: Vec<String> = ids.into_iter().filter(|s| !s.is_empty()).map(str::to_owned).collect();
    sorted.sort();
    sorted.dedup();
    let common = |a: &str, b: &str| a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count();
    let mut out = HashMap::with_capacity(sorted.len());
    for (i, id) in sorted.iter().enumerate() {
        let mut need = 8;
        if i > 0 {
            need = need.max(common(id, &sorted[i - 1]) + 1);
        }
        if i + 1 < sorted.len() {
            need = need.max(common(id, &sorted[i + 1]) + 1);
        }
        let end = id.char_indices().map(|(idx, _)| idx).find(|&idx| idx >= need).unwrap_or(id.len());
        out.insert(id.clone(), id[..end].to_string());
    }
    out
}

async fn session_list(cwd: &Path, all: bool, archived: bool, limit: Option<usize>, json_out: bool) -> Result<i32> {
    if limit == Some(0) {
        eprintln!("mare: --limit must be a positive integer");
        return Ok(2);
    }
    let host = session_host(cwd, json!({})).await?;
    let list = call_session(&host, "list", vec![json!({ "all": all, "archived": archived, "limit": limit })]).await;
    host.shutdown().await;
    let list = list?;

    if json_out {
        println!("{}", serde_json::to_string_pretty(&list)?);
        return Ok(0);
    }

    let entries = list.as_array().map(Vec::as_slice).unwrap_or(&[]);
    if entries.is_empty() {
        return Ok(0);
    }
    let by_key = tokio::task::spawn_blocking(index_rows_by_key).await?;
    let short_ids = unique_short_ids(
        by_key
            .values()
            .map(|r| r.id.as_str())
            .chain(entries.iter().filter_map(|e| e.pointer("/header/id").and_then(J::as_str))),
    );
    for entry in entries {
        let id = entry.pointer("/header/id").and_then(J::as_str).unwrap_or("");
        let path = entry.get("path").and_then(J::as_str).unwrap_or("");
        let row = (!id.is_empty()).then(|| by_key.get(id)).flatten().or_else(|| by_key.get(path));
        let short: &str = short_ids.get(id).map(String::as_str).unwrap_or("-");
        let updated_ms =
            entry.get("mtime").and_then(J::as_f64).map(|v| v as i64).or_else(|| row.map(|r| r.updated_at)).unwrap_or(0);
        let updated = format_updated_ms(updated_ms);
        let title = row
            .and_then(|r| r.title.as_deref().or(r.preview.as_deref()))
            .or_else(|| entry.pointer("/header/name").and_then(J::as_str))
            .map(mare_store::index::normalize_title)
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "(untitled)".to_string());
        if all {
            let entry_cwd =
                entry.pointer("/header/cwd").and_then(J::as_str).or_else(|| row.map(|r| r.cwd.as_str())).unwrap_or("");
            if entry_cwd.is_empty() {
                println!("{short}  {updated}  {title}");
            } else {
                println!("{short}  {updated}  {title}  {entry_cwd}");
            }
        } else {
            println!("{short}  {updated}  {title}");
        }
    }
    Ok(0)
}

async fn session_fork(cwd: &Path, session: &str, name: Option<String>) -> Result<i32> {
    let host = session_host(cwd, json!({})).await?;
    let path = match resolve_or_exit(&host, session, false).await? {
        Ok(p) => p,
        Err(code) => {
            host.shutdown().await;
            return Ok(code);
        }
    };
    let res = async {
        call_session(&host, "load", vec![J::String(path)]).await?;
        let opts = name.map(|n| json!({ "name": n })).unwrap_or(J::Null);
        call_session(&host, "fork", vec![J::Null, J::Bool(true), opts]).await?;
        let info = call_session(&host, "info", vec![]).await?;
        let id = info.get("id").and_then(J::as_str).ok_or_else(|| anyhow::anyhow!("forked session has no id"))?;
        Ok::<String, anyhow::Error>(id.to_string())
    }
    .await;
    host.shutdown().await;
    let id = res?;
    println!("{id}");
    Ok(0)
}

async fn session_archive(cwd: &Path, session: &str) -> Result<i32> {
    let host = session_host(cwd, json!({})).await?;
    let path = match resolve_or_exit(&host, session, false).await? {
        Ok(p) => p,
        Err(code) => {
            host.shutdown().await;
            return Ok(code);
        }
    };
    let res = call_session(&host, "archive", vec![json!({ "session": path })]).await;
    host.shutdown().await;
    let out = res?;
    let id = out.get("archived_id").and_then(J::as_str).unwrap_or(session);
    println!("archived {id}");
    Ok(0)
}

async fn session_unarchive(cwd: &Path, session: &str) -> Result<i32> {
    let host = session_host(cwd, json!({})).await?;
    let path = match resolve_or_exit(&host, session, true).await? {
        Ok(p) => p,
        Err(code) => {
            host.shutdown().await;
            return Ok(code);
        }
    };
    let res = call_session(&host, "unarchive", vec![J::String(path)]).await;
    host.shutdown().await;
    let out = res?;
    let id = out.get("id").and_then(J::as_str).unwrap_or(session);
    println!("unarchived {id}");
    Ok(0)
}

async fn session_delete(cwd: &Path, session: &str, yes: bool) -> Result<i32> {
    let host = session_host(cwd, json!({})).await?;
    let path = match resolve_or_exit(&host, session, true).await? {
        Ok(p) => p,
        Err(code) => {
            host.shutdown().await;
            return Ok(code);
        }
    };
    if !yes {
        if !std::io::stdin().is_terminal() {
            eprintln!("mare: session delete requires --yes when stdin is not a terminal");
            host.shutdown().await;
            return Ok(2);
        }
        eprint!("Delete session `{session}`? [y/N] ");
        std::io::stderr().flush()?;
        let mut answer = String::new();
        std::io::stdin().lock().read_line(&mut answer)?;
        let reply = answer.trim().to_ascii_lowercase();
        if reply != "y" && reply != "yes" {
            eprintln!("cancelled");
            host.shutdown().await;
            return Ok(1);
        }
    }
    let res = call_session(&host, "delete", vec![J::String(path)]).await;
    host.shutdown().await;
    let out = res?;
    let id = out.get("deleted_id").and_then(J::as_str).unwrap_or(session);
    println!("deleted {id}");
    Ok(0)
}
