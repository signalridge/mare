-- llm.media_errors: modality refusal classification for images, audio, and video;
-- part of the `llm` plugin (plugins/llm.lua), loaded by llm/errors.lua.

local MODEL_TEXT_ONLY_PHRASES = {
	"not a vision model",
	"text-only model",
	"text only model",
	"only supports text",
}

local IMAGE_UNSUPPORTED_PHRASES = {
	"does not support image",
	"doesn't support image",
	"don't support image",
	"not support image",
	"does not support vision",
	"doesn't support vision",
	"not support vision",
	"does not accept image",
	"images are not supported",
	"image is not supported",
	"image inputs are not supported",
	"image input is not supported",
	"image not supported",
	"vision is not supported",
	"vision not supported",
	"image_url is not supported",
	"input_image is not supported",
	"unsupported image input",
}

local MEDIA_CODES = {
	audio_too_large = "audio",
	audio_not_supported = "audio",
	unsupported_audio = "audio",
	unsupported_audio_input = "audio",
	invalid_audio = "audio",
	video_too_large = "video",
	video_not_supported = "video",
	unsupported_video = "video",
	unsupported_video_input = "video",
	invalid_video = "video",
}

local AUDIO_UNSUPPORTED_PHRASES = {
	"the audio input is too long",
	"audio input is too long",
	"audio is too large",
	"audio too large",
	"audio file is too large",
	"does not support audio",
	"doesn't support audio",
	"don't support audio",
	"not support audio",
	"does not accept audio",
	"audio is not supported",
	"audio not supported",
	"audio inputs are not supported",
	"audio input is not supported",
	"unsupported audio",
	"input_audio is not supported",
}

local VIDEO_UNSUPPORTED_PHRASES = {
	"the video input is too long",
	"video input is too long",
	"video is too large",
	"video too large",
	"video file is too large",
	"does not support video",
	"doesn't support video",
	"don't support video",
	"not support video",
	"does not accept video",
	"video is not supported",
	"video not supported",
	"video inputs are not supported",
	"video input is not supported",
	"unsupported video",
}

local function is_non_input_image_error(m)
	return m:find("image%s+generation") ~= nil
		or m:find("image%s+output") ~= nil
		or m:find("image%s+editing") ~= nil
		or m:find("image%s+creation") ~= nil
		or m:find("image%s+synthesis") ~= nil
		or m:find("generating%s+images?") ~= nil
		or m:find("generate%s+images?") ~= nil
		or m:find("image/[%w%+%.%-]+") ~= nil
end

local function is_non_input_media_error(m, kind)
	return m:find(kind .. "%s+generation") ~= nil
		or m:find(kind .. "%s+output") ~= nil
		or m:find(kind .. "%s+editing") ~= nil
		or m:find(kind .. "%s+creation") ~= nil
		or m:find(kind .. "%s+synthesis") ~= nil
		or m:find("generating%s+" .. kind) ~= nil
		or m:find("generate%s+" .. kind) ~= nil
end

local function is_image_unsupported(msg, code)
	local m = string.lower(tostring(msg or ""))
	local c = string.lower(tostring(code or ""))
	if c == "image_not_supported" or c == "unsupported_image_input" then
		return true
	end
	for _, phrase in ipairs(MODEL_TEXT_ONLY_PHRASES) do
		if m:find(phrase, 1, true) then
			return true
		end
	end
	if is_non_input_image_error(m) then
		return false
	end
	for _, phrase in ipairs(IMAGE_UNSUPPORTED_PHRASES) do
		if m:find(phrase, 1, true) then
			return true
		end
	end
	if
		(m:find("image_url", 1, true) or m:find("input_image", 1, true) or m:find("image input", 1, true))
		and (m:find("not supported", 1, true) or m:find("unsupported", 1, true) or m:find("not allowed", 1, true))
	then
		return true
	end
	if
		(
			m:find("unsupported content type", 1, true)
			or m:find("unsupported modality", 1, true)
			or m:find("modality not supported", 1, true)
		) and (m:find("image", 1, true) or m:find("vision", 1, true))
	then
		return true
	end
	return false
end

local function has_unsupported_phrase(m)
	return m:find("not supported", 1, true) ~= nil
		or m:find("unsupported", 1, true) ~= nil
		or m:find("not allowed", 1, true) ~= nil
		or m:find("not accepted", 1, true) ~= nil
end

--- Classify an audio or video input refusal -> `"audio" | "video" | nil`.
local function media_unsupported(msg, code)
	local c = string.lower(tostring(code or ""))
	if MEDIA_CODES[c] then
		return MEDIA_CODES[c]
	end
	local m = string.lower(tostring(msg or ""))
	if m == "" then
		return nil
	end
	local checks = {
		{ kind = "audio", phrases = AUDIO_UNSUPPORTED_PHRASES },
		{ kind = "video", phrases = VIDEO_UNSUPPORTED_PHRASES },
	}
	for _, entry in ipairs(checks) do
		local kind = entry.kind
		if not is_non_input_media_error(m, kind) then
			for _, phrase in ipairs(entry.phrases) do
				if m:find(phrase, 1, true) then
					return kind
				end
			end
			if m:find(kind .. "/[%w%+%.%-]+") ~= nil and has_unsupported_phrase(m) then
				return kind
			end
			if
				(
					m:find("unsupported content type", 1, true)
					or m:find("unsupported mime", 1, true)
					or m:find("unsupported modality", 1, true)
					or m:find("modality not supported", 1, true)
				) and m:find(kind, 1, true)
			then
				return kind
			end
			if
				(m:find("input_" .. kind, 1, true) or m:find(kind .. " input", 1, true)) and has_unsupported_phrase(m)
			then
				return kind
			end
		end
	end
	return nil
end

return {
	is_image_unsupported = is_image_unsupported,
	media_unsupported = media_unsupported,
}
