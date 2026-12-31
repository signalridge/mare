//! ACP prompt content extraction, inline media validation, and model capability refusal.

use std::collections::BTreeSet;

use agent_client_protocol::v1::schema::{ContentBlock, EmbeddedResourceResource};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use mare_protocol::MediaKind;
use serde_json::{Map, Value as J, json};

use mare_host::Host;

use super::AcpErr;
use super::helpers::image_refusal;
use crate::rpc::call_service;

/// Maximum raw byte size for inline audio/video clips (matches session spill limit).
pub(crate) const MAX_MEDIA_BYTES: usize = 8 * 1024 * 1024;
const MAX_MEDIA_BASE64_BYTES: usize = MAX_MEDIA_BYTES.div_ceil(3) * 4;

/// Extracted ACP prompt payload preserving ordered content blocks.
#[cfg_attr(test, derive(Debug))]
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

fn push_image_block(images: &mut Vec<J>, content: &mut Vec<J>, data: String, mime: String) {
    let image = json!({ "type": "image", "data": data, "mime": mime });
    images.push(image.clone());
    content.push(image);
}

fn normalize_mime(mime_type: Option<&str>) -> Option<String> {
    mime_type
        .map(str::trim)
        .filter(|mime| !mime.is_empty())
        .and_then(|mime| mime.split(';').next())
        .map(|media_type| media_type.trim().to_ascii_lowercase())
        .filter(|media_type| !media_type.is_empty())
}

fn is_declared_image_mime(mime_type: Option<&str>) -> bool {
    normalize_mime(mime_type).is_some_and(|m| m.starts_with("image/"))
}

fn declared_media_kind(mime_type: Option<&str>) -> Option<(MediaKind, String)> {
    let mime = normalize_mime(mime_type)?;
    if mime.starts_with("audio/") {
        Some((MediaKind::Audio, mime))
    } else if mime.starts_with("video/") {
        Some((MediaKind::Video, mime))
    } else {
        None
    }
}

fn ext_for_mime(mime: &str) -> Option<&'static str> {
    match mime {
        "video/mp4" => Some("mp4"),
        "video/quicktime" => Some("mov"),
        "video/webm" => Some("webm"),
        "video/x-matroska" => Some("mkv"),
        "video/x-msvideo" => Some("avi"),
        "video/mpeg" => Some("mpeg"),
        "audio/wav" | "audio/x-wav" | "audio/wave" => Some("wav"),
        "audio/mpeg" | "audio/mp3" => Some("mp3"),
        "audio/ogg" => Some("ogg"),
        "audio/opus" => Some("opus"),
        "audio/flac" | "audio/x-flac" => Some("flac"),
        "audio/mp4" | "audio/x-m4a" => Some("m4a"),
        "audio/aac" => Some("aac"),
        "audio/pcm" => Some("pcm"),
        _ => None,
    }
}

/// Catch obvious container mismatches or non-media binary signatures masquerading as audio/video.
pub(crate) fn header_mismatch(bytes: &[u8], mime: &str) -> Option<&'static str> {
    const NON_MEDIA_MAGIC: &[(&[u8], &str)] = &[
        (b"\x89PNG", "PNG image"),
        (b"\xff\xd8\xff", "JPEG image"),
        (b"GIF8", "GIF image"),
        (b"%PDF", "PDF document"),
        (b"PK\x03\x04", "zip archive"),
        (b"\x1f\x8b", "gzip archive"),
        (b"\x7fELF", "ELF executable"),
        (b"\xcf\xfa\xed\xfe", "Mach-O executable"),
        (b"\xca\xfe\xba\xbe", "Mach-O universal binary"),
        (b"MZ", "Windows executable"),
        (b"\0asm", "WebAssembly module"),
        (b"SQLite format 3\0", "SQLite database"),
        (b"(\xb5/\xfd", "zstd archive"),
    ];
    for (sig, label) in NON_MEDIA_MAGIC {
        if bytes.starts_with(sig) {
            return Some(label);
        }
    }
    if bytes.len() < 12 {
        return None;
    }
    let ext = ext_for_mime(mime);
    let head4 = &bytes[0..4];
    let mid4 = &bytes[4..8];
    let tail4 = &bytes[8..12];
    if mid4 == b"ftyp" && !matches!(ext, Some("mp4" | "mov" | "m4v" | "m4a")) {
        return Some("MP4/MOV media");
    }
    if head4 == b"RIFF" && tail4 == b"WAVE" && ext != Some("wav") {
        return Some("audio/wav");
    }
    if head4 == b"RIFF" && tail4 == b"AVI " && ext != Some("avi") {
        return Some("video/x-msvideo");
    }
    if head4 == b"\x1a\x45\xdf\xa3" && !matches!(ext, Some("webm" | "mkv")) {
        return Some("WebM/Matroska media");
    }
    if head4 == b"fLaC" && ext != Some("flac") {
        return Some("audio/flac");
    }
    if head4 == b"OggS" && !matches!(ext, Some("ogg" | "opus")) {
        return Some("Ogg media");
    }
    None
}

fn format_size(bytes: usize) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    } else {
        format!("{bytes} B")
    }
}

/// Validate base64 audio/video payload against size, MIME, emptiness, and container signatures.
/// Checks the encoded length before decoding.
pub(crate) fn validate_media_base64(
    kind: MediaKind,
    raw_data: &str,
    raw_mime: &str,
) -> Result<(String, String), String> {
    let cap = kind.capability();
    let mime = normalize_mime(Some(raw_mime))
        .filter(|m| m.starts_with(&format!("{cap}/")))
        .ok_or_else(|| format!("invalid {cap} prompt content: expected {cap}/* mimeType"))?;
    let trimmed = raw_data.trim();
    if trimmed.is_empty() {
        return Err(format!("invalid {cap} prompt content: clip is empty (0 bytes)"));
    }
    if trimmed.len() > MAX_MEDIA_BASE64_BYTES {
        return Err(format!(
            "invalid {cap} prompt content: exceeds the {} inline media limit",
            format_size(MAX_MEDIA_BYTES)
        ));
    }
    let bytes =
        BASE64_STANDARD.decode(trimmed).map_err(|_| format!("invalid {cap} prompt content: invalid base64 data"))?;
    if bytes.is_empty() {
        return Err(format!("invalid {cap} prompt content: clip is empty (0 bytes)"));
    }
    if bytes.len() > MAX_MEDIA_BYTES {
        return Err(format!(
            "invalid {cap} prompt content: {} exceeds the {} inline media limit",
            format_size(bytes.len()),
            format_size(MAX_MEDIA_BYTES)
        ));
    }
    if let Some(mismatch) = header_mismatch(&bytes, &mime) {
        return Err(format!(
            "invalid {cap} prompt content: mimeType `{mime}` does not match bytes (looks like {mismatch})"
        ));
    }
    Ok((trimmed.to_string(), mime))
}

fn push_media_block(content: &mut Vec<J>, kind: MediaKind, data: String, mime: String) {
    content.push(json!({ "type": kind.capability(), "data": data, "mime": mime }));
}

/// Extract ordered text, image, audio, and video blocks from an ACP `session/prompt` request.
pub(super) fn extract_prompt(blocks: &[ContentBlock]) -> Result<ExtractedPrompt, String> {
    if blocks.is_empty() {
        return Err("prompt must not be empty".into());
    }
    let mut texts = Vec::new();
    let mut images = Vec::new();
    let mut content = Vec::new();
    for block in blocks {
        match block {
            ContentBlock::Text(t) => push_text_block(&mut texts, &mut content, t.text.clone()),
            ContentBlock::Resource(r) => match &r.resource {
                EmbeddedResourceResource::TextResourceContents(tr) => {
                    let text =
                        if tr.uri.trim().is_empty() { tr.text.clone() } else { format!("[{}]\n{}", tr.uri, tr.text) };
                    push_text_block(&mut texts, &mut content, text);
                }
                EmbeddedResourceResource::BlobResourceContents(blob) => {
                    if let Some((kind, mime)) = declared_media_kind(blob.mime_type.as_deref()) {
                        let (data, norm_mime) = validate_media_base64(kind, &blob.blob, &mime)?;
                        push_media_block(&mut content, kind, data, norm_mime);
                        continue;
                    }
                    if let Some(declared) = blob.mime_type.as_deref().map(str::trim).filter(|s| !s.is_empty())
                        && !is_declared_image_mime(Some(declared))
                    {
                        return Err("binary embedded resource prompt content is not supported".into());
                    }
                    let validated = mare_binding::image::validate_base64(&blob.blob)
                        .map_err(|_| "binary embedded resource prompt content is not supported".to_string())?;
                    push_image_block(&mut images, &mut content, validated.data, validated.mime.to_string());
                }
                _ => return Err("unsupported embedded resource prompt content".into()),
            },
            ContentBlock::ResourceLink(rl) => {
                let name = serde_json::to_string(&rl.name).unwrap_or_default();
                let uri = serde_json::to_string(&rl.uri).unwrap_or_default();
                push_text_block(&mut texts, &mut content, format!("[resource_link name={name} uri={uri}]"));
            }
            ContentBlock::Image(img) => {
                let validated = mare_binding::image::validate_base64(&img.data)
                    .map_err(|e| format!("invalid image prompt content: {e}"))?;
                push_image_block(&mut images, &mut content, validated.data, validated.mime.to_string());
            }
            ContentBlock::Audio(audio) => {
                let (data, mime) = validate_media_base64(MediaKind::Audio, &audio.data, &audio.mime_type)?;
                push_media_block(&mut content, MediaKind::Audio, data, mime);
            }
            _ => return Err("unsupported ACP prompt content".into()),
        }
    }
    Ok(ExtractedPrompt { text: texts.join("\n\n"), images, content })
}

/// Build the slash-command input table carrying extracted text/media content and images.
pub(super) fn slash_command_input(content: &[J], images: &[J]) -> J {
    let mut input = Map::new();
    input.insert("delivery".into(), J::String("auto".into()));
    if !content.is_empty() {
        input.insert("content".into(), J::Array(content.to_vec()));
    }
    if !images.is_empty() {
        input.insert("images".into(), J::Array(images.to_vec()));
    }
    J::Object(input)
}

pub(super) fn has_prompt_media(images: &[J], content: &[J]) -> bool {
    !images.is_empty() || content.iter().any(|b| matches!(b.get("type").and_then(J::as_str), Some("audio" | "video")))
}

/// Refuse prompts carrying images, audio, or video before anything is queued or saved when the
/// session's current model (or active wire) does not accept them.
pub(super) async fn media_refusal(host: &Host, images: &[J], content: &[J]) -> Result<(), AcpErr> {
    if !images.is_empty() {
        image_refusal(host).await?;
    }
    let kinds: BTreeSet<&str> = content
        .iter()
        .filter_map(|b| b.get("type").and_then(J::as_str))
        .filter(|t| matches!(*t, "audio" | "video"))
        .collect();
    for kind in kinds {
        let res = call_service(host, "llm", "accepts", vec![json!(kind)])
            .await
            .map_err(|e| AcpErr::Internal(format!("llm.accepts failed: {e}")))?;
        let allowed = match &res {
            J::Bool(b) => *b,
            J::Array(arr) => arr.first().and_then(J::as_bool) == Some(true),
            _ => false,
        };
        if !allowed {
            let reason = match res.as_array().and_then(|arr| arr.get(1)).and_then(J::as_str).filter(|s| !s.is_empty()) {
                Some(r) => r.to_owned(),
                None => {
                    let model = call_service(host, "llm", "get_model", vec![])
                        .await
                        .ok()
                        .and_then(|cur| cur.get("ref").and_then(J::as_str).map(str::to_owned))
                        .unwrap_or_default();
                    if model.is_empty() {
                        format!("the current model does not accept {kind} input")
                    } else {
                        format!("the current model `{model}` does not accept {kind} input")
                    }
                }
            };
            return Err(AcpErr::InvalidParams(format!("{kind} input is unsupported: {reason}")));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_client_protocol::v1::schema::{
        AudioContent, BlobResourceContents, EmbeddedResource, EmbeddedResourceResource, ResourceLink, TextContent,
        TextResourceContents,
    };

    const PNG_1X1_B64: &str =
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

    #[test]
    fn extract_prompt_preserves_text_resource_uri_and_accepts_image_blobs() {
        let blocks = vec![
            ContentBlock::Resource(EmbeddedResource::new(EmbeddedResourceResource::TextResourceContents(
                TextResourceContents::new("body", "file:///notes/a.md"),
            ))),
            ContentBlock::Resource(EmbeddedResource::new(EmbeddedResourceResource::BlobResourceContents(
                BlobResourceContents::new(PNG_1X1_B64, "file:///pic.png").mime_type("image/png; charset=binary"),
            ))),
            ContentBlock::ResourceLink(ResourceLink::new("ref", "file:///b.md")),
        ];
        let parsed = extract_prompt(&blocks).expect("prompt");
        assert_eq!(parsed.images.len(), 1);
        assert_eq!(parsed.images[0], json!({ "type": "image", "data": PNG_1X1_B64, "mime": "image/png" }));
        assert!(parsed.text.contains("[file:///notes/a.md]\nbody"), "{}", parsed.text);
        assert_eq!(parsed.content.len(), 3);

        let bad_blob =
            vec![ContentBlock::Resource(EmbeddedResource::new(EmbeddedResourceResource::BlobResourceContents(
                BlobResourceContents::new("AQID", "file:///doc.pdf").mime_type("application/pdf"),
            )))];
        assert!(extract_prompt(&bad_blob).is_err());
    }

    #[test]
    fn repro_317_extract_prompt_accepts_embedded_png_without_mime_type() {
        let blocks = vec![ContentBlock::Resource(EmbeddedResource::new(
            EmbeddedResourceResource::BlobResourceContents(BlobResourceContents::new(PNG_1X1_B64, "file:///pic.png")),
        ))];
        let parsed = extract_prompt(&blocks)
            .expect("embedded PNG blob without explicit mimeType should be accepted via byte sniffing");
        assert_eq!(parsed.images.len(), 1);
        assert_eq!(parsed.images[0]["mime"], "image/png");
    }

    #[test]
    fn extract_prompt_rejects_non_image_or_corrupt_blob_without_mime_type() {
        let mut corrupt_pixels = BASE64_STANDARD.decode(PNG_1X1_B64).unwrap();
        assert!(corrupt_pixels.len() > 45);
        for b in &mut corrupt_pixels[37..45] {
            *b ^= 0xff;
        }
        let corrupt_pixels_b64 = BASE64_STANDARD.encode(&corrupt_pixels);

        for payload in ["SGVsbG8gd29ybGQ=", "iVBORw0KGgo=", "not-valid-base64!!!", corrupt_pixels_b64.as_str()] {
            let blocks = vec![ContentBlock::Resource(EmbeddedResource::new(
                EmbeddedResourceResource::BlobResourceContents(BlobResourceContents::new(payload, "file:///blob.bin")),
            ))];
            assert!(extract_prompt(&blocks).is_err(), "payload {payload:?} without mimeType must be rejected");

            let blocks_declared =
                vec![ContentBlock::Resource(EmbeddedResource::new(EmbeddedResourceResource::BlobResourceContents(
                    BlobResourceContents::new(payload, "file:///blob.png").mime_type("image/png"),
                )))];
            assert!(
                extract_prompt(&blocks_declared).is_err(),
                "payload {payload:?} with explicit image/png mimeType must also be rejected"
            );
        }

        let mut non_image_blob = BlobResourceContents::new(PNG_1X1_B64, "file:///blob.bin");
        non_image_blob.mime_type = Some("application/octet-stream".into());
        let blocks = vec![ContentBlock::Resource(EmbeddedResource::new(
            EmbeddedResourceResource::BlobResourceContents(non_image_blob),
        ))];
        assert!(extract_prompt(&blocks).is_err(), "explicit non-image mimeType must be rejected");
    }

    #[test]
    fn extract_prompt_accepts_valid_audio_and_rejects_bad_audio() {
        let wav_bytes = b"RIFF\x24\x00\x00\x00WAVEfmt ";
        let wav_b64 = BASE64_STANDARD.encode(wav_bytes);
        let parsed = extract_prompt(&[
            ContentBlock::Text(TextContent::new("listen")),
            ContentBlock::Audio(AudioContent::new(&wav_b64, "audio/wav; charset=binary")),
        ])
        .expect("valid audio block");
        assert_eq!(parsed.content.len(), 2);
        assert_eq!(parsed.content[0]["type"], "text");
        assert_eq!(parsed.content[1], json!({ "type": "audio", "data": wav_b64, "mime": "audio/wav" }));

        let bad_b64 = extract_prompt(&[ContentBlock::Audio(AudioContent::new("!!!bad!!!", "audio/wav"))]);
        assert!(bad_b64.is_err());
        let empty = extract_prompt(&[ContentBlock::Audio(AudioContent::new("", "audio/wav"))]);
        assert!(empty.is_err());
        let wrong_mime = extract_prompt(&[ContentBlock::Audio(AudioContent::new(&wav_b64, "video/mp4"))]);
        assert!(wrong_mime.is_err());
        let png_as_audio = extract_prompt(&[ContentBlock::Audio(AudioContent::new(PNG_1X1_B64, "audio/wav"))]);
        assert!(png_as_audio.is_err());
        let wav_as_mp3 = extract_prompt(&[ContentBlock::Audio(AudioContent::new(&wav_b64, "audio/mpeg"))]);
        assert!(wav_as_mp3.is_err());
        let oversized = "A".repeat(MAX_MEDIA_BASE64_BYTES + 4);
        let too_big = extract_prompt(&[ContentBlock::Audio(AudioContent::new(oversized, "audio/wav"))]);
        assert!(too_big.unwrap_err().contains("8.0 MiB"));
    }
}
