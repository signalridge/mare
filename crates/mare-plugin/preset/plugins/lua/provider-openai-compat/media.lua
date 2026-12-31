-- provider-openai-compat.media: Chat Completions inline image and audio encoding.
local M = {}

local normalize_mime = require("mare_lib.media").normalize_mime

-- OpenAI Chat Completions `input_audio` accepts only wav and mp3 (vercel/ai).
local CHAT_AUDIO_FORMATS = {
	["audio/wav"] = "wav",
	["audio/mpeg"] = "mp3",
	["audio/mp3"] = "mp3",
}

function M.encode_image(b)
	return {
		type = "image_url",
		image_url = { url = ("data:%s;base64,%s"):format(b.mime or "image/png", b.data) },
	}
end

--- Encode an audio block as Chat Completions `input_audio` when `allow_audio` is true and the
--- MIME type is wav/mp3. Returns `(part, is_media)` so callers know whether a structured media
--- block or a text placeholder was emitted.
function M.encode_audio(b, allow_audio)
	local label = b.path or b.name or "audio"
	local mt = normalize_mime(b.mime)
	if allow_audio ~= true then
		local meta = mt and (" (" .. mt .. ")") or ""
		return {
			type = "text",
			text = ("[audio %s%s omitted: provider does not declare media.audio]"):format(label, meta),
		},
			false
	end
	if type(b.data) ~= "string" or b.data == "" then
		return { type = "text", text = ("[audio %s omitted: missing inline data]"):format(label) }, false
	end
	local format = mt and CHAT_AUDIO_FORMATS[mt] or nil
	if not format then
		local meta = mt and (" (" .. mt .. ")") or ""
		return {
			type = "text",
			text = ("[audio %s%s omitted: openai-chat supports only wav and mp3 audio]"):format(label, meta),
		},
			false
	end
	return {
		type = "input_audio",
		input_audio = { data = b.data, format = format },
	}, true
end

--- Encode a user message's content blocks; returns `(parts, has_media)`.
function M.encode_user_content(content, allow_audio)
	local parts, has_media = {}, false
	for _, b in ipairs(content) do
		if b.type == "text" then
			parts[#parts + 1] = { type = "text", text = b.text }
		elseif b.type == "mention" then
			local label = b.name and ("@" .. b.path .. " (" .. b.name .. ")") or ("@" .. b.path)
			parts[#parts + 1] = { type = "text", text = label }
		elseif b.type == "image" then
			has_media = true
			parts[#parts + 1] = M.encode_image(b)
		elseif b.type == "audio" then
			local encoded, is_media = M.encode_audio(b, allow_audio)
			if is_media then
				has_media = true
			end
			parts[#parts + 1] = encoded
		end
	end
	return parts, has_media
end

return M
