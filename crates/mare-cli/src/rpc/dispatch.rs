//! Host → mare requests: one `handle` match over every method (with attachments, prompt
//! dedup and session lookup).

use super::access::ALL_METHODS;
use super::custom_messages::{register_entry_renderer, register_markdown_transform, register_message_type};
use super::forward_approvals::subscribe_approvals;
use super::forward_ui::forward_ui;
use super::host_tools::{register_tools_batch, subscribe_hooks_batch, unregister_tools, unsubscribe_hooks};
use super::inbound::inbound_message;
use super::options::{config_describe, options_get, options_set};
use super::*;

fn rpc_err(code: i64, message: impl Into<String>) -> proto::RpcError {
    proto::RpcError { code, message: message.into(), data: None }
}

struct AbortLink(Option<tokio::task::AbortHandle>);

impl Drop for AbortLink {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

fn link_cancel(
    primary: &tokio_util::sync::CancellationToken,
    secondary: &tokio_util::sync::CancellationToken,
) -> (tokio_util::sync::CancellationToken, AbortLink) {
    let combined = primary.child_token();
    if secondary.is_cancelled() {
        combined.cancel();
        return (combined, AbortLink(None));
    }
    let c = combined.clone();
    let s = secondary.clone();
    let handle = tokio::task::spawn_local(async move {
        s.cancelled().await;
        c.cancel();
    });
    (combined, AbortLink(Some(handle.abort_handle())))
}

fn unsupported(capability: &str, message: impl Into<String>) -> proto::RpcError {
    proto::RpcError::coded("unsupported", message).with_data(json!({ "capability": capability }))
}

fn supports_video(_host: &Host) -> bool {
    // End-to-end video attachment/content transport is not implemented in RPC prompt yet,
    // so capability negotiation must report false even if a model flag reports `video = true`.
    false
}

fn supports_realtime(host: &Host) -> bool {
    host.service_table("realtime").is_some()
}

const MAX_ATTACHMENT_BYTES: u64 = 32 * 1024 * 1024;

fn effective_verdict_policy(
    host: &Host,
    verdict: &mlua::Table,
) -> Result<Option<mare_binding::ossandbox::Policy>, proto::RpcError> {
    let lua = host.lua();
    let grant_val: Value = verdict.get("sandbox_grant").unwrap_or(Value::Nil);
    let mut policy = if !grant_val.is_nil() {
        mare_binding::ossandbox::Policy::from_lua(lua, &grant_val, &host.cwd).map_err(|e| {
            rpc_err(codes::INVALID_PARAMS, format!("image path attachment denied: invalid sandbox_grant: {e}"))
        })?
    } else {
        mare_binding::ossandbox::current(lua)
    };
    if let Ok(Some(sandboxes)) = verdict.get::<Option<mlua::Table>>("sandboxes") {
        for pair in sandboxes.sequence_values::<Value>() {
            let v = pair.map_err(|e| {
                rpc_err(codes::INVALID_PARAMS, format!("image path attachment denied: invalid sandbox: {e}"))
            })?;
            if v.is_nil() {
                continue;
            }
            let constraint = mare_binding::ossandbox::Policy::from_lua(lua, &v, &host.cwd).map_err(|e| {
                rpc_err(codes::INVALID_PARAMS, format!("image path attachment denied: invalid sandbox: {e}"))
            })?;
            policy = match (policy, constraint) {
                (Some(a), Some(b)) => Some(a.intersect(&b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
        }
    }
    let ceilinged = mare_binding::ossandbox::enforce_ceiling(lua, policy);
    Ok(mare_binding::deny_read::keep(lua, ceilinged))
}

async fn check_permissions_read(
    host: &Host,
    path: &std::path::Path,
) -> Result<Option<mare_binding::ossandbox::Policy>, proto::RpcError> {
    let Some((provider_plugin, _)) = host.kernel.service_provider("permissions") else {
        return Err(rpc_err(
            codes::INVALID_PARAMS,
            "image path attachment denied: permissions policy cannot adjudicate read access",
        ));
    };
    if host.kernel.listener_count("tool/before") == 0 {
        return Err(rpc_err(
            codes::INVALID_PARAMS,
            "image path attachment denied: permissions policy cannot adjudicate read access",
        ));
    }
    let lua = host.lua();
    let lua_err = |e: mlua::Error| rpc_err(codes::INTERNAL_ERROR, e.to_string());
    let args = lua.create_table().map_err(lua_err)?;
    args.set("path", path.to_string_lossy().into_owned()).map_err(lua_err)?;
    let call = lua.create_table().map_err(lua_err)?;
    call.set("id", "rpc-image-attachment").map_err(lua_err)?;
    call.set("name", "read").map_err(lua_err)?;
    call.set("arguments", args).map_err(lua_err)?;
    call.set("cwd", host.cwd.to_string_lossy().into_owned()).map_err(lua_err)?;

    let info = lua.create_table().map_err(lua_err)?;
    info.set("side_effect", "read").map_err(lua_err)?;
    info.set("read_only", true).map_err(lua_err)?;
    info.set("unconfined", false).map_err(lua_err)?;

    let verdict = host
        .kernel
        .policy("tool/before", MultiValue::from_vec(vec![Value::Table(call), Value::Table(info)]))
        .await
        .map_err(|e| rpc_err(codes::INVALID_PARAMS, format!("image path attachment denied: {e}")))?;
    let decision: Option<String> = verdict.get("decision").ok();
    if decision.as_deref() != Some("allow") {
        let reason: Option<String> = verdict.get("reason").ok();
        return Err(rpc_err(
            codes::INVALID_PARAMS,
            reason.unwrap_or_else(|| "image path attachment denied by permissions policy".into()),
        ));
    }
    let approved_by_provider = verdict
        .get::<mlua::Table>("approved_by")
        .ok()
        .map(|t| t.sequence_values::<String>().any(|r| r.as_deref().ok() == Some(provider_plugin.as_str())))
        .unwrap_or(false);
    if !approved_by_provider {
        return Err(rpc_err(
            codes::INVALID_PARAMS,
            "image path attachment denied: permissions provider did not adjudicate read access",
        ));
    }
    effective_verdict_policy(host, &verdict)
}

fn same_opened_path(opened: &std::path::Path, expected: &std::path::Path) -> bool {
    #[cfg(windows)]
    {
        dunce::simplified(opened).as_os_str().eq_ignore_ascii_case(dunce::simplified(expected).as_os_str())
    }
    #[cfg(target_os = "macos")]
    {
        if opened == expected {
            return true;
        }
        for alias in ["var", "tmp", "etc"] {
            if let Ok(rest) = expected.strip_prefix(std::path::Path::new("/").join(alias)) {
                return opened == std::path::Path::new("/private").join(alias).join(rest);
            }
        }
        false
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        opened == expected
    }
}

async fn read_policy_image(conn: &Conn, raw_path: &str) -> Result<mare_binding::image::Encoded, proto::RpcError> {
    if !conn.primary {
        return Err(rpc_err(
            codes::INVALID_PARAMS,
            "peer connections cannot attach image paths; pass inline base64 `data` instead",
        ));
    }
    let unresolved = mare_binding::fs::resolve_path(&conn.host.cwd, raw_path);
    let path = mare_binding::fs::normalize_lexical(&unresolved);
    let policy = check_permissions_read(&conn.host, &path).await?;
    super::fs_rpc::check_policy(policy.as_ref(), "read", &path, &conn.host.cwd)
        .map_err(|(c, m)| proto::RpcError::coded(c, m))?;

    let cwd = conn.host.cwd.clone();
    let path_for_open = unresolved.clone();
    let file = tokio::task::spawn_blocking(move || mare_binding::fs::open_no_follow(&path_for_open, Some(&cwd)))
        .await
        .map_err(|e| rpc_err(codes::INTERNAL_ERROR, e.to_string()))?
        .map_err(|e| rpc_err(codes::INVALID_PARAMS, format!("cannot open image `{raw_path}`: {e}")))?;

    let opened = mare_binding::fs::opened_path(&file)
        .map_err(|e| rpc_err(codes::INVALID_PARAMS, format!("cannot verify opened image path `{raw_path}`: {e}")))?;
    if !same_opened_path(&opened, &path) {
        return Err(rpc_err(
            codes::INVALID_PARAMS,
            format!("image path `{raw_path}` resolved to unexpected target `{}`", opened.display()),
        ));
    }
    super::fs_rpc::check_policy(policy.as_ref(), "read", &opened, &conn.host.cwd)
        .map_err(|(c, m)| proto::RpcError::coded(c, m))?;
    let reopened = mare_binding::fs::opened_path(&file)
        .map_err(|e| rpc_err(codes::INVALID_PARAMS, format!("cannot re-verify opened image path `{raw_path}`: {e}")))?;
    if !same_opened_path(&reopened, &opened) {
        return Err(rpc_err(codes::INVALID_PARAMS, format!("image path `{raw_path}` changed during policy check")));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let handle_meta = file
            .metadata()
            .map_err(|e| rpc_err(codes::INVALID_PARAMS, format!("cannot stat opened image `{raw_path}`: {e}")))?;
        let path_meta = std::fs::symlink_metadata(&opened)
            .map_err(|e| rpc_err(codes::INVALID_PARAMS, format!("image path `{raw_path}` changed on disk: {e}")))?;
        if handle_meta.dev() != path_meta.dev() || handle_meta.ino() != path_meta.ino() {
            return Err(rpc_err(
                codes::INVALID_PARAMS,
                format!("image path `{raw_path}` identity changed during policy check"),
            ));
        }
    }

    let shown = raw_path.to_string();
    let bytes = tokio::task::spawn_blocking(move || {
        mare_binding::fs::read_file_capped(file, Some(MAX_ATTACHMENT_BYTES), &shown)
    })
    .await
    .map_err(|e| rpc_err(codes::INTERNAL_ERROR, e.to_string()))?
    .map_err(|e| rpc_err(codes::INVALID_PARAMS, e.to_string()))?;
    mare_binding::image::load_bytes(&bytes, 2000).map_err(|e| rpc_err(codes::INTERNAL_ERROR, e.to_string()))
}

fn image_block_from_url(url: &str) -> Result<J, proto::RpcError> {
    if let Some(rest) = url.strip_prefix("data:")
        && let Some((meta, b64)) = rest.split_once(";base64,")
        && meta.to_ascii_lowercase().starts_with("image/")
    {
        return Ok(json!({ "type": "image", "data": b64, "mime": meta }));
    }
    Err(rpc_err(
        codes::INVALID_PARAMS,
        "attachment `url` is not supported for non-video attachments; use `path` or base64 `data`",
    ))
}

fn mention_block(path: &str, name: Option<&str>, mime: Option<&str>) -> J {
    let mut block = json!({ "type": "mention", "path": path });
    if let Some(name) = name.filter(|s| !s.is_empty()) {
        block["name"] = J::String(name.to_string());
    }
    if let Some(mime) = mime.filter(|s| !s.is_empty()) {
        block["mime"] = J::String(mime.to_string());
    }
    block
}

/// Ordered text, attachments & content parts → (ordered content blocks, image blocks).
/// File paths become typed `mention` reference blocks (path, name, mime) without reading disk
/// contents; image paths are policy-checked and size-capped; video/audio inputs are rejected
/// with a structured unsupported error when no capable backend/model exists.
async fn build_ordered_input(
    conn: &Conn,
    text: &str,
    list: &[proto::Attachment],
    content: &[proto::ContentPart],
    video_supported: bool,
) -> Result<(Vec<J>, Vec<J>), proto::RpcError> {
    let mut blocks = vec![];
    let mut images = vec![];
    if !text.is_empty() {
        blocks.push(json!({ "type": "text", "text": text }));
    }
    for a in list {
        if a.is_video() {
            if !video_supported {
                return Err(unsupported(
                    "video",
                    "video attachment is unsupported: no video-capable backend or model is available",
                ));
            }
            return Err(unsupported("video", "video attachment transport is not implemented for the active model"));
        }
        if a.is_audio() {
            return Err(unsupported(
                "realtime",
                "audio attachment in prompt is unsupported: no audio-capable backend or model is available",
            ));
        }
        if let Some(data) = &a.data {
            if a.kind == Some(proto::AttachmentKind::File) {
                return Err(rpc_err(codes::INVALID_PARAMS, "file attachment requires `path`"));
            }
            let img = json!({
                "type": "image",
                "data": data,
                "mime": a.mime.clone().unwrap_or_else(|| "image/png".into()),
            });
            images.push(img.clone());
            blocks.push(img);
            continue;
        }
        if let Some(url) = &a.url
            && a.path.is_none()
        {
            let img = image_block_from_url(url)?;
            images.push(img.clone());
            blocks.push(img);
            continue;
        }
        let Some(p) = &a.path else {
            return Err(rpc_err(codes::INVALID_PARAMS, "attachment requires `path`, `data`, or `url`"));
        };
        if a.kind != Some(proto::AttachmentKind::File) && mare_binding::image::is_image_path(std::path::Path::new(p)) {
            let img = read_policy_image(conn, p).await?;
            let block = json!({ "type": "image", "data": img.data, "mime": img.mime });
            images.push(block.clone());
            blocks.push(block);
        } else {
            blocks.push(mention_block(p, a.name.as_deref(), a.mime.as_deref()));
        }
    }
    for part in content {
        match part {
            proto::ContentPart::Text { text: t } => {
                if !t.is_empty() {
                    blocks.push(json!({ "type": "text", "text": t }));
                }
            }
            proto::ContentPart::Video { .. } => {
                if !video_supported {
                    return Err(unsupported(
                        "video",
                        "video content part is unsupported: no video-capable backend or model is available",
                    ));
                }
                return Err(unsupported("video", "video content transport is not implemented for the active model"));
            }
            proto::ContentPart::Audio { .. } => {
                return Err(unsupported(
                    "realtime",
                    "audio content part in prompt is unsupported: no audio-capable backend or model is available",
                ));
            }
            proto::ContentPart::Image { data, mime, url, path } => {
                let block = if let Some(d) = data {
                    json!({
                        "type": "image",
                        "data": d,
                        "mime": mime.clone().unwrap_or_else(|| "image/png".into()),
                    })
                } else if let Some(p) = path {
                    let img = read_policy_image(conn, p).await?;
                    json!({ "type": "image", "data": img.data, "mime": img.mime })
                } else if let Some(u) = url {
                    image_block_from_url(u)?
                } else {
                    return Err(rpc_err(codes::INVALID_PARAMS, "image content part requires `data`, `path`, or `url`"));
                };
                images.push(block.clone());
                blocks.push(block);
            }
            proto::ContentPart::File { path, mime, name } => {
                blocks.push(mention_block(path, name.as_deref(), mime.as_deref()));
            }
        }
    }
    Ok((blocks, images))
}

/// `prompt` requests seen per session id -> request id: a SHA-256 fingerprint of the prompt
/// content (to detect a conflicting reuse) and the answer a repeat gets. Bounded per session and
/// globally across sessions by session count, total entry count, and estimated byte budget:
/// filling one session evicts only that session's oldest entries without touching other active
/// sessions; exceeding the global session, total-entry, or byte budget evicts the
/// least-recently-used session.
struct PromptRequestEntry {
    fingerprint: [u8; 32],
    answer: J,
    bytes: usize,
}

struct SessionPromptRequests {
    entries: HashMap<String, PromptRequestEntry>,
    order: std::collections::VecDeque<String>,
    bytes: usize,
}

struct PromptRequestCache {
    per_session_max: usize,
    max_sessions: usize,
    max_total_entries: usize,
    max_total_bytes: usize,
    total_entries: usize,
    total_bytes: usize,
    sessions: HashMap<String, SessionPromptRequests>,
    session_order: std::collections::VecDeque<String>,
}

fn prompt_content_fingerprint(content: &str) -> [u8; 32] {
    use sha2::Digest;
    sha2::Sha256::digest(content.as_bytes()).into()
}

fn json_estimated_bytes(v: &J) -> usize {
    match v {
        J::Null => 4,
        J::Bool(_) => 5,
        J::Number(_) => 16,
        J::String(s) => s.len() + 2,
        J::Array(items) => 2 + items.iter().map(json_estimated_bytes).sum::<usize>(),
        J::Object(map) => 2 + map.iter().map(|(k, val)| k.len() + 4 + json_estimated_bytes(val)).sum::<usize>(),
    }
}

/// Fixed per-entry container overhead on top of `size_of::<PromptRequestEntry>()`: the two
/// `String` headers for the request id (one as the `entries` map key, one in the `order` queue)
/// plus 16 bytes for the hash map's control byte and load-factor slack per slot.
const PROMPT_REQUEST_ENTRY_OVERHEAD: usize = 2 * std::mem::size_of::<String>() + 16;

/// Estimated bytes one cached entry holds: the entry itself, container overhead, the request id
/// stored twice (map key + order queue), and the cached answer.
fn prompt_entry_bytes(rid: &str, answer: &J) -> usize {
    std::mem::size_of::<PromptRequestEntry>()
        + PROMPT_REQUEST_ENTRY_OVERHEAD
        + 2 * rid.len()
        + json_estimated_bytes(answer)
}

impl PromptRequestCache {
    fn new(per_session_max: usize, max_sessions: usize, max_total_entries: usize, max_total_bytes: usize) -> Self {
        Self {
            per_session_max,
            max_sessions,
            max_total_entries,
            max_total_bytes,
            total_entries: 0,
            total_bytes: 0,
            sessions: HashMap::new(),
            session_order: std::collections::VecDeque::new(),
        }
    }

    fn touch_session(&mut self, sid: &str) {
        if let Some(pos) = self.session_order.iter().position(|s| s == sid) {
            self.session_order.remove(pos);
        }
        self.session_order.push_back(sid.to_string());
    }

    fn remove_session(&mut self, sid: &str) -> bool {
        if let Some(pos) = self.session_order.iter().position(|s| s == sid) {
            self.session_order.remove(pos);
        }
        if let Some(removed) = self.sessions.remove(sid) {
            self.total_entries = self.total_entries.saturating_sub(removed.entries.len());
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            true
        } else {
            false
        }
    }

    fn evict_lru_session_except(&mut self, keep_sid: Option<&str>) -> bool {
        let Some(pos) = self.session_order.iter().position(|s| keep_sid.is_none_or(|keep| s != keep)) else {
            return false;
        };
        let Some(evict_sid) = self.session_order.remove(pos) else {
            return false;
        };
        if let Some(removed) = self.sessions.remove(&evict_sid) {
            self.total_entries = self.total_entries.saturating_sub(removed.entries.len());
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
        }
        true
    }

    fn pop_oldest_in_session(&mut self, sid: &str) -> bool {
        let Some(session) = self.sessions.get_mut(sid) else {
            return false;
        };
        while let Some(oldest) = session.order.pop_front() {
            if let Some(removed) = session.entries.remove(&oldest) {
                session.bytes = session.bytes.saturating_sub(removed.bytes);
                self.total_entries = self.total_entries.saturating_sub(1);
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
                return true;
            }
        }
        false
    }

    fn get(&mut self, sid: &str, rid: &str) -> Option<([u8; 32], J)> {
        let entry = self.sessions.get(sid)?.entries.get(rid)?;
        let found = (entry.fingerprint, entry.answer.clone());
        self.touch_session(sid);
        Some(found)
    }

    fn insert(&mut self, sid: String, rid: String, fingerprint: [u8; 32], answer: J) {
        if self.per_session_max == 0
            || self.max_sessions == 0
            || self.max_total_entries == 0
            || self.max_total_bytes == 0
        {
            return;
        }
        let entry_bytes = prompt_entry_bytes(&rid, &answer);
        if entry_bytes > self.max_total_bytes {
            return;
        }
        if let Some(session) = self.sessions.get_mut(&sid)
            && let Some(entry) = session.entries.get_mut(&rid)
        {
            let old_bytes = entry.bytes;
            *entry = PromptRequestEntry { fingerprint, answer, bytes: entry_bytes };
            session.bytes = session.bytes.saturating_sub(old_bytes).saturating_add(entry_bytes);
            self.total_bytes = self.total_bytes.saturating_sub(old_bytes).saturating_add(entry_bytes);
            while self.total_bytes > self.max_total_bytes {
                if self.evict_lru_session_except(Some(&sid)) {
                    continue;
                }
                if !self.pop_oldest_in_session(&sid) {
                    break;
                }
            }
            if self.sessions.contains_key(&sid) {
                self.touch_session(&sid);
            }
            return;
        }
        let mut is_new_session = true;
        if let Some(session) = self.sessions.get_mut(&sid) {
            is_new_session = false;
            while session.entries.len() >= self.per_session_max {
                if let Some(oldest) = session.order.pop_front() {
                    if let Some(removed) = session.entries.remove(&oldest) {
                        session.bytes = session.bytes.saturating_sub(removed.bytes);
                        self.total_entries = self.total_entries.saturating_sub(1);
                        self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
                    }
                } else {
                    break;
                }
            }
        }
        if is_new_session {
            while self.sessions.len() >= self.max_sessions {
                if !self.evict_lru_session_except(None) {
                    break;
                }
            }
        }
        while self.total_entries >= self.max_total_entries
            || self.total_bytes.saturating_add(entry_bytes) > self.max_total_bytes
        {
            if self.evict_lru_session_except(Some(&sid)) {
                continue;
            }
            if !self.pop_oldest_in_session(&sid) {
                break;
            }
        }
        let session = self.sessions.entry(sid.clone()).or_insert_with(|| SessionPromptRequests {
            entries: HashMap::new(),
            order: std::collections::VecDeque::new(),
            bytes: 0,
        });
        session.order.push_back(rid.clone());
        session.bytes = session.bytes.saturating_add(entry_bytes);
        session.entries.insert(rid, PromptRequestEntry { fingerprint, answer, bytes: entry_bytes });
        self.total_entries += 1;
        self.total_bytes = self.total_bytes.saturating_add(entry_bytes);
        self.touch_session(&sid);
    }

    #[cfg(test)]
    fn remove(&mut self, sid: &str, rid: &str) {
        if let Some(session) = self.sessions.get_mut(sid)
            && let Some(removed) = session.entries.remove(rid)
        {
            if let Some(pos) = session.order.iter().position(|id| id == rid) {
                session.order.remove(pos);
            }
            session.bytes = session.bytes.saturating_sub(removed.bytes);
            self.total_entries = self.total_entries.saturating_sub(1);
            self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            if session.entries.is_empty() {
                self.sessions.remove(sid);
                if let Some(pos) = self.session_order.iter().position(|s| s == sid) {
                    self.session_order.remove(pos);
                }
            }
        }
    }
}

type PendingOutcome = Result<J, (i64, String, Option<J>)>;

struct PendingPrompt {
    fingerprint: [u8; 32],
    notify: Rc<tokio::sync::Notify>,
    result: RefCell<Option<PendingOutcome>>,
}

thread_local! {
    static PENDING_PROMPTS: RefCell<HashMap<(String, String), Rc<PendingPrompt>>> = RefCell::new(HashMap::new());
}

thread_local! {
    static PROMPT_REQUESTS: RefCell<PromptRequestCache> = RefCell::new(PromptRequestCache::new(
        PROMPT_REQUESTS_MAX,
        PROMPT_REQUEST_SESSIONS_MAX,
        PROMPT_REQUESTS_TOTAL_MAX,
        PROMPT_REQUESTS_TOTAL_BYTES_MAX,
    ));
}
const PROMPT_REQUESTS_MAX: usize = 4096;
const PROMPT_REQUEST_SESSIONS_MAX: usize = 64;
const PROMPT_REQUESTS_TOTAL_MAX: usize = 16_384;
const PROMPT_REQUESTS_TOTAL_BYTES_MAX: usize = 16 * 1024 * 1024;
/// Longest accepted `prompt` `requestId` (protocol constant). Checked before the prompt runs so
/// every accepted id fits the cache byte budget (an uncacheable id would run without being
/// retry-safe).
use mare_protocol::PROMPT_REQUEST_ID_MAX_BYTES;
const _: () = assert!(2 * PROMPT_REQUEST_ID_MAX_BYTES + 4096 < PROMPT_REQUESTS_TOTAL_BYTES_MAX);

pub(super) fn remove_prompt_requests_session(sid: &str) {
    let _ = PROMPT_REQUESTS.try_with(|m| {
        m.borrow_mut().remove_session(sid);
    });
}

#[cfg(test)]
pub(super) fn insert_prompt_request_for_test(sid: &str, rid: &str, content: &str, answer: J) {
    PROMPT_REQUESTS.with(|m| {
        m.borrow_mut().insert(sid.to_string(), rid.to_string(), prompt_content_fingerprint(content), answer);
    });
}

#[cfg(test)]
pub(super) fn get_prompt_request_for_test(sid: &str, rid: &str) -> Option<([u8; 32], J)> {
    PROMPT_REQUESTS.with(|m| m.borrow_mut().get(sid, rid))
}

fn track_active_session(conn: &Conn, info: &J) {
    if let Some(id) = info.get("id").and_then(J::as_str) {
        *conn.session_id.borrow_mut() = Some(id.to_string());
    }
}

fn clear_deleted_session_prompt_requests(active_session: &RefCell<Option<String>>, res: &J) {
    // only a real delete clears receipts, keyed by the id the service reports as deleted; a
    // failed delete (`nil, err` -> null) keeps them so a retried prompt stays idempotent
    let Some(deleted_id) = res.get("deleted_id").and_then(J::as_str) else {
        return;
    };
    remove_prompt_requests_session(deleted_id);
    if active_session.borrow().as_deref() == Some(deleted_id) {
        *active_session.borrow_mut() = None;
    }
    if let Some(new_id) = res.get("id").and_then(J::as_str) {
        *active_session.borrow_mut() = Some(new_id.to_string());
    }
}

/// Handle one host → mare request. Errors become JSON-RPC errors.
pub(super) async fn handle(conn: &Rc<Conn>, method: &str, p: &Option<J>) -> Result<J, proto::RpcError> {
    let host = &conn.host;
    let internal = super::failure;
    let invalid = |e: String| rpc_err(codes::INVALID_PARAMS, e);
    // Domain operations are derived from service contracts; the protocol layer knows no names.
    if !ALL_METHODS.contains(&method)
        && let Some((service, operation)) = method.split_once('.')
        && conn.host.kernel.service_method(service, operation).is_some()
    {
        if !conn.initialized.get() {
            return Err(rpc_err(codes::INVALID_REQUEST, "connection not initialized; call `initialize` first"));
        }
        let arguments = p.clone().unwrap_or_else(|| json!({}));
        return super::services::call(conn, service, operation, arguments).await;
    }
    // peer socket (SPEC §5.11): only the default methods unless the session allows more
    if !conn.allowed(method) {
        return Err(rpc_err(
            codes::METHOD_NOT_FOUND,
            format!(
                "`{method}` is not allowed on the peer socket (the session can allow it: peer = {{ allow = {{ \"{method}\" }} }})"
            ),
        ));
    }
    if !ALL_METHODS.contains(&method) {
        return Err(rpc_err(codes::METHOD_NOT_FOUND, format!("unknown method `{method}`")));
    }
    if !conn.initialized.get() && !matches!(method, methods::INITIALIZE | methods::SHUTDOWN) {
        return Err(rpc_err(codes::INVALID_REQUEST, "connection not initialized; call `initialize` first"));
    }
    match method {
        methods::SERVICES_LIST
        | methods::SERVICES_CALL
        | methods::SERVICES_REGISTER
        | methods::SERVICES_UNREGISTER
        | methods::REGISTRATIONS_RELEASE => super::services::handle(conn, method, p).await,
        methods::COMMANDS_REGISTER | methods::COMMANDS_LIST | methods::COMMANDS_UNREGISTER => {
            super::commands::handle(conn, method, p).await.map_err(|(code, message)| rpc_err(code, message))
        }
        methods::PROVIDERS_REGISTER | methods::PROVIDERS_UNREGISTER => super::providers::handle(conn, method, p)
            .await
            .map_err(|(code, message)| proto::RpcError::coded(code, message)),
        methods::INITIALIZE => {
            let ip: proto::InitializeParams = params(p).map_err(invalid)?;
            if let Some(v) = &ip.protocol_version
                && !proto::compatible(v)
            {
                return Err(proto::RpcError::coded(
                    "unsupported_version",
                    format!("protocol {v} is not supported (server speaks {})", proto::PROTOCOL_VERSION),
                ));
            }
            conn.timeout
                .set(Duration::from_millis(ip.callback_timeout_ms.unwrap_or(proto::DEFAULT_CALLBACK_TIMEOUT_MS)));
            conn.approval_timeout.set(ip.approval_timeout_ms.map(Duration::from_millis));
            // a peer connection never takes over the session's UI
            let mut caps = ip.capabilities.clone();
            caps.ui &= conn.primary;
            caps.approvals &= conn.primary;
            caps.elicitation &= conn.primary;
            if caps.ui {
                forward_ui(conn).map_err(|e| internal(e.into()))?;
            }
            if caps.approvals {
                subscribe_approvals(conn).map_err(|e| internal(e.into()))?;
            }
            if !caps.tools {
                conn.active_tool_calls.borrow_mut().clear();
            }
            if caps.elicitation {
                super::mcp::subscribe_elicitation(conn).map_err(|e| internal(e.into()))?;
            }
            let withdraw_services = conn.caps.borrow().services && !caps.services;
            let withdraw_commands = conn.caps.borrow().commands && !caps.commands;
            let withdraw_providers = conn.caps.borrow().providers && !caps.providers;
            let withdraw_hooks = conn.caps.borrow().hooks && !caps.hooks;
            *conn.caps.borrow_mut() = caps;
            if withdraw_hooks {
                super::tree_hooks::withdraw_continuations(conn).await;
            }
            // Admit subsequent pipelined requests before the best-effort session lookup awaits.
            conn.initialized.set(true);
            if let Ok(info) = call_service(host, "session", "info", vec![]).await {
                track_active_session(conn, &info);
            }
            if withdraw_services {
                conn.cancel_pending(Some(methods::SERVICE_CALL), "services capability withdrawn");
                super::services::withdraw_all(conn).await;
            }
            if withdraw_commands {
                conn.cancel_pending(Some(methods::COMMAND_CALL), "commands capability withdrawn");
                super::commands::withdraw_all(conn).await;
            }
            if withdraw_providers {
                conn.cancel_pending(Some(methods::PROVIDER_STREAM), "providers capability withdrawn");
                super::providers::withdraw_all(conn).await;
            }
            let mut methods: Vec<String> =
                ALL_METHODS.iter().filter(|m| conn.allowed(m)).map(|s| s.to_string()).collect();
            methods.extend(super::services::operations(conn));
            let video = supports_video(host);
            let realtime = supports_realtime(host);
            let r = proto::InitializeResult {
                protocol_version: proto::PROTOCOL_VERSION.into(),
                server: proto::ServerInfo { name: "mare".into(), version: env!("CARGO_PKG_VERSION").into() },
                capabilities: proto::ServerCapabilities {
                    methods,
                    callbacks: conn.caps.borrow().clone(),
                    video,
                    realtime,
                    media: proto::MediaCapabilities { video, realtime_audio: realtime, voices: vec![] },
                },
                session_id: conn.session_id.borrow().clone(),
            };
            Ok(serde_json::to_value(r).unwrap_or(J::Null))
        }
        methods::SESSION_NEW => {
            super::call_service_committing(host, "session", "new", vec![]).await?;
            let info = super::committed_session_info(host).await?;
            track_active_session(conn, &info);
            Ok(info)
        }
        methods::SESSION_RESUME => {
            let sp: proto::SessionResumeParams = params_req(p).map_err(invalid)?;
            // a selector that names no session, several, or an archived one is the caller's
            // argument error and keeps its message; anything else stays masked as internal
            // the matches it lists (titles, short ids) are what `session.list` shows: a caller
            // without that grant hears only that the selector needs fixing
            let path = resolve_session(host, &sp.session, conn.primary).await.map_err(|e| {
                match e.downcast_ref::<SelectorError>() {
                    Some(err) if conn.allowed(methods::SESSION_LIST) => invalid(err.detail.clone()),
                    Some(err) => invalid(err.plain.clone()),
                    None => internal(e),
                }
            })?;
            super::call_service_committing(host, "session", "load", vec![J::String(path)]).await?;
            let info = super::committed_session_info(host).await?;
            track_active_session(conn, &info);
            Ok(info)
        }
        methods::SESSION_FORK => {
            let fp: proto::SessionForkParams = params(p).map_err(invalid)?;
            let args = match fp.before_entry {
                Some(id) => vec![J::String(id)],
                None => vec![J::Null, J::Bool(true)],
            };
            super::call_service_committing(host, "session", "fork", args).await?;
            let info = super::committed_session_info(host).await?;
            track_active_session(conn, &info);
            Ok(info)
        }
        methods::SESSION_LIST => {
            let lp: proto::SessionListParams = params(p).map_err(invalid)?;
            call_service(host, "session", "list", vec![J::Bool(lp.all)]).await.map_err(internal)
        }
        methods::QUERY_CALL => {
            let qp: proto::QueryCallParams = params_req(p).map_err(invalid)?;
            super::query::call(host, qp).await.map_err(internal)
        }
        methods::QUERY_PROVIDERS => call_service(host, "query", "providers", vec![]).await.map_err(internal),
        methods::SESSION_SEARCH_SESSIONS
        | methods::SESSION_SEARCH_EVENTS
        | methods::SESSION_READ_EVENT
        | methods::SESSION_TRACE_SESSION
        | methods::SESSION_TRACE_EVENT => super::history::query(host, method, p).await,
        methods::PROMPT_TRY => {
            let pp: proto::TryPromptParams = params_req(p).map_err(invalid)?;
            if conn.primary && host.kernel.listener_count("frontend/abort-turn") == 0 {
                return Err(proto::RpcError::coded("unsupported", "agent does not support turn-scoped cancellation"));
            }
            if conn.output_lost.get() {
                return Err(rpc_err(codes::INTERNAL_ERROR, "RPC output disconnected"));
            }
            let video_supported = supports_video(host);
            let (blocks, images) = build_ordered_input(conn, &pp.text, &pp.attachments, &[], video_supported).await?;
            let mut options = serde_json::to_value(pp.options).map_err(|e| internal(e.into()))?;
            if !blocks.is_empty() {
                options["content"] = json!(blocks);
            }
            options["images"] = json!(images);
            if let Some(obj) = options.as_object_mut() {
                obj.remove("peer_message");
            }
            if !conn.primary {
                options["source"] = json!("peer");
            } else if options.get("source").is_none() {
                options["source"] = json!("rpc");
            }
            super::call_service_scoped(
                host,
                "agent",
                "try_prompt",
                vec![J::String(pp.text), json!({"session_id": pp.session_id, "generation": pp.generation}), options],
                true,
            )
            .await
        }
        methods::SESSION_TRANSITION => {
            let mut input: proto::mutation::TransitionParams = params_req(p).map_err(invalid)?;
            let reject_attachment = |content: &J| -> Result<(), proto::RpcError> {
                if let Some(arr) = content.as_array() {
                    for b in arr {
                        if b.get("type").and_then(J::as_str) == Some("image")
                            && b.get("attachment").is_some_and(|v| !v.is_null())
                        {
                            return Err(rpc_err(
                                codes::INVALID_PARAMS,
                                "external transition content cannot specify internal image `attachment`",
                            ));
                        }
                    }
                }
                Ok(())
            };
            if let Some(initial) = input.spec.get_mut("initial").and_then(J::as_object_mut) {
                if let Some(content) = initial.get("content") {
                    reject_attachment(content)?;
                }
                if !conn.primary && matches!(initial.get("kind").and_then(J::as_str), None | Some("input")) {
                    initial.insert("source".into(), json!("peer"));
                }
            }
            if let Some(messages) = input.spec.get_mut("messages").and_then(J::as_array_mut) {
                for m in messages.iter_mut() {
                    if let Some(obj) = m.as_object_mut() {
                        if let Some(content) = obj.get("content") {
                            reject_attachment(content)?;
                        }
                        if !conn.primary {
                            obj.insert("source".into(), json!("peer"));
                        }
                    }
                }
            }
            let mut opts = json!(input.expected);
            if input.defer {
                opts["defer"] = J::Bool(true);
            }
            super::call_service_committing(host, "session", "transition", vec![input.spec, opts]).await
        }
        methods::SESSION_RENAME => {
            let rp: proto::SessionRenameParams = params_req(p).map_err(invalid)?;
            let opts = rp.session.map(|s| json!({ "session": s })).unwrap_or(J::Null);
            super::call_service_scoped(host, "session", "rename", vec![J::String(rp.name), opts], true).await
        }
        methods::SESSION_LABEL => {
            let lp: proto::SessionLabelParams = params_req(p).map_err(invalid)?;
            let opts = lp.target.map(|t| json!({ "target": t })).unwrap_or(J::Null);
            super::call_service_scoped(host, "session", "label", vec![J::String(lp.label), opts], true).await
        }
        methods::SESSION_ARCHIVE => {
            let ap: proto::SessionArchiveParams = params(p).map_err(invalid)?;
            let opts = ap.session.map(|s| json!({ "session": s })).unwrap_or(J::Null);
            super::call_service_committing(host, "session", "archive", vec![opts]).await
        }
        methods::SESSION_UNARCHIVE => {
            let up: proto::SessionUnarchiveParams = params_req(p).map_err(invalid)?;
            super::call_service_committing(host, "session", "unarchive", vec![J::String(up.session)]).await
        }
        methods::SESSION_DELETE => {
            let dp: proto::SessionDeleteParams = params(p).map_err(invalid)?;
            let arg = dp.session.map(J::String).unwrap_or(J::Null);
            let res = super::call_service_committing(host, "session", "delete", vec![arg]).await?;
            clear_deleted_session_prompt_requests(&conn.session_id, &res);
            Ok(res)
        }
        methods::SESSION_REWIND => {
            let rp: proto::SessionRewindParams = params(p).map_err(invalid)?;
            let before = rp.before_entry.map(J::String).unwrap_or(J::Null);
            let mut opts = serde_json::Map::new();
            if let Some(text) = rp.text {
                opts.insert("text".into(), J::String(text));
            }
            if rp.summarize {
                opts.insert("summarize".into(), J::Bool(true));
            }
            let lua = host.lua();
            let mut mv = mlua::MultiValue::new();
            mv.push_back(json_to_lua(lua, &before).map_err(|e| internal(e.into()))?);
            mv.push_back(json_to_lua(lua, &J::Object(opts)).map_err(|e| internal(e.into()))?);
            let req_cancel = super::request_cancel();
            let session_cancel = host.session_cancel_token();
            let mut r = match mare_shared::cancel::or_cancel_both(
                host.call_service("session", "rewind", mv),
                &req_cancel,
                Some(&session_cancel),
            )
            .await
            {
                Ok(res) => res.map_err(|e| internal(coded(lua, e)))?,
                Err(_) => {
                    return Err(proto::RpcError {
                        code: codes::CANCELLED,
                        message: "`session.rewind` cancelled".to_owned(),
                        data: Some(json!({ "code": "cancelled" })),
                    });
                }
            };
            match r.pop_front() {
                Some(mlua::Value::Nil) | None => {
                    let err = r
                        .pop_front()
                        .map(|v| lua_to_json(lua, v))
                        .transpose()
                        .map_err(|e| internal(e.into()))?
                        .unwrap_or(J::Null);
                    let detail = r
                        .pop_front()
                        .map(|v| lua_to_json(lua, v))
                        .transpose()
                        .map_err(|e| internal(e.into()))?
                        .filter(|v| !v.is_null());
                    let msg = err.as_str().map(str::to_owned).unwrap_or_else(|| "session.rewind failed".to_owned());
                    let code = if detail.as_ref().and_then(|d| d.get("rewound")).and_then(|v| v.as_bool()) == Some(true)
                    {
                        "unavailable"
                    } else if msg.contains("turn is running") {
                        "busy"
                    } else if msg.contains("no such session entry") {
                        "invalid_arguments"
                    } else {
                        "internal"
                    };
                    let mut rpc = proto::RpcError::coded(code, msg);
                    if let Some(data) = detail {
                        rpc = rpc.with_data(data);
                    }
                    Err(rpc)
                }
                Some(v) => lua_to_json(lua, v).map_err(|e| internal(e.into())),
            }
        }
        methods::PROMPT => {
            let cancel = super::request_cancel();
            let session_cancel = host.session_cancel_token();
            let pp: proto::PromptParams = params_req(p).map_err(invalid)?;
            if let Some(rid) = &pp.request_id
                && rid.len() > PROMPT_REQUEST_ID_MAX_BYTES
            {
                return Err(invalid(format!(
                    "requestId is {} bytes; at most {PROMPT_REQUEST_ID_MAX_BYTES} are allowed",
                    rid.len()
                )));
            }
            // An empty id cannot be retry-safe (it would dedupe nothing), and the schema says
            // `minLength: 1`: refuse it like an oversized one instead of running unkeyed.
            if pp.request_id.as_deref() == Some("") {
                return Err(invalid("requestId must not be empty".to_string()));
            }
            let check_open = || {
                if conn.closed.get() || cancel.is_cancelled() || session_cancel.is_cancelled() {
                    Err(proto::RpcError::coded("cancelled", "connection closed"))
                } else {
                    Ok(())
                }
            };
            check_open()?;
            // A replacement agent must support conditional abort before this connection may own
            // a turn; falling back to a global abort could cancel an unrelated peer's turn.
            if conn.primary && host.kernel.listener_count("frontend/abort-turn") == 0 {
                return Err(proto::RpcError::coded("unsupported", "agent does not support turn-scoped cancellation"));
            }
            // a blocked startup (`-c` / `--resume` found no session) refuses prompts instead of
            // holding them or running them in a silent new session (SPEC §3.3, §5.3.2); the
            // block lifts with `session.new` / `session.resume`
            let resume_err = mare_shared::cancel::or_cancel_both(
                crate::headless::resume_error(host),
                &cancel,
                Some(&session_cancel),
            )
            .await
            .map_err(|_| proto::RpcError::coded("cancelled", "connection closed"))?;
            if let Some(err) = resume_err {
                return Err(proto::RpcError::coded(
                    "unavailable",
                    format!("startup blocked: {err} — session.new or session.resume can fix it"),
                ));
            }
            check_open()?;
            let validated_schema = match &pp.output_schema {
                Some(raw) => {
                    mare_shared::schema::OutputSchema::compile(raw.clone())
                        .map_err(|e| invalid(format!("invalid outputSchema: {e}")))?;
                    mare_shared::lua::json_to_lua_lossless(host.lua(), raw)
                        .map_err(|e| invalid(format!("invalid outputSchema: {e}")))?;
                    Some(raw.clone())
                }
                None => None,
            };
            // idempotency (SPEC §5.8): the same `requestId` in the same session returns the first
            // answer's turn instead of starting another turn
            // the session (id + generation) the idempotency record is keyed to; the agent admits
            // the prompt only into that same session (`expected_session`), so a `session.new`
            // racing ahead of admission can't run it in one session and record it in another
            let mut expected_session: Option<J> = None;
            let pending_key = match pp.request_id.as_deref() {
                Some(rid) => {
                    let info_res = mare_shared::cancel::or_cancel_both(
                        call_service(host, "session", "info", vec![]),
                        &cancel,
                        Some(&session_cancel),
                    )
                    .await
                    .map_err(|_| proto::RpcError::coded("cancelled", "connection closed"))?;
                    let info = info_res.ok();
                    let sid = info
                        .as_ref()
                        .and_then(|i| i.get("id").and_then(J::as_str).map(str::to_string))
                        .unwrap_or_default();
                    if let Some(generation) = info.as_ref().and_then(|i| i.get("generation")).and_then(J::as_str)
                        && !sid.is_empty()
                    {
                        expected_session = Some(json!({ "session_id": sid, "generation": generation }));
                    }
                    check_open()?;
                    let content = serde_json::to_string(&json!({
                        "text": pp.text,
                        "attachments": pp.attachments,
                        "content": pp.content,
                        "outputSchema": validated_schema,
                    }))
                    .unwrap_or_default();
                    let fingerprint = prompt_content_fingerprint(&content);
                    drop(content);
                    if let Some((prev_fp, prev)) = PROMPT_REQUESTS.with(|m| m.borrow_mut().get(&sid, rid)) {
                        if prev_fp != fingerprint {
                            return Err(proto::RpcError::coded(
                                "request_id_conflict",
                                format!("requestId {rid:?} was already used for a different prompt"),
                            ));
                        }
                        return Ok(prev);
                    }
                    let existing_pending =
                        PENDING_PROMPTS.with(|m| m.borrow().get(&(sid.clone(), rid.to_string())).cloned());
                    if let Some(pending) = existing_pending {
                        if pending.fingerprint != fingerprint {
                            return Err(proto::RpcError::coded(
                                "request_id_conflict",
                                format!("requestId {rid:?} was already used for a different prompt"),
                            ));
                        }
                        loop {
                            if let Some(res) = pending.result.borrow().as_ref() {
                                return res.clone().map_err(|(code, message, data)| proto::RpcError {
                                    code,
                                    message,
                                    data,
                                });
                            }
                            tokio::select! {
                                biased;
                                _ = cancel.cancelled() => {
                                    return Err(proto::RpcError::coded("cancelled", "connection closed"));
                                }
                                _ = pending.notify.notified() => {}
                            }
                        }
                    }
                    let pending = Rc::new(PendingPrompt {
                        fingerprint,
                        notify: Rc::new(tokio::sync::Notify::new()),
                        result: RefCell::new(None),
                    });
                    PENDING_PROMPTS.with(|m| {
                        m.borrow_mut().insert((sid.clone(), rid.to_string()), pending.clone());
                    });
                    Some((sid, rid.to_string(), fingerprint, pending))
                }
                None => None,
            };
            struct PendingGuard {
                key: Option<(String, String, [u8; 32], Rc<PendingPrompt>)>,
            }
            impl Drop for PendingGuard {
                fn drop(&mut self) {
                    if let Some((sid, rid, _, pending)) = self.key.take() {
                        PENDING_PROMPTS.with(|m| {
                            m.borrow_mut().remove(&(sid, rid));
                        });
                        if pending.result.borrow().is_none() {
                            *pending.result.borrow_mut() =
                                Some(Err((codes::CANCELLED, "connection closed".to_string(), None)));
                        }
                        pending.notify.notify_waiters();
                    }
                }
            }
            let pending_guard = PendingGuard { key: pending_key.clone() };
            let make_dup = |v: &J| {
                let mut first = v.clone();
                if let Some(o) = first.as_object_mut() {
                    o.remove("result");
                    o.insert("duplicate".into(), J::Bool(true));
                }
                first
            };
            let remember_key = pending_key.as_ref().map(|(sid, rid, fp, _)| (sid.clone(), rid.clone(), *fp));
            let remember = move |v: &J| {
                if let Some((sid, rid, fingerprint)) = &remember_key {
                    let first = make_dup(v);
                    PROMPT_REQUESTS.with(|m| {
                        m.borrow_mut().insert(sid.clone(), rid.clone(), *fingerprint, first);
                    });
                }
            };
            let resolve_pending_ok = {
                let pending = pending_key.as_ref().map(|(_, _, _, p)| p.clone());
                move |v: &J| {
                    if let Some(p) = &pending {
                        let dup = make_dup(v);
                        *p.result.borrow_mut() = Some(Ok(dup));
                        p.notify.notify_waiters();
                    }
                }
            };
            let resolve_pending_err = {
                let pending = pending_key.as_ref().map(|(_, _, _, p)| p.clone());
                move |e: &proto::RpcError| {
                    if let Some(p) = &pending {
                        *p.result.borrow_mut() = Some(Err((e.code, e.message.clone(), e.data.clone())));
                        p.notify.notify_waiters();
                    }
                }
            };
            let video_supported = supports_video(host);
            let (blocks, images) =
                build_ordered_input(conn, &pp.text, &pp.attachments, &pp.content, video_supported).await?;
            let text = pp.text;
            // the agent tags every event of this run with the turn id (`agent/start`)
            let turn_id = new_turn_id();
            let mut opts = json!({
                "images": images,
                "turn_id": turn_id,
                "source": if conn.primary { "rpc" } else { "peer" },
            });
            if !blocks.is_empty() {
                opts["content"] = json!(blocks);
            }
            if let Some(schema) = validated_schema {
                opts["output_schema"] = schema;
            }
            if let Some(expected) = expected_session {
                opts["expected_session"] = expected;
            }
            if !pp.wait {
                opts["wait"] = J::Bool(false);
            } else if conn.output_lost.get() || conn.closed.get() || cancel.is_cancelled() {
                return Err(rpc_err(codes::INTERNAL_ERROR, "RPC output disconnected"));
            }
            let prompt_err = |r: &J| {
                let msg = r.get("error").and_then(J::as_str).unwrap_or("prompt rejected");
                // classified by the kind the agent gave, never by the text: a failure whose text
                // happens to mention output_schema stays internal
                let is_invalid = r.get("error_kind").and_then(J::as_str) == Some("invalid");
                if is_invalid {
                    rpc_err(codes::INVALID_PARAMS, msg.replace("output_schema", "outputSchema"))
                } else {
                    // only refusals the agent marked as the caller's to act on keep their message
                    // (retry later, re-read the session, drop the media); anything else — a
                    // failed queue write, a poisoned session — is internal and stays masked
                    match r.get("error_kind").and_then(J::as_str) {
                        Some(kind @ ("busy" | "stale_session" | "unsupported")) => proto::RpcError::coded(kind, msg),
                        _ => rpc_err(codes::INTERNAL_ERROR, msg),
                    }
                }
            };

            struct ListenerGuard(mare_kernel::Kernel, Option<u64>);
            impl Drop for ListenerGuard {
                fn drop(&mut self) {
                    if let Some(id) = self.1.take() {
                        self.0.off(id);
                    }
                }
            }
            let committed = Rc::new(Cell::new(false));
            let c_committed = committed.clone();
            let c_remember = remember.clone();
            let c_resolve = resolve_pending_ok.clone();
            let c_turn_id = turn_id.clone();
            let c_wait = pp.wait;
            let c_fn = host
                .lua()
                .create_function(move |_, args: mlua::MultiValue| {
                    let Some(mlua::Value::Table(tbl)) = args.front() else {
                        return Ok(mlua::Value::Nil);
                    };
                    let ev_turn_id: Option<String> = tbl.get("turn_id").ok();
                    if ev_turn_id.as_deref() != Some(c_turn_id.as_str()) {
                        return Ok(mlua::Value::Nil);
                    }
                    c_committed.set(true);
                    let kind: Option<String> = tbl.get("kind").ok();
                    if kind.as_deref() == Some("queued") {
                        let v = serde_json::to_value(proto::PromptResult { queued: true, ..Default::default() })
                            .unwrap_or(J::Null);
                        c_remember(&v);
                        c_resolve(&v);
                    } else if kind.as_deref() == Some("started") && c_wait {
                        let v = json!({ "started": true, "queued": false, "turnId": c_turn_id });
                        c_remember(&v);
                        c_resolve(&v);
                    }
                    Ok(mlua::Value::Nil)
                })
                .map_err(|e| rpc_err(codes::INTERNAL_ERROR, e.to_string()))?;
            let c_id = host
                .kernel
                .listen(
                    conn.ctx_id,
                    "agent/commit",
                    c_fn,
                    mare_kernel::ListenOptions { priority: 1_000_000, local: true, ..Default::default() },
                )
                .map_err(|e| rpc_err(codes::INTERNAL_ERROR, e.to_string()))?;
            // owned from registration on: a cancel that aborts the task before its first poll
            // drops the unpolled future, and with it this guard
            let c_guard = ListenerGuard(host.kernel.clone(), Some(c_id));

            let h = host.clone();
            let t = text;
            let wait = pp.wait;
            let task_cancel = cancel.clone();
            let task_committed = committed.clone();
            let (tx, mut rx) = tokio::sync::oneshot::channel();
            let task = tokio::task::spawn_local(async move {
                let _c_guard = c_guard;
                let _pending_guard = pending_guard;
                let res = tokio::select! {
                    biased;
                    _ = async {
                        task_cancel.cancelled().await;
                        if task_committed.get() {
                            std::future::pending::<()>().await;
                        }
                    } => {
                        let err = proto::RpcError::coded("cancelled", "connection closed");
                        resolve_pending_err(&err);
                        let _ = tx.send(Err(err));
                        return;
                    }
                    res = h.prompt(&t, opts) => res,
                };
                let out = match res {
                    Ok(ref val) if val.get("rejected").and_then(J::as_bool) == Some(true) => {
                        let err = prompt_err(val);
                        resolve_pending_err(&err);
                        Err(err)
                    }
                    Ok(val) => {
                        if val.get("queued").and_then(J::as_bool) == Some(true) {
                            let v = serde_json::to_value(proto::PromptResult { queued: true, ..Default::default() })
                                .unwrap_or(J::Null);
                            remember(&v);
                            resolve_pending_ok(&v);
                            Ok(v)
                        } else if !wait {
                            let actual_turn_id = val.get("turn_id").and_then(J::as_str).unwrap_or(&turn_id).to_string();
                            let v = json!({ "started": true, "queued": false, "turnId": actual_turn_id });
                            remember(&v);
                            resolve_pending_ok(&v);
                            Ok(v)
                        } else {
                            let v = json!({ "started": true, "queued": false, "result": val, "turnId": turn_id });
                            remember(&v);
                            resolve_pending_ok(&v);
                            Ok(v)
                        }
                    }
                    Err(e) => {
                        let err = internal(e);
                        resolve_pending_err(&err);
                        Err(err)
                    }
                };
                let _ = tx.send(out);
            });
            #[cfg(test)]
            run_test_prompt_spawned_hook(&cancel);
            tokio::select! {
                biased;
                res = &mut rx => res.unwrap_or_else(|_| Err(rpc_err(codes::INTERNAL_ERROR, "prompt task dropped"))),
                _ = cancel.cancelled() => {
                    if !committed.get() {
                        task.abort();
                    }
                    Err(proto::RpcError::coded("cancelled", "connection closed"))
                }
            }
        }
        methods::STEER => {
            let tp: proto::TextParams = params_req(p).map_err(invalid)?;
            let source = if conn.primary { "rpc" } else { "peer" };
            let cancel = super::request_cancel();
            let session_cancel = host.session_cancel_token();
            let (op_cancel, _cancel_guard) = link_cancel(&cancel, &session_cancel);
            if op_cancel.is_cancelled() {
                return Err(rpc_err(codes::CANCELLED, "cancelled"));
            }
            match host.steer_with_cancel(&tp.text, json!({ "source": source }), op_cancel.clone()).await {
                Ok(()) => Ok(ok()),
                Err(_) if op_cancel.is_cancelled() => Err(rpc_err(codes::CANCELLED, "cancelled")),
                Err(e) => Err(internal(e)),
            }
        }
        methods::FOLLOW_UP => {
            let tp: proto::TextParams = params_req(p).map_err(invalid)?;
            let source = if conn.primary { "rpc" } else { "peer" };
            let cancel = super::request_cancel();
            let session_cancel = host.session_cancel_token();
            let (op_cancel, _cancel_guard) = link_cancel(&cancel, &session_cancel);
            if op_cancel.is_cancelled() {
                return Err(rpc_err(codes::CANCELLED, "cancelled"));
            }
            match host.follow_up_with_cancel(&tp.text, json!({ "source": source }), op_cancel.clone()).await {
                Ok(()) => Ok(ok()),
                Err(_) if op_cancel.is_cancelled() => Err(rpc_err(codes::CANCELLED, "cancelled")),
                Err(e) => Err(internal(e)),
            }
        }
        methods::ABORT => {
            let ap: proto::AbortParams = params(p).map_err(invalid)?;
            let mut reply = host.abort_with_inputs_for(ap.request_id.as_deref()).await.map_err(|e| {
                let msg = e.to_string();
                if let Some(rest) = msg.strip_prefix("REQUEST_ID_CONFLICT: ") {
                    proto::RpcError::coded("request_id_conflict", rest.to_string())
                } else {
                    internal(e)
                }
            })?;
            let replayed = reply.get("replayed").and_then(J::as_bool) == Some(true);
            if let Some(obj) = reply.as_object_mut() {
                obj.remove("replayed");
            }
            if !replayed {
                conn.cancel_pending(Some(methods::APPROVAL_REQUEST), "turn cancelled");
                conn.cancel_pending(Some(methods::MCP_ELICITATION), "turn cancelled");
            }
            Ok(reply)
        }
        methods::OPTIONS_GET => {
            let gp: proto::OptionsGetParams = params(p).map_err(invalid)?;
            options_get(host, gp.keys, gp.describe).await.map_err(internal)
        }
        methods::OPTIONS_SET => {
            let sp: proto::OptionsSetParams = params_req(p).map_err(invalid)?;
            options_set(conn, sp.values).await?;
            Ok(ok())
        }
        methods::CONFIG_DESCRIBE => {
            let dp: proto::ConfigDescribeParams = params(p).map_err(invalid)?;
            config_describe(host, dp.keys).await.map_err(internal)
        }
        methods::COMMAND_RUN => {
            let cancel = super::request_cancel();
            let session_cancel = host.session_cancel_token();
            let cp: proto::CommandRunParams = params_req(p).map_err(invalid)?;
            if conn.primary && host.kernel.listener_count("frontend/abort-turn") == 0 {
                return Err(proto::RpcError::coded("unsupported", "agent does not support turn-scoped cancellation"));
            }
            if !cp.text.starts_with('/') {
                return Err(invalid("commands start with `/`".into()));
            }
            let cmd_name = cp.text[1..].split(char::is_whitespace).next().unwrap_or("");
            if cmd_name.is_empty() || !cmd_name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-:".contains(&b)) {
                return Err(invalid("invalid command syntax".into()));
            }
            // TUI-only commands (e.g. /lua runs code in mare's Lua state) are never reachable
            // over RPC or a peer connection (SPEC §5.2 lua-console)
            let local_res = mare_shared::cancel::or_cancel_both(
                commands_local_only(host, &cp.text),
                &cancel,
                Some(&session_cancel),
            )
            .await
            .map_err(|_| proto::RpcError::coded("cancelled", "connection closed"))?;
            let local_only = local_res.ok().and_then(|v| v.as_bool()).unwrap_or(false);
            if conn.closed.get() || cancel.is_cancelled() || session_cancel.is_cancelled() {
                return Err(proto::RpcError::coded("cancelled", "connection closed"));
            }
            if local_only {
                return Err(invalid("this command is only available in the terminal UI".into()));
            }
            let raw = host.submit_command(&cp.text).await;
            let res: proto::CommandRunResult = serde_json::from_value(raw).unwrap_or(proto::CommandRunResult {
                ok: true,
                message: None,
                result: None,
            });
            Ok(serde_json::to_value(res).unwrap_or_else(|_| ok()))
        }
        methods::STATE_GET => Ok(host.state().await),
        methods::STATE_SNAPSHOT => serde_json::to_value(
            mare_binding::state_namespace::snapshot(host.lua(), p.clone().unwrap_or(J::Null)).await,
        )
        .map_err(|e| internal(e.into())),
        methods::STATE_COMPARE_EXCHANGE => serde_json::to_value(
            mare_binding::state_namespace::compare_exchange(host.lua(), p.clone().unwrap_or(J::Null), None).await,
        )
        .map_err(|e| internal(e.into())),
        methods::SESSION_MESSAGES => {
            let m = call_service(host, "agent", "messages", vec![]).await.map_err(internal)?;
            let messages = match m {
                J::Array(a) => a,
                _ => vec![],
            };
            Ok(serde_json::to_value(proto::SessionMessagesResult { messages }).unwrap_or(J::Null))
        }
        methods::SESSION_ENTRIES => {
            let e = call_service(host, "session", "entries", vec![]).await.map_err(internal)?;
            let leaf = call_service(host, "session", "leaf", vec![]).await.map_err(internal)?;
            let entries = match e {
                J::Array(a) => a,
                _ => vec![],
            };
            let leaf = leaf.as_str().map(str::to_string);
            Ok(serde_json::to_value(proto::SessionEntriesResult { entries, leaf }).unwrap_or(J::Null))
        }
        methods::SESSION_RECORD => {
            let rp: proto::SessionRecordParams = params_req(p).map_err(invalid)?;
            super::records::write(host, rp).await.map_err(internal)
        }
        methods::SESSION_RECORDS => {
            let rp: proto::SessionRecordsParams = params_req(p).map_err(invalid)?;
            super::records::read(host, rp).await.map_err(internal)
        }
        methods::MODELS_LIST => {
            let m = call_service(host, "llm", "models", vec![]).await.map_err(internal)?;
            let cur = call_service(host, "llm", "current", vec![]).await.unwrap_or(J::Null);
            let models = match m {
                J::Array(a) => a,
                _ => vec![],
            };
            let current = cur.get("ref").and_then(|v| v.as_str()).map(str::to_string);
            Ok(serde_json::to_value(proto::ModelsListResult { models, current }).unwrap_or(J::Null))
        }
        methods::MCP_SERVERS
        | methods::MCP_LIST
        | methods::MCP_CONNECT
        | methods::MCP_RECONNECT
        | methods::MCP_RESOURCES
        | methods::MCP_READ
        | methods::MCP_PROMPTS
        | methods::MCP_GET => super::mcp::handle(conn, method, p).await.map_err(|(c, m)| rpc_err(c, m)),
        methods::WEB_SEARCH => {
            let p: proto::WebSearchParams = params_req(p).map_err(invalid)?;
            super::web::invoke(conn, proto::WebKind::Search, json!({"queries": p.queries}), p.timeout_ms)
                .await
                .map_err(internal)
        }
        methods::WEB_FETCH => {
            let p: proto::WebFetchParams = params_req(p).map_err(invalid)?;
            super::web::invoke(conn, proto::WebKind::Fetch, json!({"url": p.url}), p.timeout_ms).await.map_err(internal)
        }
        methods::WEB_SELECTION => {
            let p: proto::WebProvidersParams = params_req(p).map_err(invalid)?;
            super::web::inspect(conn, "selection", p.kind).await.map_err(internal)
        }
        methods::WEB_REGISTER => {
            let p: proto::WebBackendParams = params_req(p).map_err(invalid)?;
            super::web::register(conn, p).await.map_err(internal)?;
            Ok(ok())
        }
        methods::WEB_UNREGISTER => {
            let p: proto::WebBackendParams = params_req(p).map_err(invalid)?;
            super::web::unregister(conn, p).await.map_err(internal)?;
            Ok(ok())
        }
        methods::WEB_PROVIDERS => {
            let p: proto::WebProvidersParams = params_req(p).map_err(invalid)?;
            super::web::inspect(conn, "providers", p.kind).await.map_err(internal)
        }
        methods::MESSAGE_REGISTER_TYPE => {
            let rp: proto::MessageRegisterTypeParams = params_req(p).map_err(invalid)?;
            register_message_type(conn, rp).await.map_err(|(c, m)| rpc_err(c, m))?;
            Ok(json!({ "ok": true }))
        }
        methods::MESSAGE_APPEND => {
            let mp: proto::MessageAppendParams = params_req(p).map_err(invalid)?;
            let mut msg = json!({
                "type": mp.r#type,
                "content": mp.content,
            });
            if let Some(display) = mp.display {
                msg["display"] = J::Bool(display);
            }
            if let Some(details) = mp.details {
                msg["details"] = details;
            }
            let delivery = mp
                .delivery
                .map(|d| {
                    let mut obj = serde_json::Map::new();
                    if let Some(trigger) = d.trigger_turn {
                        obj.insert("trigger_turn".into(), J::Bool(trigger));
                    }
                    if let Some(as_kind) = d.deliver_as {
                        obj.insert("deliver_as".into(), serde_json::to_value(as_kind).unwrap_or(J::Null));
                    }
                    J::Object(obj)
                })
                .unwrap_or(J::Null);
            let res = call_service(host, "message", "append", vec![msg, delivery]).await.map_err(internal)?;
            Ok(res)
        }
        methods::MESSAGE_TYPES => {
            let res = call_service(host, "message", "types", vec![]).await.map_err(internal)?;
            let types = res
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|item| {
                            Some(proto::MessageTypeInfo {
                                r#type: item.get("type")?.as_str()?.to_string(),
                                has_validate: item.get("has_validate").and_then(|v| v.as_bool()).unwrap_or(false),
                                has_render: item.get("has_render").and_then(|v| v.as_bool()).unwrap_or(false),
                            })
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(serde_json::to_value(proto::MessageTypesResult { types }).unwrap_or(J::Null))
        }
        methods::ENTRY_RENDERER => {
            let ep: proto::EntryRendererParams = params_req(p).map_err(invalid)?;
            register_entry_renderer(conn, ep).await.map_err(|(c, m)| rpc_err(c, m))?;
            Ok(json!({ "ok": true }))
        }
        methods::MARKDOWN_REGISTER_TRANSFORM => {
            let tp: proto::MarkdownRegisterTransformParams = params(p).map_err(invalid)?;
            let id = register_markdown_transform(conn, tp).await.map_err(|(c, m)| rpc_err(c, m))?;
            Ok(serde_json::to_value(proto::MarkdownRegisterTransformResult { ok: true, id }).unwrap_or(J::Null))
        }
        methods::MARKDOWN_TRANSFORM => {
            let tp: proto::MarkdownTransformParams = params_req(p).map_err(invalid)?;
            let mut ctx_obj = serde_json::Map::new();
            if let Some(mt) = tp.message_type {
                ctx_obj.insert("message_type".into(), serde_json::to_value(mt).unwrap_or(J::Null));
            }
            if let Some(streaming) = tp.is_streaming {
                ctx_obj.insert("is_streaming".into(), J::Bool(streaming));
            }
            if let Some(width) = tp.available_width {
                ctx_obj.insert("available_width".into(), json!(width));
            }
            if let Some(id) = tp.message_id {
                ctx_obj.insert("message_id".into(), J::String(id));
            }
            if let Some(ts) = tp.timestamp {
                ctx_obj.insert("timestamp".into(), json!(ts));
            }
            let transformed =
                call_service(host, "ui", "transform_markdown", vec![J::String(tp.text), J::Object(ctx_obj)])
                    .await
                    .map_err(internal)?;
            let text = transformed.as_str().unwrap_or_default().to_string();
            Ok(serde_json::to_value(proto::MarkdownTransformResult { text }).unwrap_or(J::Null))
        }
        methods::COMPACT => {
            let cp: proto::CompactParams = params(p).map_err(invalid)?;
            if host.is_busy().await {
                return Err(rpc_err(codes::INTERNAL_ERROR, "agent is busy; cannot compact"));
            }
            let r = call_service(host, "compact", "run", vec![cp.instructions.map(J::String).unwrap_or(J::Null)])
                .await
                .map_err(internal)?;
            Ok(json!({ "ok": !r.is_null() && r != J::Bool(false) }))
        }
        methods::SHUTDOWN => {
            conn.cancel_pending(None, "shutdown");
            conn.shutdown_requested.set(true);
            Ok(ok())
        }
        methods::EVENTS_SUBSCRIBE => {
            let ep: proto::EventsSubscribeParams = params(p).map_err(invalid)?;
            *conn.event_filter.write().expect("event filter poisoned") =
                EventFilter { include: ep.include, exclude: ep.exclude.unwrap_or_default() };
            Ok(ok())
        }
        methods::SANDBOX_START => {
            let params: proto::SandboxRunParams = params_req(p).map_err(invalid)?;
            super::sandbox::run(conn, params, true).await.map_err(internal)
        }
        methods::SANDBOX_WAIT => {
            let params: proto::SandboxWaitParams = params_req(p).map_err(invalid)?;
            super::sandbox::wait(conn, params).await.map_err(internal)
        }
        methods::SANDBOX_RESET => super::sandbox::owned_json(conn, "reset", vec![]).await.map_err(internal),
        methods::SANDBOX_LIST => {
            let result = super::sandbox::owned_json(conn, "list", vec![]).await.map_err(internal)?;
            let prefix = format!("rpc-{}/", conn.ctx_id);
            let result = result
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|entry| {
                    let id = entry.get("id")?.as_str()?.strip_prefix(&prefix)?;
                    Some(json!({"cellId":id,"status":entry.get("status")}))
                })
                .collect::<Vec<_>>();
            Ok(json!(result))
        }
        methods::SANDBOX_STATUS => super::sandbox::owned_json(conn, "status", vec![]).await.map_err(internal),
        methods::SANDBOX_RUN => {
            let params: proto::SandboxRunParams = params_req(p).map_err(invalid)?;
            super::sandbox::run(conn, params, false).await.map_err(internal)
        }
        methods::SANDBOX_CATALOG => super::sandbox::owned_json(conn, "catalog", vec![]).await.map_err(internal),
        methods::SANDBOX_CANCEL => {
            let params: proto::SandboxCancelParams = params_req(p).map_err(invalid)?;
            let token = conn.sandbox_runs.borrow().get(&params.id).cloned();
            if let Some(token) = &token {
                token.0.cancel();
            }
            Ok(json!({"ok":token.is_some()}))
        }
        methods::TOOLS_REGISTER => {
            let tp: proto::ToolsRegisterParams = params_req(p).map_err(invalid)?;
            let ids = register_tools_batch(conn, tp.tools).await.map_err(|(code, msg)| rpc_err(code, msg))?;
            Ok(serde_json::to_value(proto::ToolsRegisterResult { ok: true, ids }).unwrap_or_else(|_| ok()))
        }
        methods::TOOLS_UNREGISTER => {
            let up: proto::ToolsUnregisterParams = params_req(p).map_err(invalid)?;
            let removed = unregister_tools(conn, up.ids).await.map_err(|(code, msg)| rpc_err(code, msg))?;
            Ok(serde_json::to_value(proto::ToolsUnregisterResult { ok: true, removed }).unwrap_or_else(|_| ok()))
        }
        methods::HOOKS_SUBSCRIBE => {
            let hp: proto::HooksSubscribeParams = params_req(p).map_err(invalid)?;
            let ids = subscribe_hooks_batch(conn, hp.hooks).await.map_err(|(code, msg)| rpc_err(code, msg))?;
            Ok(serde_json::to_value(proto::HooksSubscribeResult { ok: true, ids }).unwrap_or_else(|_| ok()))
        }
        methods::HOOKS_NEXT => {
            let np: proto::HooksNextParams = params_req(p).map_err(invalid)?;
            super::tree_hooks::next(conn, np).await.map_err(|(code, msg)| rpc_err(code, msg))
        }
        methods::HOOKS_UNSUBSCRIBE => {
            let up: proto::HooksUnsubscribeParams = params_req(p).map_err(invalid)?;
            let removed = unsubscribe_hooks(conn, up.ids).await;
            Ok(serde_json::to_value(proto::HooksUnsubscribeResult { ok: true, removed }).unwrap_or_else(|_| ok()))
        }
        methods::PEER_CLIENT_LIST
        | methods::PEER_CLIENT_CONNECT
        | methods::PEER_CLIENT_INFO
        | methods::PEER_CLIENT_STATUS
        | methods::PEER_CLIENT_SEND
        | methods::PEER_CLIENT_WAIT_MESSAGE
        | methods::PEER_CLIENT_WAIT_IDLE
        | methods::PEER_CLIENT_CLOSE => {
            peer_client::handle(conn, method, p).await.map_err(|(code, message)| rpc_err(code, message))
        }
        methods::PEER_INFO => {
            let me = mare_binding::peers::self_entry().unwrap_or(J::Null);
            let info = proto::PeerInfo {
                name: me.get("name").and_then(J::as_str).unwrap_or("mare").to_string(),
                pid: std::process::id(),
                cwd: host.cwd.to_string_lossy().into_owned(),
                version: env!("CARGO_PKG_VERSION").into(),
                allowed: ALL_METHODS
                    .iter()
                    .filter(|m| conn.allowed(m))
                    .map(|s| s.to_string())
                    .chain(super::services::operations(conn))
                    .collect(),
                delivery_modes: vec!["trigger_turn".into(), "queue_only".into()],
            };
            Ok(serde_json::to_value(info).unwrap_or(J::Null))
        }
        methods::OUTPUT_BACKENDS
        | methods::OUTPUT_SPILL
        | methods::OUTPUT_READ
        | methods::OUTPUT_RELEASE
        | methods::OUTPUT_SPILL_BYTES
        | methods::OUTPUT_READ_BYTES => {
            let request = super::output::parse(method, p).map_err(invalid)?;
            super::output::output(conn, request).await.map_err(internal)
        }
        methods::MARKDOWN_PRESENT
        | methods::MARKDOWN_SNAPSHOT
        | methods::MARKDOWN_CANCEL
        | methods::MARKDOWN_RELEASE
        | methods::MARKDOWN_PRESENTERS => {
            super::presentations::handle(conn, method, p).await.map_err(|e| invalid(e.to_string()))
        }
        methods::STATUS_GET => call_service(host, "status", "get", vec![]).await.map_err(internal),
        methods::PEER_MESSAGE => {
            let mp: proto::PeerMessageParams = params_req(p).map_err(invalid)?;
            let notify_when_idle = mp.notify_when_idle;
            let status =
                inbound_message(conn, mp).await.map_err(|(code, message)| proto::RpcError::coded(code, message))?;
            // Invalid/refused messages must not leave an idle subscription behind.
            if notify_when_idle {
                conn.idle_waiters.set(conn.idle_waiters.get().saturating_add(1));
            }
            Ok(serde_json::to_value(status).unwrap_or(J::Null))
        }
        methods::PEER_IDLE_SUBSCRIBE => {
            let params: proto::PeerIdleSubscribeParams = params_req(p).map_err(invalid)?;
            inbound::subscribe_idle(conn, params).await.map_err(|(code, message)| proto::RpcError::coded(code, message))
        }
        methods::PEER_IDLE_UNSUBSCRIBE => {
            let params: proto::PeerIdleUnsubscribeParams = params_req(p).map_err(invalid)?;
            inbound::unsubscribe_idle(conn, params).map_err(|(code, message)| proto::RpcError::coded(code, message))
        }
        methods::PEER_NOTIFY_WHEN_IDLE => {
            conn.idle_waiters.set(conn.idle_waiters.get() + 1);
            Ok(ok())
        }
        methods::REALTIME_START => {
            let rp: proto::RealtimeStartParams = params(p).map_err(invalid)?;
            if !supports_realtime(host) {
                return Err(unsupported(
                    "realtime",
                    "`realtime.start` is unsupported: no realtime audio backend is available",
                ));
            }
            call_service(host, "realtime", "start", vec![serde_json::to_value(rp).unwrap_or(J::Null)])
                .await
                .map_err(internal)
        }
        methods::REALTIME_APPEND => {
            let rp: proto::RealtimeAppendParams = params(p).map_err(invalid)?;
            if !supports_realtime(host) {
                return Err(unsupported(
                    "realtime",
                    "`realtime.append` is unsupported: no realtime audio backend is available",
                ));
            }
            call_service(host, "realtime", "append", vec![serde_json::to_value(rp).unwrap_or(J::Null)])
                .await
                .map_err(internal)
        }
        methods::REALTIME_STOP => {
            let rp: proto::RealtimeStopParams = params(p).map_err(invalid)?;
            if !supports_realtime(host) {
                return Err(unsupported(
                    "realtime",
                    "`realtime.stop` is unsupported: no realtime audio backend is available",
                ));
            }
            call_service(host, "realtime", "stop", vec![serde_json::to_value(rp).unwrap_or(J::Null)])
                .await
                .map_err(internal)
        }
        methods::FS_READ => fs_rpc::handle_read(conn, p).await.map_err(|(c, m)| proto::RpcError::coded(c, m)),
        methods::FS_WRITE => fs_rpc::handle_write(conn, p).await.map_err(|(c, m)| proto::RpcError::coded(c, m)),
        methods::FS_LIST => fs_rpc::handle_list(conn, p).await.map_err(|(c, m)| proto::RpcError::coded(c, m)),
        methods::FS_STAT => fs_rpc::handle_stat(conn, p).await.map_err(|(c, m)| proto::RpcError::coded(c, m)),
        methods::FS_WATCH => fs_rpc::handle_watch(conn, p).await.map_err(|(c, m)| proto::RpcError::coded(c, m)),
        methods::FS_UNWATCH => fs_rpc::handle_unwatch(conn, p).await.map_err(|(c, m)| proto::RpcError::coded(c, m)),
        methods::PROCESS_SPAWN => proc_rpc::handle_spawn(conn, p).await.map_err(|(c, m)| proto::RpcError::coded(c, m)),
        methods::PROCESS_WRITE => proc_rpc::handle_write(conn, p).await.map_err(|(c, m)| proto::RpcError::coded(c, m)),
        methods::PROCESS_KILL => proc_rpc::handle_kill(conn, p).await.map_err(|(c, m)| proto::RpcError::coded(c, m)),
        methods::PROCESS_RESIZE => {
            proc_rpc::handle_resize(conn, p).await.map_err(|(c, m)| proto::RpcError::coded(c, m))
        }
        methods::PACKAGES_STATUS => super::packages::packages_status(host, p).await.map_err(|(c, m)| rpc_err(c, m)),
        methods::PACKAGES_INSTALL => super::packages::packages_action(host, super::packages::PkgOp::Install, p)
            .await
            .map_err(|(c, m)| rpc_err(c, m)),
        methods::PACKAGES_UPDATE => super::packages::packages_action(host, super::packages::PkgOp::Update, p)
            .await
            .map_err(|(c, m)| rpc_err(c, m)),
        methods::PACKAGES_REMOVE => super::packages::packages_action(host, super::packages::PkgOp::Remove, p)
            .await
            .map_err(|(c, m)| rpc_err(c, m)),
        methods::PACKAGES_DIRS => super::packages::packages_dirs(host, p).await.map_err(|(c, m)| rpc_err(c, m)),
        methods::FLAGS_LIST => Ok(super::packages::flags_list(host)),
        methods::FLAGS_GET => super::packages::flags_get(host, p).map_err(|(c, m)| rpc_err(c, m)),
        methods::AGENT_SPAWN
        | methods::AGENT_LIST
        | methods::AGENT_GET
        | methods::AGENT_WAIT
        | methods::AGENT_STEER
        | methods::AGENT_CANCEL
        | methods::JOBS_LIST
        | methods::JOBS_READ
        | methods::JOBS_BACKGROUND
        | methods::JOBS_KILL => super::agent_jobs::handle(conn, method, p).await,
        methods::UI_SELECT_HIGHLIGHT => {
            let hp: proto::UiSelectHighlightParams = params_req(p).map_err(invalid)?;
            let cb = conn.active_selects.borrow().get(&hp.select_id).cloned();
            let Some(cb) = cb else {
                return Ok(serde_json::to_value(proto::UiSelectHighlightResult { preview: None }).unwrap_or(J::Null));
            };
            let v: Value = cb.call_async((hp.index + 1, hp.tab + 1)).await.map_err(|e| internal(e.into()))?;
            let preview = if matches!(v, Value::Nil) {
                None
            } else {
                Some(mare_binding::ui::render_node_text(&host.ui, v, 80).map_err(|e| internal(e.into()))?)
            };
            Ok(serde_json::to_value(proto::UiSelectHighlightResult { preview }).unwrap_or(J::Null))
        }
        methods::TERMINAL_OPEN => terminal::open(conn, params(p).map_err(invalid)?).await.map_err(internal),
        methods::TERMINAL_SEND => terminal::send(conn, params_req(p).map_err(invalid)?).await.map_err(internal),
        methods::TERMINAL_READ => terminal::read(conn, params_req(p).map_err(invalid)?).await.map_err(internal),
        methods::TERMINAL_SIGNAL => terminal::signal(conn, params_req(p).map_err(invalid)?).await.map_err(internal),
        methods::TERMINAL_RESIZE => terminal::resize(conn, params_req(p).map_err(invalid)?).await.map_err(internal),
        methods::TERMINAL_CLOSE => terminal::close(conn, params_req(p).map_err(invalid)?).await.map_err(internal),
        methods::TERMINAL_LIST => {
            let _: proto::EmptyParams = params(p).map_err(invalid)?;
            terminal::list(conn).await.map_err(internal)
        }
        other => Err(rpc_err(codes::METHOD_NOT_FOUND, format!("unknown method `{other}`"))),
    }
}

enum IndexResolution {
    Exact(Box<mare_store::index::Row>),
    Rows(Vec<mare_store::index::Row>),
}

#[cfg(test)]
static TEST_INDEX_HOOK: std::sync::Mutex<Option<Box<dyn Fn() + Send + Sync>>> = std::sync::Mutex::new(None);

#[cfg(test)]
static TEST_SESSIONS_ROOT: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);

#[cfg(test)]
type PromptSpawnedHook = Box<dyn Fn(&tokio_util::sync::CancellationToken) + Send + Sync>;

/// Runs right after the `prompt` task is spawned and before it is first polled.
#[cfg(test)]
static TEST_PROMPT_SPAWNED_HOOK: std::sync::Mutex<Option<PromptSpawnedHook>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn run_test_prompt_spawned_hook(cancel: &tokio_util::sync::CancellationToken) {
    let hook = TEST_PROMPT_SPAWNED_HOOK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(f) = hook.as_ref() {
        f(cancel);
    }
}

#[cfg(test)]
fn run_test_index_hook() {
    let hook = TEST_INDEX_HOOK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(f) = hook.as_ref() {
        f();
    }
}

/// Query `mare_store::index` for regular sessions (`Kinds::Sessions`) on a blocking thread:
/// tries a checked exact-ID lookup first so unrelated corrupt/child rows cannot block exact ID
/// resume, then falls back to `reconcile` + `list_checked` for prefix/name resolution.
fn load_index_for_query(root: &std::path::Path, s: &str) -> Result<IndexResolution> {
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

/// A session selector the caller must fix (no match, ambiguous, archived, empty). `detail` may
/// name other sessions (titles, short ids); `plain` names nothing but the caller's own input.
#[derive(Debug)]
struct SelectorError {
    detail: String,
    plain: String,
}

impl SelectorError {
    fn same(message: String) -> Self {
        Self { plain: message.clone(), detail: message }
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

fn refuse_if_archived(id: &str, archived: bool) -> Result<()> {
    if archived {
        let short: String = id.chars().take(8).collect();
        return Err(SelectorError {
            detail: format!("session `{short}` is archived — unarchive it first"),
            plain: "that session is archived — unarchive it first".to_string(),
        }
        .into());
    }
    Ok(())
}

/// Resolve a session selector against candidates: exact id wins, otherwise unique id prefix or
/// case-insensitive normalized session name; ambiguous matches, archived sessions, and path
/// substrings are rejected.
fn resolve_session_candidates<I>(candidates: I, s: &str) -> Result<String>
where
    I: IntoIterator<Item = SessionCandidate>,
{
    if s.is_empty() {
        return Err(SelectorError::same("no session given".into()).into());
    }
    let norm_query = mare_store::index::normalize_title(s).to_lowercase();
    let mut hits: Vec<SessionHit> = Vec::new();
    let mut seen_paths = std::collections::HashSet::new();

    for c in candidates {
        if c.path.is_empty() {
            continue;
        }
        if !c.id.is_empty() && c.id == s {
            refuse_if_archived(&c.id, c.archived)?;
            return Ok(c.path);
        }
        let by_id = !c.id.is_empty() && c.id.starts_with(s);
        let by_name = !norm_query.is_empty() && c.title.as_deref().is_some_and(|t| t.to_lowercase() == norm_query);
        if (by_id || by_name) && seen_paths.insert(c.path.clone()) {
            hits.push(SessionHit { path: c.path, id: c.id, title: c.title, archived: c.archived });
        }
    }

    match hits.len() {
        0 => Err(SelectorError::same(format!("no session matches `{s}`")).into()),
        1 => {
            let hit = hits.into_iter().next().expect("len == 1");
            refuse_if_archived(&hit.id, hit.archived)?;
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
            Err(SelectorError {
                detail: format!("`{s}` matches {n} sessions: {}{suffix} — give more of the id", desc.join(", ")),
                plain: format!("`{s}` matches more than one session — give more of the id"),
            }
            .into())
        }
    }
}

fn resolve_session_from_index_rows(rows: &[mare_store::index::Row], s: &str) -> Result<String> {
    resolve_session_candidates(
        rows.iter().map(|r| SessionCandidate {
            path: r.path.clone(),
            id: r.id.clone(),
            title: r.title.clone(),
            archived: r.archived_at.is_some(),
        }),
        s,
    )
}

fn resolve_session_from_service_entries(entries: &[J], s: &str) -> Result<String> {
    resolve_session_candidates(
        entries.iter().map(|e| {
            let id = e.get("id").or_else(|| e.pointer("/header/id")).and_then(|v| v.as_str()).unwrap_or("").to_string();
            let path = e.get("path").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let title = e
                .get("title")
                .or_else(|| e.get("name"))
                .and_then(|v| v.as_str())
                .filter(|t| !t.is_empty())
                .map(mare_store::index::normalize_title);
            let archived = e.get("archived").and_then(|v| v.as_bool()).unwrap_or(false);
            SessionCandidate { path, id, title, archived }
        }),
        s,
    )
}

fn is_path_like_session_selector(s: &str) -> bool {
    s.contains('/') || s.contains('\\') || s.ends_with(".jsonl") || std::path::Path::new(s).is_absolute()
}

/// A session path (when `allow_path` is true for the primary caller), or an exact id,
/// case-insensitive normalized session name, or unique id prefix looked up in the built-in
/// session index (or `session.list` when a custom plugin replaces the `session` service).
async fn resolve_session(host: &Host, s: &str, allow_path: bool) -> Result<String> {
    if s.is_empty() {
        return Err(SelectorError::same("no session given".into()).into());
    }
    if is_path_like_session_selector(s) {
        if !allow_path {
            return Err(SelectorError::same(format!("no session matches `{s}`")).into());
        }
        let p = s.to_string();
        if tokio::task::spawn_blocking(move || std::path::Path::new(&p).is_file()).await? {
            return Ok(s.to_string());
        }
    }
    let is_builtin = matches!(
        host.kernel.service_provider("session"),
        Some((ref name, mare_kernel::Origin::Builtin)) if name == "session"
    );
    if !is_builtin {
        let list = call_service(host, "session", "list", vec![J::Bool(true)]).await?;
        let entries = list.as_array().map(Vec::as_slice).unwrap_or(&[]);
        return resolve_session_from_service_entries(entries, s);
    }
    #[cfg(test)]
    let root = TEST_SESSIONS_ROOT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .unwrap_or_else(mare_shared::paths::sessions_dir);
    #[cfg(not(test))]
    let root = mare_shared::paths::sessions_dir();
    let query = s.to_string();
    match tokio::task::spawn_blocking(move || load_index_for_query(&root, &query)).await?? {
        IndexResolution::Exact(row) => {
            refuse_if_archived(&row.id, row.archived_at.is_some())?;
            Ok(row.path)
        }
        IndexResolution::Rows(rows) => resolve_session_from_index_rows(&rows, s),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fp(s: &str) -> [u8; 32] {
        prompt_content_fingerprint(s)
    }

    #[test]
    fn prompt_request_cache_evicts_per_session_without_touching_other_sessions() {
        // Total budget 5 is tight enough that filling s1 would exceed it unless s1's own
        // oldest entry is evicted first.
        let mut cache = PromptRequestCache::new(3, 8, 5, 1024 * 1024);
        cache.insert("s1".into(), "r1".into(), fp("c1"), json!({"turn": 1}));
        cache.insert("s2".into(), "r1".into(), fp("other-1"), json!({"turn": 10}));
        cache.insert("s2".into(), "r2".into(), fp("other-2"), json!({"turn": 11}));

        // Fill s1 past its cap of 3: only s1's oldest entry ("r1") is evicted.
        cache.insert("s1".into(), "r2".into(), fp("c2"), json!({"turn": 2}));
        cache.insert("s1".into(), "r3".into(), fp("c3"), json!({"turn": 3}));
        cache.insert("s1".into(), "r4".into(), fp("c4"), json!({"turn": 4}));

        assert!(cache.get("s1", "r1").is_none(), "oldest s1 entry should be evicted");
        assert_eq!(cache.get("s1", "r2").unwrap().1, json!({"turn": 2}));
        assert_eq!(cache.get("s1", "r3").unwrap().1, json!({"turn": 3}));
        assert_eq!(cache.get("s1", "r4").unwrap().1, json!({"turn": 4}));

        // s2's receipts must remain intact.
        assert_eq!(cache.get("s2", "r1").unwrap().1, json!({"turn": 10}));
        assert_eq!(cache.get("s2", "r2").unwrap().1, json!({"turn": 11}));
        assert_eq!(cache.total_entries, 5);
    }

    #[test]
    fn prompt_request_cache_evicts_lru_session_on_global_session_limit() {
        let mut cache = PromptRequestCache::new(4, 2, 16, 1024 * 1024);
        cache.insert("s1".into(), "r1".into(), fp("c1"), json!({"turn": 1}));
        cache.insert("s2".into(), "r1".into(), fp("c2"), json!({"turn": 2}));

        // Touching s1 via get makes s2 the least-recently-used session.
        assert_eq!(cache.get("s1", "r1").unwrap().1, json!({"turn": 1}));

        // Adding s3 exceeds max_sessions=2 and must evict s2, keeping s1 intact.
        cache.insert("s3".into(), "r1".into(), fp("c3"), json!({"turn": 3}));
        assert!(cache.get("s2", "r1").is_none(), "LRU session s2 should be evicted");
        assert_eq!(cache.get("s1", "r1").unwrap().1, json!({"turn": 1}));
        assert_eq!(cache.get("s3", "r1").unwrap().1, json!({"turn": 3}));
        assert_eq!(cache.sessions.len(), 2);
        assert_eq!(cache.total_entries, 2);
    }

    #[test]
    fn prompt_request_cache_evicts_lru_session_on_global_total_entry_budget() {
        let mut cache = PromptRequestCache::new(4, 10, 4, 1024 * 1024);
        cache.insert("s1".into(), "r1".into(), fp("c1"), json!({"turn": 1}));
        cache.insert("s1".into(), "r2".into(), fp("c2"), json!({"turn": 2}));
        cache.insert("s1".into(), "r3".into(), fp("c3"), json!({"turn": 3}));
        cache.insert("s2".into(), "r1".into(), fp("d1"), json!({"turn": 10}));
        assert_eq!(cache.total_entries, 4);

        // Inserting into s3 exceeds max_total_entries=4 and must evict LRU session s1 (3 entries),
        // keeping active session s2 intact.
        cache.insert("s3".into(), "r1".into(), fp("e1"), json!({"turn": 20}));
        assert!(cache.get("s1", "r1").is_none(), "LRU session s1 should be evicted");
        assert_eq!(cache.get("s2", "r1").unwrap().1, json!({"turn": 10}));
        assert_eq!(cache.get("s3", "r1").unwrap().1, json!({"turn": 20}));
        assert_eq!(cache.total_entries, 2);
    }

    #[test]
    fn prompt_request_cache_evicts_lru_session_on_global_byte_budget() {
        let small = json!({"turn": 1});
        let single_bytes = prompt_entry_bytes("r1", &small);
        // Allow two small entries, but not a third.
        let max_bytes = single_bytes * 2 + 16;
        let mut cache = PromptRequestCache::new(16, 16, 1024, max_bytes);

        cache.insert("s1".into(), "r1".into(), fp("c1"), small.clone());
        cache.insert("s2".into(), "r1".into(), fp("c2"), small.clone());
        assert_eq!(cache.total_entries, 2);
        assert!(cache.total_bytes <= max_bytes);

        // Touch s1 so s2 becomes the LRU session.
        assert!(cache.get("s1", "r1").is_some());

        // Inserting into s3 exceeds max_bytes and must evict LRU session s2, keeping s1 intact.
        cache.insert("s3".into(), "r1".into(), fp("c3"), small);
        assert!(cache.get("s2", "r1").is_none(), "LRU session s2 should be evicted on byte budget");
        assert!(cache.get("s1", "r1").is_some(), "active session s1 must remain");
        assert!(cache.get("s3", "r1").is_some(), "new session s3 must be cached");
        assert!(cache.total_bytes <= max_bytes);
    }

    #[test]
    fn prompt_request_cache_skips_oversized_entry_without_evicting_existing() {
        let small = json!({"turn": 1});
        let max_bytes = prompt_entry_bytes("r1", &small) + 32;
        let mut cache = PromptRequestCache::new(16, 16, 1024, max_bytes);
        cache.insert("s1".into(), "r1".into(), fp("c1"), small.clone());

        let huge_answer = json!({"turn": 2, "note": "x".repeat(max_bytes)});
        cache.insert("s2".into(), "r2".into(), fp("c2"), huge_answer);

        assert_eq!(cache.get("s1", "r1").unwrap().1, small);
        assert!(cache.get("s2", "r2").is_none(), "entry larger than max_total_bytes must not be cached");
        assert!(cache.total_bytes <= max_bytes);
    }

    #[test]
    fn prompt_request_cache_stores_fixed_fingerprint_for_large_content() {
        let answer = json!({"turnId": "t1", "duplicate": true});
        let max_bytes = prompt_entry_bytes("r1", &answer) + 64;
        let mut cache = PromptRequestCache::new(16, 16, 1024, max_bytes);
        let large_prompt = "a".repeat(1024 * 1024);
        cache.insert("s1".into(), "r1".into(), fp(&large_prompt), answer.clone());

        let (stored_fp, stored_answer) =
            cache.get("s1", "r1").expect("large prompt fingerprint must fit in small byte budget");
        assert_eq!(stored_fp, fp(&large_prompt));
        assert_ne!(stored_fp, fp("different"));
        assert_eq!(stored_answer, answer);
        assert_eq!(cache.total_bytes, prompt_entry_bytes("r1", &answer));
    }

    #[test]
    fn prompt_request_cache_remove_session_clears_entries_and_frees_budget() {
        let mut cache = PromptRequestCache::new(4, 2, 4, 1024 * 1024);
        cache.insert("s1".into(), "r1".into(), fp("c1"), json!({"turn": 1}));
        cache.insert("s1".into(), "r2".into(), fp("c2"), json!({"turn": 2}));
        cache.insert("s2".into(), "r1".into(), fp("d1"), json!({"turn": 10}));
        assert_eq!(cache.total_entries, 3);
        let before_bytes = cache.total_bytes;

        assert!(cache.remove_session("s1"));
        assert!(!cache.remove_session("s1"));
        assert!(cache.get("s1", "r1").is_none());
        assert_eq!(cache.total_entries, 1);
        assert!(cache.total_bytes < before_bytes);
        assert_eq!(cache.sessions.len(), 1);
        assert_eq!(cache.get("s2", "r1").unwrap().1, json!({"turn": 10}));

        // Budget is freed so s3 can be inserted without evicting s2.
        cache.insert("s3".into(), "r1".into(), fp("e1"), json!({"turn": 20}));
        assert_eq!(cache.get("s2", "r1").unwrap().1, json!({"turn": 10}));
        assert_eq!(cache.get("s3", "r1").unwrap().1, json!({"turn": 20}));
        assert_eq!(cache.total_entries, 2);
    }

    #[test]
    fn prompt_request_cache_thread_local_session_removal_cleans_deleted_session_only() {
        PROMPT_REQUESTS.with(|m| {
            let mut cache = m.borrow_mut();
            cache.insert("lz225-deleted".into(), "r1".into(), fp("c1"), json!({"turn": 1}));
            cache.insert("lz225-active".into(), "r1".into(), fp("c2"), json!({"turn": 2}));
        });

        remove_prompt_requests_session("lz225-deleted");

        PROMPT_REQUESTS.with(|m| {
            let mut cache = m.borrow_mut();
            assert!(cache.get("lz225-deleted", "r1").is_none(), "deleted session entry must be cleared");
            assert_eq!(cache.get("lz225-active", "r1").unwrap().1, json!({"turn": 2}));
            cache.remove_session("lz225-active");
        });
    }

    #[test]
    fn prompt_request_cache_session_delete_clears_only_deleted_session() {
        let s_del = "lz225-del-current";
        let s_other = "lz225-del-other";
        let s_next = "lz225-del-next";
        insert_prompt_request_for_test(s_del, "r1", "c1", json!({"turn": 1}));
        insert_prompt_request_for_test(s_other, "r1", "c2", json!({"turn": 2}));

        let active = RefCell::new(Some(s_del.to_string()));
        clear_deleted_session_prompt_requests(&active, &json!({"deleted_id": s_del, "id": s_next}));

        assert_eq!(active.borrow().as_deref(), Some(s_next));
        assert!(get_prompt_request_for_test(s_del, "r1").is_none(), "deleted session cache must be cleared");
        assert!(get_prompt_request_for_test(s_other, "r1").is_some(), "other session cache must remain intact");

        // Deleting a non-current session by path/target also resolves via `deleted_id` without disturbing active.
        clear_deleted_session_prompt_requests(&active, &json!({"deleted_id": s_other, "id": s_next}));
        assert_eq!(active.borrow().as_deref(), Some(s_next));
        assert!(get_prompt_request_for_test(s_other, "r1").is_none());

        // A failed delete (`nil, err` reaches here as null) clears nothing and keeps the active id.
        insert_prompt_request_for_test(s_next, "r1", "c3", json!({"turn": 3}));
        clear_deleted_session_prompt_requests(&active, &J::Null);
        assert_eq!(active.borrow().as_deref(), Some(s_next));
        assert!(get_prompt_request_for_test(s_next, "r1").is_some(), "failed delete must keep receipts");
        PROMPT_REQUESTS.with(|m| m.borrow_mut().remove_session(s_next));
    }

    #[test]
    fn prompt_entry_bytes_counts_both_key_copies_and_container_overhead() {
        let answer = json!({"turnId": "t1"});
        let base = prompt_entry_bytes("", &answer);
        assert_eq!(
            base,
            std::mem::size_of::<PromptRequestEntry>() + PROMPT_REQUEST_ENTRY_OVERHEAD + json_estimated_bytes(&answer)
        );
        // the id is held twice: as the `entries` map key and in the `order` queue
        assert_eq!(prompt_entry_bytes("abcd", &answer) - base, 8);
        // the longest accepted requestId always fits the global budget, so it is always cached
        let longest = "r".repeat(PROMPT_REQUEST_ID_MAX_BYTES);
        let mut cache = PromptRequestCache::new(16, 16, 1024, PROMPT_REQUESTS_TOTAL_BYTES_MAX);
        cache.insert("s1".into(), longest.clone(), fp("c1"), answer.clone());
        assert_eq!(cache.get("s1", &longest).unwrap().1, answer);
        assert_eq!(cache.total_bytes, prompt_entry_bytes(&longest, &answer));
    }

    #[test]
    fn resolve_session_from_entries_matches_id_prefix_and_name_and_rejects_ambiguity() {
        let entries = vec![
            json!({ "id": "aaaa1111-0000-0000-0000-000000000001", "path": "/s/one.jsonl", "title": "bbbb2222-0000-0000-0000-000000000002" }),
            json!({ "id": "bbbb2222-0000-0000-0000-000000000002", "path": "/s/two.jsonl", "title": "Alpha" }),
            json!({ "id": "aaaa9999-0000-0000-0000-000000000003", "path": "/s/three.jsonl", "name": "alpha" }),
            json!({ "id": "cccc3333-0000-0000-0000-000000000004", "path": "/s/four.jsonl", "title": "old-work", "archived": true }),
            json!({ "id": "dddd4444-0000-0000-0000-000000000005", "path": "/s/five.jsonl", "title": "dddd4444", "archived": true }),
        ];

        // Exact id wins over colliding title on entry 0.
        assert_eq!(
            resolve_session_from_service_entries(&entries, "bbbb2222-0000-0000-0000-000000000002").unwrap(),
            "/s/two.jsonl"
        );
        // Unique id prefix succeeds.
        assert_eq!(resolve_session_from_service_entries(&entries, "aaaa9").unwrap(), "/s/three.jsonl");
        // Ambiguous id prefix is rejected.
        let amb_id = resolve_session_from_service_entries(&entries, "aaaa").unwrap_err().to_string();
        assert!(amb_id.contains("matches 2 sessions"), "{amb_id}");
        // Ambiguous case-insensitive name is rejected.
        let amb_name = resolve_session_from_service_entries(&entries, "ALPHA").unwrap_err().to_string();
        assert!(amb_name.contains("matches 2 sessions"), "{amb_name}");
        // Archived session matched only by name is rejected.
        let arch_err = resolve_session_from_service_entries(&entries, "old-work").unwrap_err().to_string();
        assert!(arch_err.contains("archived"), "{arch_err}");
        // Archived session whose name overlaps its own id prefix is also rejected.
        let arch_overlap = resolve_session_from_service_entries(&entries, "dddd4444").unwrap_err().to_string();
        assert!(arch_overlap.contains("archived"), "{arch_overlap}");
        // Path substring must not match.
        let path_sub = resolve_session_from_service_entries(&entries, "one.jsonl").unwrap_err().to_string();
        assert!(path_sub.contains("no session matches"), "{path_sub}");
        // Empty input is rejected.
        assert!(resolve_session_from_service_entries(&entries, "").is_err());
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

        // Build the index while both are valid, verify the child is indexed with kind = "agent",
        // then corrupt the child session header.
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

        // Exact ID lookup bypasses the corrupt agent row.
        match load_index_for_query(dir.path(), healthy_id).unwrap() {
            IndexResolution::Exact(row) => assert_eq!(row.path, mare_store::index::norm(&healthy)),
            IndexResolution::Rows(_) => panic!("expected exact ID hit"),
        }

        // Prefix/name lookup (Kinds::Sessions) also excludes the corrupt agent row.
        match load_index_for_query(dir.path(), &healthy_id[..8]).unwrap() {
            IndexResolution::Rows(rows) => {
                assert_eq!(rows.len(), 1);
                assert_eq!(rows[0].id, healthy_id);
            }
            IndexResolution::Exact(_) => panic!("expected prefix Rows hit"),
        }
    }

    #[test]
    fn rpc_session_resume_index_work_does_not_block_options_get_on_real_rpc_path() {
        if std::env::var_os("MARE_ISOLATED_TEST").is_none() {
            let home = tempfile::tempdir().unwrap();
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "rpc::dispatch::tests::rpc_session_resume_index_work_does_not_block_options_get_on_real_rpc_path",
                ])
                .env("MARE_HOME", home.path())
                .env("MARE_ISOLATED_TEST", "1")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "isolated child test failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
            return;
        }

        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let mare_home = std::path::PathBuf::from(std::env::var_os("MARE_HOME").expect("MARE_HOME must be set"));
        let isolated_sessions = mare_shared::paths::sessions_dir();
        assert!(isolated_sessions.starts_with(&mare_home), "{}", isolated_sessions.display());

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        let ws = mare_home.join("ws");
        let proj_dir = isolated_sessions.join("proj");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&proj_dir).unwrap();
        let iso_path = proj_dir.join("2026-01-01T00-00-00_iso.jsonl");
        let iso_id = "isolated-sess-0001";
        std::fs::write(
            &iso_path,
            format!(
                "{}\n{}\n",
                json!({"type": "session", "version": 2, "id": iso_id, "cwd": &ws}),
                json!({"type": "name", "name": "isolated-target"}),
            ),
        )
        .unwrap();

        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);

        *TEST_SESSIONS_ROOT.lock().unwrap() = Some(isolated_sessions.clone());
        *TEST_INDEX_HOOK.lock().unwrap() = Some(Box::new(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.lock().unwrap().recv();
        }));

        local.block_on(&rt, async move {
            let host = Host::new(mare_host::HostOptions {
                cwd: ws.clone(),
                mode: mare_plugin::Mode::Print,
                config: json!({"model": "faux/echo", "plugins": {"permissions": {"enabled": false}}}),
                load_init: false,
                project_trusted: false,
                args: json!({}),
                no_user_plugins: true,
            })
            .await
            .unwrap();

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
            let server_task =
                tokio::task::spawn_local(super::super::serve::serve(host.clone(), sr, sw, true, async move {
                    let _ = shutdown_rx.await;
                }));

            // Drive the client from a separate OS thread with bounded timeouts so a blocked
            // single-threaded server LocalSet fails promptly instead of hanging.
            let client_thread = std::thread::spawn(move || {
                let crt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                crt.block_on(async move {
                    let (cr, mut cw) = tokio::io::split(client);
                    let mut cr = tokio::io::BufReader::new(cr);
                    let mut line = String::new();

                    cw.write_all(br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#)
                        .await
                        .unwrap();
                    cw.write_all(b"\n").await.unwrap();
                    cw.flush().await.unwrap();
                    tokio::time::timeout(std::time::Duration::from_secs(2), cr.read_line(&mut line))
                        .await
                        .expect("initialize timeout")
                        .unwrap();

                    // Start session.resume; it must enter spawn_blocking(load_index_for_query)
                    // against the isolated session root.
                    cw.write_all(
                        br#"{"jsonrpc":"2.0","id":2,"method":"session.resume","params":{"session":"isolated-target"}}"#,
                    )
                    .await
                    .unwrap();
                    cw.write_all(b"\n").await.unwrap();
                    cw.flush().await.unwrap();

                    entered_rx
                        .recv_timeout(std::time::Duration::from_secs(5))
                        .expect("session.resume did not enter index work");

                    // While session.resume's index work is held, options.get must still respond.
                    cw.write_all(br#"{"jsonrpc":"2.0","id":3,"method":"options.get","params":{}}"#).await.unwrap();
                    cw.write_all(b"\n").await.unwrap();
                    cw.flush().await.unwrap();

                    line.clear();
                    tokio::time::timeout(std::time::Duration::from_secs(2), cr.read_line(&mut line))
                        .await
                        .expect("options.get blocked while session.resume index work was held")
                        .unwrap();
                    let opt_resp: J = serde_json::from_str(&line).unwrap();
                    assert_eq!(opt_resp["id"], 3, "{opt_resp}");
                    assert!(opt_resp["result"].is_object(), "{opt_resp}");

                    // Release session.resume and verify it actually indexed and resolved the
                    // isolated session (skipping any session/switch-complete event notifications).
                    release_tx.send(()).unwrap();
                    let res_resp: J = loop {
                        line.clear();
                        tokio::time::timeout(std::time::Duration::from_secs(2), cr.read_line(&mut line))
                            .await
                            .expect("session.resume did not finish after release")
                            .unwrap();
                        let v: J = serde_json::from_str(&line).unwrap();
                        if v.get("id").is_some() {
                            break v;
                        }
                    };
                    assert_eq!(res_resp["id"], 2, "{res_resp}");
                    assert_eq!(res_resp["result"]["id"], iso_id, "{res_resp}");
                });
            });

            // Poll until the client OS thread finishes so the LocalSet drives the server.
            while !client_thread.is_finished() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            client_thread.join().unwrap();
            assert!(isolated_sessions.join(mare_store::index::DB_NAME).is_file());
            let _ = shutdown_tx.send(());
            server_task.await.unwrap();
            host.shutdown().await;
        });

        *TEST_INDEX_HOOK.lock().unwrap() = None;
        *TEST_SESSIONS_ROOT.lock().unwrap() = None;
    }

    /// b1-1520 ADMIT #1: a cancel that reaches the `prompt` handler after it registered its
    /// `agent/commit` listener but before the prompt task was first polled aborts the unpolled
    /// task; the listener must go with it instead of staying until the connection closes.
    /// Reference tests: Codex core/tests/suite/wake_reservation.rs:147 (an interrupt during turn
    /// construction starts no turn); dsh packages/workflow/workflow-ptc/tests/workflow-ptc.spec.ts:632
    /// and :651 (cancel right after start cancels before the body runs; the abort callback is
    /// removed on settlement or teardown).
    #[test]
    fn rpc_prompt_cancelled_before_its_task_runs_releases_the_commit_listener() {
        if std::env::var_os("MARE_ISOLATED_TEST").is_none() {
            let home = tempfile::tempdir().unwrap();
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "rpc::dispatch::tests::rpc_prompt_cancelled_before_its_task_runs_releases_the_commit_listener",
                ])
                .env("MARE_HOME", home.path())
                .env("MARE_ISOLATED_TEST", "1")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "isolated child test failed:\nstdout:\n{}\nstderr:\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            );
            return;
        }

        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let mare_home = std::path::PathBuf::from(std::env::var_os("MARE_HOME").expect("MARE_HOME must be set"));
        let ws = mare_home.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        // the cancel lands exactly between spawn and first poll
        *TEST_PROMPT_SPAWNED_HOOK.lock().unwrap() = Some(Box::new(|cancel| cancel.cancel()));

        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let local = tokio::task::LocalSet::new();
        local.block_on(&rt, async move {
            let host = Host::new(mare_host::HostOptions {
                cwd: ws.clone(),
                mode: mare_plugin::Mode::Print,
                config: json!({"model": "faux/echo", "plugins": {"permissions": {"enabled": false}}}),
                load_init: false,
                project_trusted: false,
                args: json!({}),
                no_user_plugins: true,
            })
            .await
            .unwrap();
            let before = host.kernel.local_listener_count("agent/commit");

            let (client, server) = tokio::io::duplex(65536);
            let (sr, sw) = tokio::io::split(server);
            let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
            let server_task =
                tokio::task::spawn_local(super::super::serve::serve(host.clone(), sr, sw, true, async move {
                    let _ = shutdown_rx.await;
                }));
            let (cr, mut cw) = tokio::io::split(client);
            let mut cr = tokio::io::BufReader::new(cr);
            let mut call = async |id: u64, line: &[u8]| -> J {
                cw.write_all(line).await.unwrap();
                cw.write_all(b"\n").await.unwrap();
                cw.flush().await.unwrap();
                loop {
                    let mut buf = String::new();
                    tokio::time::timeout(std::time::Duration::from_secs(10), cr.read_line(&mut buf))
                        .await
                        .expect("rpc response timeout")
                        .unwrap();
                    let v: J = serde_json::from_str(&buf).unwrap();
                    if v["id"] == id {
                        break v;
                    }
                }
            };
            call(1, br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"capabilities":{}}}"#).await;
            let resp = call(2, br#"{"jsonrpc":"2.0","id":2,"method":"prompt","params":{"text":"never runs"}}"#).await;
            assert_eq!(resp["error"]["message"], "connection closed", "{resp}");
            assert_eq!(
                host.kernel.local_listener_count("agent/commit"),
                before,
                "the aborted prompt left its agent/commit listener behind"
            );
            assert!(!host.is_busy().await, "the aborted prompt must not have started a turn");
            drop(call);
            let _ = shutdown_tx.send(());
            server_task.await.unwrap();
            host.shutdown().await;
        });
        *TEST_PROMPT_SPAWNED_HOOK.lock().unwrap() = None;
    }

    #[test]
    fn prompt_request_cache_remove_cleans_order_and_bounds_capacity() {
        let mut cache = PromptRequestCache::new(4, 4, 16, PROMPT_REQUESTS_TOTAL_BYTES_MAX);
        let answer = json!({"started": true, "turnId": "t1"});
        for i in 0..100 {
            let rid = format!("r-{i}");
            cache.insert("s1".into(), rid.clone(), fp(&rid), answer.clone());
            cache.remove("s1", &rid);
        }
        assert!(cache.sessions.is_empty(), "empty session must be removed after all entries removed");
        assert!(cache.session_order.is_empty(), "session_order must be cleaned when session becomes empty");
        assert_eq!(cache.total_entries, 0);
        assert_eq!(cache.total_bytes, 0);

        // Removing and re-inserting the same rid must not leave a stale order entry that evicts it early.
        cache.insert("s1".into(), "reused".into(), fp("reused"), answer.clone());
        cache.remove("s1", "reused");
        cache.insert("s1".into(), "a".into(), fp("a"), answer.clone());
        cache.insert("s1".into(), "b".into(), fp("b"), answer.clone());
        cache.insert("s1".into(), "c".into(), fp("c"), answer.clone());
        cache.insert("s1".into(), "reused".into(), fp("reused"), answer.clone());
        assert!(cache.get("s1", "reused").is_some(), "reused rid must not be prematurely evicted");
    }
}

/// `commands:local_only(text)`: commands is a mare.Service (CK-3), so it is called on the
/// service itself, without the legacy proxy's explicit caller.
async fn commands_local_only(host: &Host, text: &str) -> Result<J> {
    let svc = host.service_table("commands").ok_or_else(|| anyhow::anyhow!("service `commands` is not available"))?;
    let f: mlua::Function = svc.get("local_only")?;
    Ok(J::Bool(f.call_async::<Option<bool>>((svc, text.to_string())).await?.unwrap_or(false)))
}
