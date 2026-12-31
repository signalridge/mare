-- mare_lib.media: shared inline audio/video constants, MIME tables, and container mismatch checks.
local MAX_BYTES = 8 * 1024 * 1024
local MAX_BASE64_BYTES = 4 * math.ceil(MAX_BYTES / 3)

-- Matches crates/mare-protocol/src/content.rs VIDEO_EXTENSIONS / AUDIO_EXTENSIONS.
local VIDEO_MIME = {
	mp4 = "video/mp4",
	mov = "video/quicktime",
	webm = "video/webm",
	mkv = "video/x-matroska",
	avi = "video/x-msvideo",
	m4v = "video/mp4",
	mpeg = "video/mpeg",
	mpg = "video/mpeg",
}

local AUDIO_MIME = {
	wav = "audio/wav",
	mp3 = "audio/mpeg",
	ogg = "audio/ogg",
	opus = "audio/opus",
	flac = "audio/flac",
	m4a = "audio/mp4",
	aac = "audio/aac",
	pcm = "audio/pcm",
	weba = "audio/webm",
}

local CANONICAL_MIME = {
	["audio/x-wav"] = "audio/wav",
	["audio/wave"] = "audio/wav",
	["audio/vnd.wave"] = "audio/wav",
	["audio/mp3"] = "audio/mpeg",
	["audio/m4a"] = "audio/mp4",
	["audio/x-m4a"] = "audio/mp4",
}

local MIME_TO_EXT = {
	["video/mp4"] = "mp4",
	["video/x-m4v"] = "m4v",
	["video/quicktime"] = "mov",
	["video/webm"] = "webm",
	["video/x-matroska"] = "mkv",
	["video/x-msvideo"] = "avi",
	["video/mpeg"] = "mpeg",
	["audio/wav"] = "wav",
	["audio/x-wav"] = "wav",
	["audio/wave"] = "wav",
	["audio/vnd.wave"] = "wav",
	["audio/mpeg"] = "mp3",
	["audio/mp3"] = "mp3",
	["audio/ogg"] = "ogg",
	["audio/opus"] = "opus",
	["audio/flac"] = "flac",
	["audio/x-flac"] = "flac",
	["audio/mp4"] = "m4a",
	["audio/m4a"] = "m4a",
	["audio/x-m4a"] = "m4a",
	["audio/webm"] = "webm",
	["audio/x-webm"] = "webm",
	["audio/aac"] = "aac",
	["audio/pcm"] = "pcm",
}

local NON_MEDIA_MAGIC = {
	{ "\x89PNG", "PNG image" },
	{ "\xff\xd8\xff", "JPEG image" },
	{ "GIF8", "GIF image" },
	{ "%PDF", "PDF document" },
	{ "PK\x03\x04", "zip archive" },
	{ "\x1f\x8b", "gzip archive" },
	{ "\x7fELF", "ELF executable" },
	{ "\xcf\xfa\xed\xfe", "Mach-O executable" },
	{ "\xca\xfe\xba\xbe", "Mach-O universal binary" },
	{ "MZ", "Windows executable" },
	{ "\0asm", "WebAssembly module" },
	{ "SQLite format 3\0", "SQLite database" },
	{ "(\xb5/\xfd", "zstd archive" },
}

local function format_size(bytes)
	local n = tonumber(bytes) or 0
	if n >= 1024 * 1024 then
		return ("%.1f MiB"):format(n / (1024 * 1024))
	elseif n >= 1024 then
		return ("%.1f KiB"):format(n / 1024)
	end
	return ("%d B"):format(math.floor(math.max(0, n)))
end

local function normalize_mime(raw)
	if type(raw) ~= "string" then
		return nil
	end
	local mt = raw:lower():match("^%s*(.-)%s*$")
	mt = (mt:match("^([^;]+)") or mt):match("^%s*(.-)%s*$")
	return mt ~= "" and mt or nil
end

local function canonical_mime(raw)
	local mt = normalize_mime(raw)
	if not mt then
		return nil
	end
	return CANONICAL_MIME[mt] or mt
end

local function classify_ext(path)
	if type(path) ~= "string" then
		return nil
	end
	local ext = string.lower(string.match(path, "%.(%w+)$") or "")
	if VIDEO_MIME[ext] then
		return "video", VIDEO_MIME[ext], ext
	elseif AUDIO_MIME[ext] then
		return "audio", AUDIO_MIME[ext], ext
	end
	return nil
end

local function ext_for_mime(mime)
	local mt = normalize_mime(mime)
	return mt and MIME_TO_EXT[mt] or nil
end

local function is_sha256_hex(s)
	return type(s) == "string" and #s == 64 and s:match("^%x+$") ~= nil
end

-- Catch obvious container mismatches (e.g. a WAV renamed to .mp4, an MP4 declared as audio/wav,
-- or non-media binary formats such as PNG/PDF/zip masquerading as audio or video).
local function header_mismatch(bytes, ext)
	if type(bytes) ~= "string" or #bytes == 0 then
		return nil
	end
	for _, entry in ipairs(NON_MEDIA_MAGIC) do
		local sig = entry[1]
		if #bytes >= #sig and bytes:sub(1, #sig) == sig then
			return entry[2]
		end
	end
	if #bytes < 12 or ext == nil then
		return nil
	end
	local head4 = bytes:sub(1, 4)
	local mid4 = bytes:sub(5, 8)
	local tail4 = bytes:sub(9, 12)
	if mid4 == "ftyp" then
		if ext ~= "mp4" and ext ~= "mov" and ext ~= "m4v" and ext ~= "m4a" then
			return "MP4/MOV media"
		end
	elseif head4 == "RIFF" and tail4 == "WAVE" then
		if ext ~= "wav" then
			return "audio/wav"
		end
	elseif head4 == "RIFF" and tail4 == "AVI " then
		if ext ~= "avi" then
			return "video/x-msvideo"
		end
	elseif head4 == "\x1a\x45\xdf\xa3" then
		if ext ~= "webm" and ext ~= "mkv" then
			return "WebM/Matroska media"
		end
	elseif head4 == "fLaC" then
		if ext ~= "flac" then
			return "audio/flac"
		end
	elseif head4 == "OggS" then
		if ext ~= "ogg" and ext ~= "opus" then
			return "Ogg media"
		end
	end
	return nil
end

return {
	MAX_BYTES = MAX_BYTES,
	MAX_BASE64_BYTES = MAX_BASE64_BYTES,
	VIDEO_MIME = VIDEO_MIME,
	AUDIO_MIME = AUDIO_MIME,
	format_size = format_size,
	normalize_mime = normalize_mime,
	canonical_mime = canonical_mime,
	classify_ext = classify_ext,
	ext_for_mime = ext_for_mime,
	is_sha256_hex = is_sha256_hex,
	header_mismatch = header_mismatch,
}
