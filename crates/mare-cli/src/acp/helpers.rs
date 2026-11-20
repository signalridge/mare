//! ACP helpers: workspace/MCP validation, prompt content extraction, event-to-update mapping,
//! model/reasoning config options, and session listing/resolution.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use agent_client_protocol::Client;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    ContentBlock, EmbeddedResourceResource, ListSessionsResponse, McpServer, SessionConfigOption,
    SessionConfigOptionCategory, SessionConfigOptionValue, SessionConfigSelectGroup, SessionConfigSelectOption,
    SessionConfigSelectOptions, SessionInfo, SessionNotification,
};
use serde_json::{Map, Value as J, json};

use mare_host::Host;

use super::AcpErr;
use crate::rpc::call_service;

const DEFAULT_PAGE_SIZE: usize = 100;

/// Serialize `update` into a `SessionNotification` for `session` and ignore closed-channel sends.
pub(super) fn send_update(conn: &ConnectionTo<Client>, session: &str, update: J) {
    if let Ok(n) = serde_json::from_value::<SessionNotification>(json!({ "sessionId": session, "update": update })) {
        let _ = conn.send_notification(n);
    }
}

/// Resolve and validate a workspace `cwd` (falling back to `default_cwd` when empty).
pub(super) fn resolve_cwd(cwd: &Path, default_cwd: &Path) -> Result<PathBuf, String> {
    let target = if cwd.as_os_str().is_empty() { default_cwd } else { cwd };
    if !target.is_absolute() {
        return Err(format!("cwd must be an absolute path: {}", target.display()));
    }
    Ok(target.to_path_buf())
}

/// Compare two directory paths by physical identity when resolvable, else lexically.
pub(super) fn same_directory(left: &Path, right: &Path) -> bool {
    match (dunce::canonicalize(left), dunce::canonicalize(right)) {
        (Ok(a), Ok(b)) => a == b,
        _ => left == right,
    }
}

fn normalize_server_name(name: &str) -> Result<String, String> {
    if name.trim().is_empty() || name.chars().any(|c| c.is_control()) {
        return Err("mcpServers contains an invalid server name".into());
    }
    let is_valid_char = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    if name.len() <= 32 && name.chars().all(is_valid_char) {
        return Ok(name.to_string());
    }
    use sha2::Digest;
    let raw_slug: String = name.chars().map(|c| if is_valid_char(c) { c } else { '_' }).collect();
    let trimmed = raw_slug.trim_matches('_');
    let slug = if trimmed.is_empty() { "server" } else { &trimmed[..trimmed.len().min(20)] };
    let digest = sha2::Sha256::digest(name.as_bytes());
    let hex = format!("{:02x}{:02x}{:02x}{:02x}", digest[0], digest[1], digest[2], digest[3]);
    let combined = format!("{slug}_{hex}");
    Ok(combined[..combined.len().min(32)].to_string())
}

/// Validate ACP `mcpServers` and convert them to `mare` `plugins.mcp.servers` config entries.
pub(super) fn translate_mcp_servers(servers: &[McpServer], cwd: &Path) -> Result<Map<String, J>, String> {
    let mut out = Map::new();
    let mut seen = HashSet::new();
    for (idx, srv) in servers.iter().enumerate() {
        match srv {
            McpServer::Stdio(s) => {
                let name = normalize_server_name(&s.name)?;
                if !seen.insert(name.replace('-', "_")) {
                    return Err(format!("mcpServers contains duplicate normalized name: {name}"));
                }
                if !s.command.is_absolute() {
                    return Err(format!("mcpServers[{idx}].command must be an absolute path"));
                }
                let mut env = Map::new();
                for e in &s.env {
                    if e.name.is_empty() || e.name.contains('=') || e.name.contains('\0') || e.value.contains('\0') {
                        return Err(format!("mcpServers[{idx}].env contains an invalid environment entry"));
                    }
                    if env.insert(e.name.clone(), J::String(e.value.clone())).is_some() {
                        return Err(format!("mcpServers[{idx}].env contains duplicate name: {}", e.name));
                    }
                }
                out.insert(
                    name,
                    json!({
                        "command": s.command.to_string_lossy(),
                        "args": s.args,
                        "env": env,
                        "cwd": cwd.to_string_lossy(),
                        "tier": "direct",
                    }),
                );
            }
            McpServer::Http(h) => {
                let name = normalize_server_name(&h.name)?;
                if !seen.insert(name.replace('-', "_")) {
                    return Err(format!("mcpServers contains duplicate normalized name: {name}"));
                }
                if !h.url.starts_with("http://") && !h.url.starts_with("https://") {
                    return Err(format!("mcpServers[{idx}].url must be an HTTP(S) URL"));
                }
                let mut headers = Map::new();
                let mut header_names = HashSet::new();
                for hdr in &h.headers {
                    if hdr.name.is_empty()
                        || hdr.name.chars().any(|c| c.is_control() || c == ':')
                        || hdr.value.chars().any(|c| matches!(c, '\r' | '\n' | '\0'))
                    {
                        return Err(format!("mcpServers[{idx}].headers contains an invalid header entry"));
                    }
                    if !header_names.insert(hdr.name.to_ascii_lowercase()) {
                        return Err(format!("mcpServers[{idx}].headers contains duplicate name: {}", hdr.name));
                    }
                    headers.insert(hdr.name.clone(), J::String(hdr.value.clone()));
                }
                out.insert(name, json!({ "url": h.url, "headers": headers, "tier": "direct" }));
            }
            McpServer::Sse(_) => return Err(format!("mcpServers[{idx}] transport sse is not supported")),
            _ => return Err(format!("mcpServers[{idx}] transport is not supported")),
        }
    }
    Ok(out)
}

/// Extracted ACP prompt payload preserving ordered content blocks.
pub(super) struct ExtractedPrompt {
    pub text: String,
    pub images: Vec<J>,
    pub content: Vec<J>,
}

fn push_text_block(texts: &mut Vec<String>, content: &mut Vec<J>, text: String) {
    if let Some(last) = content.last_mut()
        && last.get("type").and_then(J::as_str) == Some("text")
        && let Some(prev) = last.get("text").and_then(J::as_str)
    {
        let merged = if prev.is_empty() {
            text.clone()
        } else if text.is_empty() {
            prev.to_string()
        } else {
            format!("{prev}\n\n{text}")
        };
        last["text"] = json!(merged);
    } else {
        content.push(json!({ "type": "text", "text": text }));
    }
    texts.push(text);
}

/// Extract ordered text and image blocks from an ACP `session/prompt` request.
pub(super) fn extract_prompt(blocks: &[ContentBlock]) -> Result<ExtractedPrompt, String> {
    let mut texts = Vec::new();
    let mut images = Vec::new();
    let mut content = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text(t) => push_text_block(&mut texts, &mut content, t.text.clone()),
            ContentBlock::Resource(r) => match &r.resource {
                EmbeddedResourceResource::TextResourceContents(tr) => {
                    push_text_block(&mut texts, &mut content, tr.text.clone());
                }
                EmbeddedResourceResource::BlobResourceContents(_) => {
                    return Err("binary embedded resource prompt content is not supported".into());
                }
                _ => return Err("unsupported embedded resource prompt content".into()),
            },
            ContentBlock::ResourceLink(rl) => {
                let name = serde_json::to_string(&rl.name).unwrap_or_default();
                let uri = serde_json::to_string(&rl.uri).unwrap_or_default();
                push_text_block(&mut texts, &mut content, format!("[resource_link name={name} uri={uri}]"));
            }
            ContentBlock::Image(img) => {
                let image = json!({ "type": "image", "data": img.data, "mime": img.mime_type });
                images.push(image.clone());
                content.push(image);
            }
            ContentBlock::Audio(_) => return Err("audio prompt content is not supported".into()),
            _ => return Err("unsupported ACP prompt content".into()),
        }
    }
    Ok(ExtractedPrompt { text: texts.join("\n\n"), images, content })
}

fn tool_kind_str(name: &str) -> &'static str {
    match name {
        "read" => "read",
        "write" | "edit" | "apply_patch" => "edit",
        "bash" => "execute",
        _ => "other",
    }
}

/// Derive ACP tool kind from kernel tool policy metadata (`command_tool`, `side_effect`).
pub(super) fn acp_tool_kind_str(info: &J) -> &'static str {
    if info.get("command_tool").and_then(|v| v.as_bool()) == Some(true) {
        return "execute";
    }
    match info.get("side_effect").and_then(|v| v.as_str()) {
        Some("read") => "read",
        Some("write") => "edit",
        _ => "other",
    }
}

fn tool_call_update_start(id: &J, name: &str, arguments: &J, info: Option<&J>) -> J {
    let arg = arguments
        .as_object()
        .and_then(|o| o.get("path").or_else(|| o.get("command")))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let kind = info.map(acp_tool_kind_str).unwrap_or_else(|| tool_kind_str(name));
    json!({
        "sessionUpdate": "tool_call",
        "toolCallId": id,
        "title": if arg.is_empty() { name.to_string() } else { format!("{name} {arg}") },
        "kind": kind,
        "status": "in_progress",
        "rawInput": arguments,
    })
}

fn tool_result_text(content: &J) -> String {
    match content {
        J::String(s) => s.clone(),
        J::Array(a) => a.iter().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

fn tool_call_update_end(id: &J, failed: bool, content: &J) -> J {
    json!({
        "sessionUpdate": "tool_call_update",
        "toolCallId": id,
        "status": if failed { "failed" } else { "completed" },
        "content": [{ "type": "content", "content": { "type": "text", "text": tool_result_text(content) } }],
    })
}

/// Events translated into ACP `SessionUpdate` notifications by [`to_update`].
pub(super) fn handles_event(name: &str) -> bool {
    matches!(name, "item/delta" | "item/started" | "item/completed" | "usage/changed")
}

/// Map a mare kernel event to an ACP `SessionUpdate` (as JSON).
pub(super) fn to_update(name: &str, p: &J) -> Option<J> {
    match name {
        "item/delta" => match p.get("kind")?.as_str()? {
            "text" => Some(
                json!({ "sessionUpdate": "agent_message_chunk", "content": { "type": "text", "text": p["delta"] } }),
            ),
            "thinking" => Some(
                json!({ "sessionUpdate": "agent_thought_chunk", "content": { "type": "text", "text": p["delta"] } }),
            ),
            _ => None,
        },
        "item/started" => {
            let item = p.get("item")?;
            if item.get("type").and_then(J::as_str) != Some("tool_call") {
                return None;
            }
            let call_id = item.get("call_id").or_else(|| p.get("item_id"))?;
            let tool_name = item["name"].as_str().unwrap_or("tool");
            Some(tool_call_update_start(
                call_id,
                tool_name,
                &item["arguments"],
                item.get("info").or_else(|| p.get("info")),
            ))
        }
        "item/completed" => {
            let item = p.get("item")?;
            if item.get("type").and_then(J::as_str) != Some("tool_call") {
                return None;
            }
            let call_id = item.get("call_id").or_else(|| p.get("item_id"))?;
            let failed = item
                .pointer("/result/is_error")
                .and_then(J::as_bool)
                .unwrap_or_else(|| item["status"].as_str().is_some_and(|s| s != "completed"));
            let content =
                item.pointer("/result/content").or_else(|| item.pointer("/message/content")).unwrap_or(&J::Null);
            Some(tool_call_update_end(call_id, failed, content))
        }
        "usage/changed" => {
            let used = p.get("last_context").and_then(|v| v.as_u64())?;
            let size = p.get("context_window").and_then(|v| v.as_u64()).filter(|&s| s > 0)?;
            Some(json!({ "sessionUpdate": "usage_update", "used": used, "size": size }))
        }
        _ => None,
    }
}

fn push_replay_chunk(out: &mut Vec<J>, kind: &str, text: &str) {
    if !text.is_empty() {
        out.push(json!({ "sessionUpdate": kind, "content": { "type": "text", "text": text } }));
    }
}

/// Project restored `agent:messages` entries into ordered ACP `SessionUpdate` replay items for `session/load`.
pub(super) fn messages_to_updates(messages: &[J]) -> Vec<J> {
    let mut out = Vec::new();
    let mut seen_tool_calls = HashSet::new();
    let mut tool_call_order = Vec::new();
    let mut closed_tool_calls = HashSet::new();
    for msg in messages {
        let Some(role) = msg.get("role").and_then(J::as_str) else { continue };
        match role {
            "user" => {
                if msg.get("notification").and_then(J::as_bool) == Some(true)
                    || msg.get("turn_aborted").and_then(J::as_bool) == Some(true)
                    || msg.get("compaction").and_then(J::as_bool) == Some(true)
                    || msg.get("branch_summary").and_then(J::as_bool) == Some(true)
                {
                    continue;
                }
                match msg.get("content") {
                    Some(J::String(text)) => push_replay_chunk(&mut out, "user_message_chunk", text),
                    Some(J::Array(blocks)) => {
                        for block in blocks {
                            match block.get("type").and_then(J::as_str) {
                                Some("text") => {
                                    if let Some(text) = block.get("text").and_then(J::as_str) {
                                        push_replay_chunk(&mut out, "user_message_chunk", text);
                                    }
                                }
                                Some("image") => {
                                    let data = block.get("data").and_then(J::as_str).unwrap_or("");
                                    let mime = block
                                        .get("mime")
                                        .or_else(|| block.get("mimeType"))
                                        .and_then(J::as_str)
                                        .unwrap_or("");
                                    if !data.is_empty() && !mime.is_empty() {
                                        out.push(json!({
                                            "sessionUpdate": "user_message_chunk",
                                            "content": { "type": "image", "data": data, "mimeType": mime },
                                        }));
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
            "assistant" => match msg.get("content") {
                Some(J::String(text)) => push_replay_chunk(&mut out, "agent_message_chunk", text),
                Some(J::Array(blocks)) => {
                    for block in blocks {
                        match block.get("type").and_then(J::as_str) {
                            Some("thinking") => {
                                if block.get("redacted").and_then(J::as_bool) != Some(true)
                                    && let Some(text) =
                                        block.get("text").or_else(|| block.get("thinking")).and_then(J::as_str)
                                {
                                    push_replay_chunk(&mut out, "agent_thought_chunk", text);
                                }
                            }
                            Some("text") => {
                                if let Some(text) = block.get("text").and_then(J::as_str) {
                                    push_replay_chunk(&mut out, "agent_message_chunk", text);
                                }
                            }
                            Some("tool_call") => {
                                if let Some(id_val) = block.get("id")
                                    && let Some(id) = id_val.as_str().filter(|s| !s.is_empty())
                                {
                                    if seen_tool_calls.insert(id.to_string()) {
                                        tool_call_order.push(id.to_string());
                                    }
                                    let name = block.get("name").and_then(J::as_str).unwrap_or("tool");
                                    let args = block.get("arguments").unwrap_or(&J::Null);
                                    out.push(tool_call_update_start(id_val, name, args, None));
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            },
            "tool_result" => {
                if let Some(id_val) = msg.get("tool_call_id")
                    && let Some(id) = id_val.as_str().filter(|s| !s.is_empty())
                    && seen_tool_calls.contains(id)
                {
                    closed_tool_calls.insert(id.to_string());
                    let failed = msg.get("is_error").and_then(J::as_bool).unwrap_or(false);
                    out.push(tool_call_update_end(id_val, failed, &msg["content"]));
                }
            }
            _ => {}
        }
    }
    for id in tool_call_order {
        if !closed_tool_calls.contains(&id) {
            out.push(tool_call_update_end(&J::String(id), true, &J::Null));
        }
    }
    out
}

/// Build ACP `configOptions` (`model` + `reasoning_effort`) from the host's `llm` service.
pub(super) async fn config_options(host: &Host) -> Vec<SessionConfigOption> {
    let models = call_service(host, "llm", "models", vec![]).await.unwrap_or(J::Null);
    let current = call_service(host, "llm", "current", vec![]).await.unwrap_or(J::Null);
    let current_ref = current.get("ref").and_then(|v| v.as_str()).unwrap_or("").to_string();

    let mut by_provider: BTreeMap<String, Vec<SessionConfigSelectOption>> = BTreeMap::new();
    for m in models.as_array().into_iter().flatten() {
        let Some(r) = m.get("ref").and_then(|v| v.as_str()) else { continue };
        let provider = m.get("provider").and_then(|v| v.as_str()).unwrap_or("default").to_string();
        let name = m.get("name").and_then(|v| v.as_str()).unwrap_or(r).to_string();
        let mut opt = SessionConfigSelectOption::new(r.to_string(), name);
        if let Some(desc) = m.get("description").and_then(|v| v.as_str()) {
            opt = opt.description(desc.to_string());
        }
        by_provider.entry(provider).or_default().push(opt);
    }
    if !current_ref.is_empty()
        && !by_provider.values().any(|opts| opts.iter().any(|o| o.value.0.as_ref() == current_ref))
    {
        let provider = current.get("provider").and_then(|v| v.as_str()).unwrap_or("default").to_string();
        let name = current.get("id").and_then(|v| v.as_str()).unwrap_or(&current_ref).to_string();
        by_provider.entry(provider).or_default().insert(0, SessionConfigSelectOption::new(current_ref.clone(), name));
    }

    let mut out = Vec::new();
    if !by_provider.is_empty() {
        let groups: Vec<SessionConfigSelectGroup> = by_provider
            .into_iter()
            .filter(|(_, opts)| !opts.is_empty())
            .map(|(provider, opts)| SessionConfigSelectGroup::new(provider.clone(), provider, opts))
            .collect();
        if !groups.is_empty() {
            out.push(
                SessionConfigOption::select("model", "Model", current_ref, SessionConfigSelectOptions::Grouped(groups))
                    .category(SessionConfigOptionCategory::Model),
            );
        }
    }

    if let Ok(J::Array(efforts)) = call_service(host, "llm", "effort_options", vec![]).await
        && !efforts.is_empty()
    {
        let current_effort = call_service(host, "llm", "effort", vec![])
            .await
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_default();
        let opts: Vec<SessionConfigSelectOption> = efforts
            .into_iter()
            .filter_map(|v| v.as_str().map(|s| SessionConfigSelectOption::new(s.to_string(), s.to_string())))
            .collect();
        if !opts.is_empty() {
            out.push(
                SessionConfigOption::select(
                    "reasoning_effort",
                    "Reasoning effort",
                    current_effort,
                    SessionConfigSelectOptions::Ungrouped(opts),
                )
                .category(SessionConfigOptionCategory::ThoughtLevel),
            );
        }
    }
    if let Some(proj) = mare_shared::wire_projection::active_projector(host.lua())
        && let Ok(mut json) = serde_json::to_value(&out)
    {
        proj.project_json(&mut json);
        if let Ok(projected) = serde_json::from_value(json) {
            out = projected;
        }
    }
    out
}

/// The refusal for a prompt carrying images when the session's current model takes none (the
/// `llm` descriptor's `images`; missing counts as no). dsh checks the route the same way before
/// admitting an image (packages/acp/acp/src/content.ts:62-68).
pub(super) async fn image_refusal(host: &Host) -> Result<(), AcpErr> {
    let current = call_service(host, "llm", "get_model", vec![])
        .await
        .map_err(|e| AcpErr::Internal(format!("llm.get_model failed: {e}")))?;
    if current.get("images").and_then(J::as_bool) == Some(true) {
        return Ok(());
    }
    let model = current.get("ref").and_then(J::as_str).unwrap_or("");
    Err(AcpErr::InvalidParams(format!(
        "the current model `{model}` does not accept images; switch the model (config option `model`) or send text only"
    )))
}

/// Apply a `session/set_config_option` mutation and return the updated `configOptions`.
pub(super) async fn set_config_option(
    host: &Host,
    config_id: &str,
    value: &SessionConfigOptionValue,
) -> Result<Vec<SessionConfigOption>, String> {
    let val = match value {
        SessionConfigOptionValue::ValueId { value } => value.0.as_ref().to_string(),
        SessionConfigOptionValue::Boolean { .. } => {
            return Err(format!("{config_id} requires a select value"));
        }
        _ => return Err(format!("{config_id} requires a select value")),
    };
    match config_id {
        "model" => {
            let models = call_service(host, "llm", "models", vec![]).await.map_err(|e| e.to_string())?;
            let known = models
                .as_array()
                .into_iter()
                .flatten()
                .any(|m| m.get("ref").and_then(|v| v.as_str()) == Some(val.as_str()));
            if !known {
                return Err(format!("unknown model option: {val}"));
            }
            call_service(host, "llm", "set_model", vec![J::String(val), json!({ "scope": "session" })])
                .await
                .map_err(|e| e.to_string())?;
        }
        "reasoning_effort" => {
            let efforts = call_service(host, "llm", "effort_options", vec![]).await.map_err(|e| e.to_string())?;
            let known = efforts.as_array().into_iter().flatten().any(|e| e.as_str() == Some(val.as_str()));
            if !known {
                return Err(format!("unknown reasoning effort: {val}"));
            }
            call_service(host, "llm", "set_effort", vec![J::String(val), json!({ "persistence": "session" })])
                .await
                .map_err(|e| e.to_string())?;
        }
        _ => return Err(format!("unknown session config option: {config_id}")),
    }
    Ok(config_options(host).await)
}

#[derive(Clone)]
pub(super) struct PersistedSession {
    pub(super) id: String,
    pub(super) cwd: PathBuf,
    pub(super) title: Option<String>,
    pub(super) path: PathBuf,
    pub(super) modified_ms: u128,
}

fn read_session_title(path: &Path, header: &J) -> Option<String> {
    if let Some(name) = header.get("name").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
        return Some(name.to_string());
    }
    let content = std::fs::read_to_string(path).ok()?;
    let mut title = None;
    for line in content.lines() {
        if let Ok(v) = serde_json::from_str::<J>(line)
            && v.get("type").and_then(|t| t.as_str()) == Some("name")
            && let Some(n) = v.get("name").and_then(|n| n.as_str()).filter(|s| !s.is_empty())
        {
            title = Some(n.to_string());
        }
    }
    title
}

fn collect_persisted_sessions() -> Vec<PersistedSession> {
    let root = mare_shared::paths::sessions_dir();
    let Ok(rd) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in rd.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        for info in mare_store::list_sessions(&dir) {
            let Some(ref header) = info.header else { continue };
            if header.get("origin").and_then(|v| v.as_str()) == Some("subagent")
                || header.get("parent_session_id").is_some()
            {
                continue;
            }
            let Some(id) = header.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
                continue;
            };
            let Some(cwd_str) = header.get("cwd").and_then(|v| v.as_str()) else {
                continue;
            };
            let cwd = PathBuf::from(cwd_str);
            if !cwd.is_absolute() {
                continue;
            }
            let title = read_session_title(&info.path, header);
            let modified_ms = info.modified.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
            out.push(PersistedSession { id: id.to_string(), cwd, title, path: info.path, modified_ms });
        }
    }
    out.sort_by(|a, b| b.modified_ms.cmp(&a.modified_ms).then_with(|| a.id.cmp(&b.id)));
    out
}

/// Find a persisted non-subagent session by id.
pub(super) fn find_session(session_id: &str) -> Option<PersistedSession> {
    collect_persisted_sessions().into_iter().find(|s| s.id == session_id)
}

/// List persisted non-subagent sessions (excluding `active_ids`), with optional `cwd` filter and cursor.
pub(super) fn list_sessions(
    cwd_filter: Option<&Path>,
    cursor: Option<&str>,
    active_ids: &HashSet<String>,
) -> Result<ListSessionsResponse, String> {
    if let Some(c) = cwd_filter
        && !c.is_absolute()
    {
        return Err(format!("cwd must be an absolute path: {}", c.display()));
    }
    let offset = match cursor {
        None => 0usize,
        Some(c) => c.parse::<usize>().map_err(|_| "session/list cursor is invalid".to_string())?,
    };
    let entries: Vec<PersistedSession> = collect_persisted_sessions()
        .into_iter()
        .filter(|s| !active_ids.contains(&s.id))
        .filter(|s| cwd_filter.is_none_or(|c| same_directory(&s.cwd, c)))
        .collect();
    let end = (offset.saturating_add(DEFAULT_PAGE_SIZE)).min(entries.len());
    let page = if offset >= entries.len() { &[] } else { &entries[offset..end] };
    let next_cursor = (end < entries.len()).then(|| end.to_string());
    let infos = page
        .iter()
        .map(|s| {
            let mut si = SessionInfo::new(s.id.clone(), s.cwd.clone());
            if let Some(ref t) = s.title {
                si = si.title(t.clone());
            }
            si
        })
        .collect();
    let mut resp = ListSessionsResponse::new(infos);
    if let Some(next) = next_cursor {
        resp = resp.next_cursor(next);
    }
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::SessionNotification;

    #[test]
    fn messages_to_updates_maps_all_valid_items_and_skips_synthetic_or_orphaned_records() {
        let history = vec![
            json!({ "role": "user", "notification": true, "content": [{ "type": "text", "text": "bg note" }] }),
            json!({ "role": "user", "turn_aborted": true, "content": [{ "type": "text", "text": "<turn_aborted/>" }] }),
            json!({ "role": "user", "compaction": true, "content": [{ "type": "text", "text": "<summary/>" }] }),
            json!({ "role": "user", "branch_summary": true, "content": [{ "type": "text", "text": "<branch/>" }] }),
            json!({ "role": "user", "content": [
                { "type": "text", "text": "hi" },
                { "type": "image", "data": "AQID", "mime": "image/png" }
            ] }),
            json!({ "role": "assistant", "content": [
                { "type": "thinking", "text": "secret", "redacted": true },
                { "type": "thinking", "text": "plan" },
                { "type": "tool_call", "id": "tc1", "name": "bash", "arguments": { "command": "false" } },
                { "type": "text", "text": "done" }
            ] }),
            json!({ "role": "tool_result", "tool_call_id": "orphan", "content": "ignored", "is_error": false }),
            json!({ "role": "tool_result", "tool_call_id": "tc1", "content": [{ "type": "text", "text": "boom" }], "is_error": true }),
        ];

        let updates = messages_to_updates(&history);
        assert_eq!(updates.len(), 6, "{updates:?}");
        assert_eq!(updates[0]["sessionUpdate"], "user_message_chunk");
        assert_eq!(updates[1]["content"]["mimeType"], "image/png");
        assert_eq!(updates[2]["sessionUpdate"], "agent_thought_chunk");
        assert_eq!(updates[2]["content"]["text"], "plan");
        assert_eq!(updates[3]["sessionUpdate"], "tool_call");
        assert_eq!(updates[3]["kind"], "execute");
        assert_eq!(updates[4]["sessionUpdate"], "agent_message_chunk");
        assert_eq!(updates[5]["sessionUpdate"], "tool_call_update");
        assert_eq!(updates[5]["status"], "failed");
        assert_eq!(updates[5]["content"][0]["content"]["text"], "boom");

        for update in &updates {
            let parsed: Result<SessionNotification, _> =
                serde_json::from_value(json!({ "sessionId": "s1", "update": update }));
            assert!(parsed.is_ok(), "failed to parse {update}: {parsed:?}");
        }
    }

    #[test]
    fn messages_to_updates_marks_unpaired_tool_call_failed() {
        let history = vec![
            json!({ "role": "assistant", "content": [
                { "type": "tool_call", "id": "tc_ok", "name": "read", "arguments": { "path": "a" } },
                { "type": "tool_call", "id": "tc_unpaired", "name": "bash", "arguments": { "command": "sleep 9" } }
            ] }),
            json!({ "role": "tool_result", "tool_call_id": "tc_ok", "content": "ok", "is_error": false }),
        ];

        let updates = messages_to_updates(&history);
        assert_eq!(updates.len(), 4, "{updates:?}");
        assert_eq!(updates[0]["sessionUpdate"], "tool_call");
        assert_eq!(updates[1]["sessionUpdate"], "tool_call");
        assert_eq!(updates[2]["sessionUpdate"], "tool_call_update");
        assert_eq!(updates[2]["toolCallId"], "tc_ok");
        assert_eq!(updates[2]["status"], "completed");
        assert_eq!(updates[3]["sessionUpdate"], "tool_call_update");
        assert_eq!(updates[3]["toolCallId"], "tc_unpaired");
        assert_eq!(updates[3]["status"], "failed");

        for update in &updates {
            let parsed: Result<SessionNotification, _> =
                serde_json::from_value(json!({ "sessionId": "s1", "update": update }));
            assert!(parsed.is_ok(), "failed to parse {update}: {parsed:?}");
        }
    }
}
