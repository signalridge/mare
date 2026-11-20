//! Media/attachment policy checks and ordered prompt/queue input assembly.

use super::dispatch::{link_cancel, rpc_err};
use super::*;

pub(super) const MAX_ATTACHMENT_BYTES: u64 = 32 * 1024 * 1024;

pub(super) fn unsupported(capability: &str, message: impl Into<String>) -> proto::RpcError {
    proto::RpcError::coded("unsupported", message).with_data(json!({ "capability": capability }))
}

fn reject_media(kind: proto::MediaKind, entry: &str) -> proto::RpcError {
    match kind {
        proto::MediaKind::Video => unsupported(
            "video",
            format!("video {entry} is unsupported: no video-capable backend or model is available"),
        ),
        proto::MediaKind::Audio => unsupported(
            "audio",
            format!("audio {entry} in prompt is unsupported: no audio-capable backend or model is available"),
        ),
    }
}

fn effective_verdict_policy(
    host: &Host,
    verdict: &mlua::Table,
) -> Result<Option<mare_binding::ossandbox::Policy>, proto::RpcError> {
    let lua = host.lua();
    let grant_val: Value = verdict.get("sandbox_grant").unwrap_or(Value::Nil);
    let mut policy = if !grant_val.is_nil() {
        mare_binding::ossandbox::Policy::from_lua(lua, &grant_val, &host.cwd).map_err(|e| {
            rpc_err(
                proto::ErrorCode::InvalidArguments,
                format!("image path attachment denied: invalid sandbox_grant: {e}"),
            )
        })?
    } else {
        mare_binding::ossandbox::current(lua)
    };
    if let Ok(Some(sandboxes)) = verdict.get::<Option<mlua::Table>>("sandboxes") {
        for pair in sandboxes.sequence_values::<Value>() {
            let v = pair.map_err(|e| {
                rpc_err(
                    proto::ErrorCode::InvalidArguments,
                    format!("image path attachment denied: invalid sandbox: {e}"),
                )
            })?;
            if v.is_nil() {
                continue;
            }
            let constraint = mare_binding::ossandbox::Policy::from_lua(lua, &v, &host.cwd).map_err(|e| {
                rpc_err(
                    proto::ErrorCode::InvalidArguments,
                    format!("image path attachment denied: invalid sandbox: {e}"),
                )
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
            proto::ErrorCode::InvalidArguments,
            "image path attachment denied: permissions policy cannot adjudicate read access",
        ));
    };
    // a voter of tool/before adjudicates the read: a plain observer of it does not (a-rnh4 #3)
    if host.kernel.voter_count("tool/before") == 0 {
        return Err(rpc_err(
            proto::ErrorCode::InvalidArguments,
            "image path attachment denied: permissions policy cannot adjudicate read access",
        ));
    }
    let lua = host.lua();
    let lua_err = |e: mlua::Error| rpc_err(proto::ErrorCode::Internal, e.to_string());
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
        .map_err(|e| rpc_err(proto::ErrorCode::InvalidArguments, format!("image path attachment denied: {e}")))?;
    let decision: Option<String> = verdict.get("decision").ok();
    if decision.as_deref() != Some("allow") {
        let reason: Option<String> = verdict.get("reason").ok();
        return Err(rpc_err(
            proto::ErrorCode::InvalidArguments,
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
            proto::ErrorCode::InvalidArguments,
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

async fn read_policy_image(
    conn: &Conn,
    host: &Host,
    raw_path: &str,
) -> Result<mare_binding::image::Encoded, proto::RpcError> {
    if !conn.is_owner() {
        return Err(rpc_err(
            proto::ErrorCode::InvalidArguments,
            "peer connections cannot attach image paths; pass inline base64 `data` instead",
        ));
    }
    let unresolved = mare_binding::fs::resolve_path(&host.cwd, raw_path);
    let path = mare_binding::fs::normalize_lexical(&unresolved);
    let policy = check_permissions_read(host, &path).await?;
    mare_binding::fs::check_policy(policy.as_ref(), "read", &path, &host.cwd)
        .map_err(|m| proto::RpcError::coded("invalid_arguments", m))?;

    let cwd = host.cwd.clone();
    let path_for_open = unresolved.clone();
    let file = tokio::task::spawn_blocking(move || mare_binding::fs::open_no_follow(&path_for_open, Some(&cwd)))
        .await
        .map_err(|e| rpc_err(proto::ErrorCode::Internal, e.to_string()))?
        .map_err(|e| rpc_err(proto::ErrorCode::InvalidArguments, format!("cannot open image `{raw_path}`: {e}")))?;

    let opened = mare_binding::fs::opened_path(&file).map_err(|e| {
        rpc_err(proto::ErrorCode::InvalidArguments, format!("cannot verify opened image path `{raw_path}`: {e}"))
    })?;
    if !same_opened_path(&opened, &path) {
        return Err(rpc_err(
            proto::ErrorCode::InvalidArguments,
            format!("image path `{raw_path}` resolved to unexpected target `{}`", opened.display()),
        ));
    }
    mare_binding::fs::check_policy(policy.as_ref(), "read", &opened, &host.cwd)
        .map_err(|m| proto::RpcError::coded("invalid_arguments", m))?;
    let reopened = mare_binding::fs::opened_path(&file).map_err(|e| {
        rpc_err(proto::ErrorCode::InvalidArguments, format!("cannot re-verify opened image path `{raw_path}`: {e}"))
    })?;
    if !same_opened_path(&reopened, &opened) {
        return Err(rpc_err(
            proto::ErrorCode::InvalidArguments,
            format!("image path `{raw_path}` changed during policy check"),
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let handle_meta = file.metadata().map_err(|e| {
            rpc_err(proto::ErrorCode::InvalidArguments, format!("cannot stat opened image `{raw_path}`: {e}"))
        })?;
        let path_meta = std::fs::symlink_metadata(&opened).map_err(|e| {
            rpc_err(proto::ErrorCode::InvalidArguments, format!("image path `{raw_path}` changed on disk: {e}"))
        })?;
        if handle_meta.dev() != path_meta.dev() || handle_meta.ino() != path_meta.ino() {
            return Err(rpc_err(
                proto::ErrorCode::InvalidArguments,
                format!("image path `{raw_path}` identity changed during policy check"),
            ));
        }
    }

    let shown = raw_path.to_string();
    let bytes = tokio::task::spawn_blocking(move || {
        mare_binding::fs::read_file_capped(file, Some(MAX_ATTACHMENT_BYTES), &shown)
    })
    .await
    .map_err(|e| rpc_err(proto::ErrorCode::Internal, e.to_string()))?
    .map_err(|e| rpc_err(proto::ErrorCode::InvalidArguments, e.to_string()))?;
    mare_binding::image::load_bytes(&bytes, 2000).map_err(|e| rpc_err(proto::ErrorCode::Internal, e.to_string()))
}

fn image_block_from_url(url: &str) -> Result<J, proto::RpcError> {
    if let Some(rest) = url.strip_prefix("data:")
        && let Some((meta, b64)) = rest.split_once(";base64,")
        && meta.to_ascii_lowercase().starts_with("image/")
    {
        return Ok(json!({ "type": "image", "data": b64, "mime": meta }));
    }
    Err(rpc_err(
        proto::ErrorCode::InvalidArguments,
        "attachment `url` only supports `data:image/...` URIs; use `path` or base64 `data`",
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
pub(super) async fn build_ordered_input(
    conn: &Conn,
    host: &Host,
    text: &str,
    list: &[proto::Attachment],
    content: &[proto::ContentPart],
) -> Result<(Vec<J>, Vec<J>), proto::RpcError> {
    let mut blocks = vec![];
    let mut images = vec![];
    if !text.is_empty() {
        blocks.push(json!({ "type": "text", "text": text }));
    }
    for a in list {
        if let Some(kind) = a.media_kind() {
            return Err(reject_media(kind, "attachment"));
        }
        if let Some(data) = &a.data {
            if a.kind == Some(proto::AttachmentKind::File) {
                return Err(rpc_err(proto::ErrorCode::InvalidArguments, "file attachment requires `path`"));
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
            return Err(rpc_err(proto::ErrorCode::InvalidArguments, "attachment requires `path`, `data`, or `url`"));
        };
        if a.kind != Some(proto::AttachmentKind::File) && mare_binding::image::is_image_path(std::path::Path::new(p)) {
            let img = read_policy_image(conn, host, p).await?;
            let block = json!({ "type": "image", "data": img.data, "mime": img.mime });
            images.push(block.clone());
            blocks.push(block);
        } else {
            blocks.push(mention_block(p, a.name.as_deref(), a.mime.as_deref()));
        }
    }
    for part in content {
        if let Some(kind) = part.media_kind() {
            return Err(reject_media(kind, "content part"));
        }
        match part {
            proto::ContentPart::Text { text: t } => {
                if !t.is_empty() {
                    blocks.push(json!({ "type": "text", "text": t }));
                }
            }
            proto::ContentPart::Video { .. } | proto::ContentPart::Audio { .. } => {
                unreachable!("audio/video content parts are handled by media_kind()")
            }
            proto::ContentPart::Image { data, mime, url, path } => {
                let block = if let Some(d) = data {
                    json!({
                        "type": "image",
                        "data": d,
                        "mime": mime.clone().unwrap_or_else(|| "image/png".into()),
                    })
                } else if let Some(p) = path {
                    let img = read_policy_image(conn, host, p).await?;
                    json!({ "type": "image", "data": img.data, "mime": img.mime })
                } else if let Some(u) = url {
                    image_block_from_url(u)?
                } else {
                    return Err(rpc_err(
                        proto::ErrorCode::InvalidArguments,
                        "image content part requires `data`, `path`, or `url`",
                    ));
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

pub(super) async fn build_input_opts(
    conn: &Conn,
    host: &Host,
    text: &str,
    attachments: &[proto::Attachment],
    content: &[proto::ContentPart],
) -> Result<J, proto::RpcError> {
    let (blocks, images) = build_ordered_input(conn, host, text, attachments, content).await?;
    let mut opts = json!({
        "images": images,
        "source": if conn.is_owner() { "rpc" } else { "peer" },
    });
    if !blocks.is_empty() {
        opts["content"] = json!(blocks);
    }
    Ok(opts)
}

pub(super) async fn dispatch_queue_input(
    conn: &Conn,
    p: &Option<J>,
    steer: bool,
) -> Result<J, proto::RpcError> {
    let invalid = |msg: String| rpc_err(proto::ErrorCode::InvalidArguments, msg);
    let qp: proto::QueueInputParams = params_req(p).map_err(invalid)?;
    let (rt, _) = resolve_session_target(conn, qp.session_id.as_deref(), None).await?;
    let host = &rt.host;
    let cancel = super::request_cancel();
    let session_cancel = host.session_cancel_token();
    let (op_cancel, _cancel_guard) = link_cancel(&cancel, &session_cancel);
    if op_cancel.is_cancelled() {
        return Err(rpc_err(proto::ErrorCode::Cancelled, "cancelled"));
    }
    let opts = build_input_opts(conn, host, &qp.text, &qp.attachments, &qp.content).await?;
    let res = if steer {
        host.steer_with_cancel(&qp.text, opts, op_cancel.clone()).await
    } else {
        host.follow_up_with_cancel(&qp.text, opts, op_cancel.clone()).await
    };
    match res {
        Ok(()) => Ok(ok()),
        Err(_) if op_cancel.is_cancelled() => Err(rpc_err(proto::ErrorCode::Cancelled, "cancelled")),
        Err(e) => Err(super::failure(e)),
    }
}
