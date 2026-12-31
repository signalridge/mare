-- provider-openai.media: Responses inline image and audio encoding and wire media metadata.
local M = {}

local normalize_mime = require("mare_lib.media").normalize_mime

M.WIRE_MEDIA = { audio = true }

M.ESTIMATE_HINTS = {
	image_types = { "input_image" },
	capped_fields = { encrypted_content = 0 },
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
	if type(b.data) ~= "string" or b.data == "" then
		local label = b.path or b.name or "audio"
		return { type = "input_text", text = ("[audio %s omitted: missing inline data]"):format(label) }
	end
	local mt = normalize_mime(b.mime) or "audio/wav"
	return {
		type = "input_audio",
		audio_url = ("data:%s;base64,%s"):format(mt, b.data),
	}
end

return M
