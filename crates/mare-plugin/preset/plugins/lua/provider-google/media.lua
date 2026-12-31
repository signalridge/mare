-- provider-google.media: image, audio, and video inlineData encoding for the Gemini wire.
local M = {}

-- Gemini 3 multimodal functionResponse.parts only accepts PNG, JPEG, and WebP;
-- other image mimes go in the trailing user turn.
M.FUNCTION_RESPONSE_IMAGE_MIMES = {
	["image/png"] = true,
	["image/jpeg"] = true,
	["image/webp"] = true,
}

local GEMINI_IMAGE_MIMES = {
	["image/png"] = true,
	["image/jpeg"] = true,
	["image/webp"] = true,
	["image/heic"] = true,
	["image/heif"] = true,
}

local function normalize_mime(raw, fallback)
	local s = type(raw) == "string" and raw or fallback
	local mt = s:lower():match("^%s*(.-)%s*$")
	mt = (mt:match("^([^;]+)") or mt):match("^%s*(.-)%s*$")
	return mt ~= "" and mt or fallback
end

function M.sanitize_gemini_image(b)
	local mt = normalize_mime(b.mime, "image/png")
	if mt == "image/jpg" then
		mt = "image/jpeg"
	end
	if GEMINI_IMAGE_MIMES[mt] then
		return { inlineData = { mimeType = mt, data = b.data } }
	end
	if type(b.data) == "string" then
		local png = mare.image.to_png(b.data)
		if png then
			return { inlineData = { mimeType = png.mime or "image/png", data = png.data } }
		end
	end
	local label = mt ~= "" and mt or "unknown"
	return { text = "[An image of type " .. label .. " was left out: Gemini reads PNG, JPEG, WebP, HEIC and HEIF.]" }
end

--- Encode an audio or video block as a Gemini `inlineData` part.
function M.encode_media(b)
	local kind = b.type
	local fallback = kind == "audio" and "audio/mpeg" or "video/mp4"
	local mt = normalize_mime(b.mime, fallback)
	if type(b.data) ~= "string" or b.data == "" then
		local label = b.path or b.name or kind
		return { text = ("[%s %s omitted: missing inline data]"):format(kind, label) }
	end
	return { inlineData = { mimeType = mt, data = b.data } }
end

return M
