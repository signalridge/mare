-- provider-openai.media: Responses inline image and audio encoding.
local M = {}

local canonical_mime = require("mare_lib.media").canonical_mime

-- Matches Codex utils/audio/src/lib.rs canonical_audio_mime allowlist.
local RESPONSES_AUDIO_MIMES = {
	["audio/wav"] = true,
	["audio/mpeg"] = true,
	["audio/mp4"] = true,
	["audio/webm"] = true,
	["audio/ogg"] = true,
}

function M.encode_image(b)
	return {
		type = "input_image",
		image_url = ("data:%s;base64,%s"):format(b.mime or "image/png", b.data),
		detail = b.detail or "auto",
	}
end

--- Encode an audio block as a Responses `input_audio` data URL (Codex shape).
function M.encode_audio(b)
	local label = b.path or b.name or "audio"
	if type(b.data) ~= "string" or b.data == "" then
		return { type = "input_text", text = ("[audio %s omitted: missing inline data]"):format(label) }
	end
	local mt = canonical_mime(b.mime)
	if not mt then
		return { type = "input_text", text = ("[audio %s omitted: missing MIME type]"):format(label) }
	end
	if not RESPONSES_AUDIO_MIMES[mt] then
		return {
			type = "input_text",
			text = ("[audio %s (%s) omitted: Responses audio supports wav, mp3, m4a, webm, or ogg]"):format(label, mt),
		}
	end
	return {
		type = "input_audio",
		audio_url = ("data:%s;base64,%s"):format(mt, b.data),
	}
end

return M
