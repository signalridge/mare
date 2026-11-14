//! Unified media content types, video attachment shapes, capability negotiation, and
//! realtime audio RPC contracts (`realtime.start`, `realtime.append`, `realtime.stop`).

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// File extensions treated as video attachments when `kind` / `mime` are omitted.
pub const VIDEO_EXTENSIONS: &[&str] = &["mp4", "mov", "webm", "mkv", "avi", "m4v", "mpeg", "mpg"];

/// File extensions treated as audio attachments when `kind` / `mime` are omitted.
pub const AUDIO_EXTENSIONS: &[&str] = &["wav", "mp3", "ogg", "opus", "flac", "m4a", "aac", "pcm"];

/// Explicit attachment kind (`file`, `image`, or `video`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    File,
    Image,
    Video,
}

/// A file (text is inlined into the prompt), an image (path, URL, or base64 data), or a video
/// attachment (path, URL, or base64 data; requires a video-capable backend/model).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Attachment {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<AttachmentKind>,
    #[serde(default)]
    pub path: Option<String>,
    /// base64 media data (with `mime`)
    #[serde(default)]
    pub data: Option<String>,
    #[serde(default)]
    pub mime: Option<String>,
    /// media URL or `data:` URI
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// optional display name
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

fn has_extension(path: &str, exts: &[&str]) -> bool {
    std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| exts.contains(&e.to_ascii_lowercase().as_str()))
}

impl Attachment {
    /// Whether this attachment represents a video input (by explicit `kind`, `video/*` MIME type,
    /// `data:video/...` URI, or video file extension).
    pub fn is_video(&self) -> bool {
        if self.kind == Some(AttachmentKind::Video) {
            return true;
        }
        if self.mime.as_deref().is_some_and(|m| m.to_ascii_lowercase().starts_with("video/")) {
            return true;
        }
        if self.url.as_deref().is_some_and(|u| u.to_ascii_lowercase().starts_with("data:video/")) {
            return true;
        }
        if self.kind.is_none()
            && let Some(path) = self.path.as_deref()
            && has_extension(path, VIDEO_EXTENSIONS)
        {
            return true;
        }
        false
    }

    /// Whether this attachment represents an audio input (by `audio/*` MIME type, `data:audio/...`
    /// URI, or audio file extension when `kind` is omitted).
    pub fn is_audio(&self) -> bool {
        if self.mime.as_deref().is_some_and(|m| m.to_ascii_lowercase().starts_with("audio/")) {
            return true;
        }
        if self.url.as_deref().is_some_and(|u| u.to_ascii_lowercase().starts_with("data:audio/")) {
            return true;
        }
        if self.kind.is_none()
            && let Some(path) = self.path.as_deref()
            && has_extension(path, AUDIO_EXTENSIONS)
        {
            return true;
        }
        false
    }
}

/// Unified multimodal prompt/message content part alongside file and image attachments.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentPart {
    Text {
        text: String,
    },
    Image {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    Video {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        data: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    Audio {
        audio: AudioChunk,
    },
    File {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
}

/// Base64-encoded audio frame for realtime input/output.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct AudioChunk {
    /// base64-encoded audio data
    pub data: String,
    /// sample rate in Hz (e.g. 24000)
    pub sample_rate: u32,
    /// number of audio channels (e.g. 1 for mono)
    pub num_channels: u16,
    /// optional audio format/MIME (e.g. `"audio/pcm"`, `"pcm16"`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// optional number of samples per channel in this chunk
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub samples_per_channel: Option<u32>,
    /// optional backend item identifier
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
}

/// Output modality requested for a realtime audio session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RealtimeOutputModality {
    Text,
    #[default]
    Audio,
}

/// Transport used by a realtime audio session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum RealtimeTransport {
    Websocket,
    Webrtc { sdp: String },
}

/// Voice metadata advertised by a realtime audio backend.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RealtimeVoice {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Detailed media and realtime audio capabilities reported by `initialize`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct MediaCapabilities {
    /// whether the active backend/model accepts video input
    #[serde(default)]
    pub video: bool,
    /// whether a realtime audio backend is available
    #[serde(default)]
    pub realtime_audio: bool,
    /// voices supported by the active realtime audio backend (empty when unsupported)
    #[serde(default)]
    pub voices: Vec<RealtimeVoice>,
}

/// `realtime.start` params: start a realtime audio session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RealtimeStartParams {
    /// optional model override (`provider/id`) for the realtime session
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub output_modality: RealtimeOutputModality,
    /// optional voice identifier
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<String>,
    /// optional transport configuration (WebSocket or WebRTC SDP offer)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<RealtimeTransport>,
    /// optional session instructions
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

/// `realtime.start` result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RealtimeStartResult {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdp: Option<String>,
}

/// `realtime.append` params: append input audio (or text) to an active realtime session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RealtimeAppendParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<AudioChunk>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// `realtime.append` result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RealtimeAppendResult {
    pub ok: bool,
}

/// `realtime.stop` params: stop an active realtime audio session.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RealtimeStopParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// `realtime.stop` result.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RealtimeStopResult {
    pub ok: bool,
}

type Extra = BTreeMap<String, Value>;

/// `realtime/started` event payload.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RealtimeStarted {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_modality: Option<RealtimeOutputModality>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// `realtime/audio-delta` event and `realtime.audio_delta` notification payload.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RealtimeAudioDelta {
    pub session_id: String,
    pub audio: AudioChunk,
    #[serde(flatten)]
    pub extra: Extra,
}

/// `realtime/transcript-delta` event payload.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RealtimeTranscriptDelta {
    pub session_id: String,
    pub role: String,
    pub delta: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

/// `realtime/error` event payload.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RealtimeError {
    pub session_id: String,
    pub message: String,
    #[serde(flatten)]
    pub extra: Extra,
}

/// `realtime/closed` event payload.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct RealtimeClosed {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(flatten)]
    pub extra: Extra,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn video_attachment_detection_covers_kind_mime_data_uri_and_extensions() {
        assert!(Attachment { kind: Some(AttachmentKind::Video), ..Default::default() }.is_video());
        assert!(Attachment { mime: Some("video/mp4".into()), ..Default::default() }.is_video());
        assert!(Attachment { url: Some("data:video/webm;base64,AAAA".into()), ..Default::default() }.is_video());
        assert!(Attachment { path: Some("clip.MP4".into()), ..Default::default() }.is_video());
        assert!(Attachment { path: Some("demo.webm".into()), ..Default::default() }.is_video());

        assert!(
            !Attachment { mime: Some("image/png".into()), data: Some("AA==".into()), ..Default::default() }.is_video()
        );
        assert!(!Attachment { path: Some("notes.txt".into()), ..Default::default() }.is_video());
        assert!(
            !Attachment { kind: Some(AttachmentKind::File), path: Some("clip.mp4".into()), ..Default::default() }
                .is_video()
        );
    }

    #[test]
    fn content_part_and_realtime_contracts_roundtrip() {
        let video: ContentPart = serde_json::from_value(json!({
            "type": "video",
            "url": "https://example.com/clip.mp4",
            "mime": "video/mp4",
            "name": "clip.mp4"
        }))
        .unwrap();
        assert!(matches!(video, ContentPart::Video { .. }));

        let start: RealtimeStartParams = serde_json::from_value(json!({
            "model": "openai/gpt-realtime",
            "outputModality": "audio",
            "voice": "alloy",
            "transport": { "type": "websocket" }
        }))
        .unwrap();
        assert_eq!(start.output_modality, RealtimeOutputModality::Audio);

        let append: RealtimeAppendParams = serde_json::from_value(json!({
            "sessionId": "rt-1",
            "audio": { "data": "AAAA", "sampleRate": 24000, "numChannels": 1 }
        }))
        .unwrap();
        assert_eq!(append.audio.as_ref().unwrap().sample_rate, 24000);

        let delta: RealtimeAudioDelta = serde_json::from_value(json!({
            "sessionId": "rt-1",
            "audio": { "data": "BBBB", "sampleRate": 24000, "numChannels": 1 }
        }))
        .unwrap();
        assert_eq!(delta.session_id, "rt-1");
        assert_eq!(delta.audio.data, "BBBB");
    }
}
