---@meta _
-- LuaLS definitions: unified media attachments/content parts, capability negotiation,
-- and realtime audio RPC contracts (entry: types/mare.lua).

---@alias mare.AttachmentKind "file"|"image"|"video"

---@class mare.Attachment
---@field kind? mare.AttachmentKind
---@field path? string
---@field data? string base64 media payload (with `mime`)
---@field mime? string
---@field url? string media URL or `data:` URI
---@field name? string

---@class mare.AudioChunk
---@field data string base64-encoded audio samples
---@field sampleRate integer sample rate in Hz (e.g. 24000)
---@field numChannels integer channel count (e.g. 1)
---@field format? string optional audio encoding/MIME (e.g. "audio/pcm", "pcm16")
---@field samplesPerChannel? integer
---@field itemId? string

---@class mare.ContentPart
---@field type "text"|"image"|"video"|"audio"|"file"
---@field text? string
---@field data? string
---@field mime? string
---@field url? string
---@field path? string
---@field name? string
---@field audio? mare.AudioChunk

---@class mare.RealtimeVoice
---@field id string
---@field name? string

---@class mare.MediaCapabilities
---@field video boolean whether the active backend/model accepts video input
---@field realtimeAudio boolean whether a realtime audio backend is available
---@field voices mare.RealtimeVoice[]

---@class mare.RealtimeStartParams
---@field model? string
---@field outputModality? "text"|"audio"
---@field voice? string
---@field transport? {type: "websocket"}|{type: "webrtc", sdp: string}
---@field instructions? string

---@class mare.RealtimeStartResult
---@field sessionId string
---@field sdp? string

---@class mare.RealtimeAppendParams
---@field sessionId? string
---@field audio? mare.AudioChunk
---@field text? string

---@class mare.RealtimeStopParams
---@field sessionId? string
---@field reason? string

---@class mare.RealtimeStarted
---@field sessionId string
---@field voice? string
---@field outputModality? "text"|"audio"

---@class mare.RealtimeAudioDelta
---@field sessionId string
---@field audio mare.AudioChunk

---@class mare.RealtimeTranscriptDelta
---@field sessionId string
---@field role string
---@field delta string
---@field itemId? string

---@class mare.RealtimeError
---@field sessionId string
---@field message string

---@class mare.RealtimeClosed
---@field sessionId string
---@field reason? string
