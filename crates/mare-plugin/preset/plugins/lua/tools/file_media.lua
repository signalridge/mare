-- tools.file_media: audio and video intake for the `read` tool, stored in session-owned spill.
local MAX_MEDIA_BYTES = 8 * 1024 * 1024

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

local function classify_ext(path)
	local ext = string.lower(string.match(path, "%.(%w+)$") or "")
	if VIDEO_MIME[ext] then
		return "video", VIDEO_MIME[ext], ext
	elseif AUDIO_MIME[ext] then
		return "audio", AUDIO_MIME[ext], ext
	end
	return nil
end

-- Catch obvious container mismatches (e.g. a WAV renamed to .mp4 or an MP4 renamed to .wav).
local function header_mismatch(bytes, ext)
	if #bytes < 12 then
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

local function rejected_reason(session, provider, kind, sha256)
	if not session or not session.list_records or type(provider) ~= "string" or provider == "" then
		return nil
	end
	local ok, recs = pcall(require("mare_lib").all_records, session, "media/rejected-v1", { branch = "current" })
	if not ok or type(recs) ~= "table" then
		return nil
	end
	for i = #recs, 1, -1 do
		local rec = recs[i]
		if
			type(rec) == "table"
			and rec.block_reread == true
			and rec.provider == provider
			and rec.kind == kind
			and type(rec.sha256) == "string"
			and rec.sha256:lower() == sha256
		then
			return type(rec.reason) == "string" and rec.reason or ""
		end
	end
	return nil
end

return function(D, tools, rel)
	local function resolve_model(t)
		if t and type(t.model) == "table" then
			return t.model
		end
		local ok, cur = pcall(function()
			return D.svc.llm and D.svc.llm:current()
		end)
		return ok and cur or nil
	end

	local function accepts_for(model, kind)
		local llm = D.svc and D.svc.llm
		if not llm or type(llm.accepts) ~= "function" then
			return false, "no model is available to check media support"
		end
		local ok, allowed, reason = pcall(function()
			return llm:accepts(kind, { model = model })
		end)
		if not ok then
			return false, "could not check media support"
		end
		return allowed == true, reason
	end

	local function description_note(model)
		local ok_a = accepts_for(model, "audio")
		local ok_v = accepts_for(model, "video")
		if ok_a and ok_v then
			return "Audio and video files (up to 8 MiB) are attached for the model. "
		elseif ok_v then
			return "Video files (up to 8 MiB) are attached for the model. "
		elseif ok_a then
			return "Audio files (up to 8 MiB) are attached for the model. "
		end
		return ""
	end

	local function try_read(a, t, path, st)
		local kind, mime, ext = classify_ext(path)
		if not kind then
			return nil
		end
		if st.size == 0 then
			return {
				content = ("Cannot read %s: the file is empty (0 bytes)."):format(a.path),
				is_error = true,
			}
		end
		if a.offset ~= nil or a.limit ~= nil then
			return {
				content = ("Cannot apply offset/limit to %s file %s: line ranges only apply to text files. Omit offset and limit to read the clip."):format(
					kind,
					a.path
				),
				is_error = true,
			}
		end
		if type(st.size) == "number" and st.size > MAX_MEDIA_BYTES then
			return {
				content = ("Cannot read %s: %s exceeds the %s inline media limit; trim or compress the clip (e.g. with ffmpeg) and try again."):format(
					a.path,
					format_size(st.size),
					format_size(MAX_MEDIA_BYTES)
				),
				is_error = true,
			}
		end
		local model = resolve_model(t)
		local allowed, reason = accepts_for(model, kind)
		if not allowed then
			return {
				content = ("Cannot read %s: %s."):format(
					a.path,
					tostring(reason or ("the current model does not accept " .. kind .. " input"))
				),
				is_error = true,
			}
		end
		local sn = mare.fs.sniff(path)
		if not sn.binary then
			return {
				content = ("Cannot read %s: the extension suggests %s, but the file looks like text (%s, %s)."):format(
					a.path,
					mime,
					tostring(sn.kind),
					format_size(sn.size)
				),
				is_error = true,
			}
		end
		if sn.kind ~= "binary data" then
			return {
				content = ("Cannot read %s: the extension suggests %s, but the file looks like %s (%s)."):format(
					a.path,
					mime,
					tostring(sn.kind),
					format_size(sn.size)
				),
				is_error = true,
			}
		end
		local session = D.svc and D.svc.session
		local spill = D.svc and D.svc.spill
		local info = session and session.info and session:info() or nil
		local session_id = info and info.session_id or nil
		if not spill or type(spill.save_bytes) ~= "function" or type(session_id) ~= "string" or session_id == "" then
			return {
				content = ("Cannot read %s: session spill storage is unavailable."):format(a.path),
				is_error = true,
			}
		end
		local bytes, rerr = mare.fs.read(path, { max_bytes = MAX_MEDIA_BYTES })
		if not bytes then
			local err_s = tostring(rerr or "read failed")
			if err_s:find("too_large", 1, true) then
				return {
					content = ("Cannot read %s: the file exceeds the %s inline media limit; trim or compress the clip (e.g. with ffmpeg) and try again."):format(
						a.path,
						format_size(MAX_MEDIA_BYTES)
					),
					is_error = true,
				}
			end
			return { content = ("Cannot read %s: %s"):format(a.path, err_s), is_error = true }
		end
		if #bytes == 0 then
			return {
				content = ("Cannot read %s: the file is empty (0 bytes)."):format(a.path),
				is_error = true,
			}
		end
		local mismatch = header_mismatch(bytes, ext)
		if mismatch then
			return {
				content = ("Cannot read %s: the extension suggests %s, but the file header looks like %s."):format(
					a.path,
					mime,
					mismatch
				),
				is_error = true,
			}
		end
		tools.observe(tools, D.ctx, path)
		local sha256 = mare.crypto.sha256(bytes)
		local refused = rejected_reason(session, model and model.provider, kind, sha256)
		if refused ~= nil then
			local detail = refused ~= "" and (" (" .. refused .. ")") or ""
			return {
				content = ("Cannot read %s: provider %s previously refused this %s file%s."):format(
					a.path,
					tostring(model and model.provider or "unknown"),
					kind,
					detail
				),
				is_error = true,
			}
		end
		local name = path:match("([^/\\]+)$") or a.path
		local saved, serr = spill:save_bytes(session_id, bytes, { suggested_name = name })
		if not saved or type(saved.spill_id) ~= "string" then
			return {
				content = ("Cannot store %s in session spill: %s"):format(a.path, tostring(serr or "save failed")),
				is_error = true,
			}
		end
		local label = kind == "video" and "Video" or "Audio"
		return {
			content = {
				{
					type = "text",
					text = ("%s %s (%s, %s)"):format(label, rel(path), mime, format_size(#bytes)),
				},
				{
					type = kind,
					mime = mime,
					spill_id = saved.spill_id,
					sha256 = sha256,
					size = #bytes,
					name = name,
					path = a.path,
				},
			},
			details = { [kind] = true, size = #bytes, mime = mime, lines = 0 },
		}
	end

	return {
		try_read = try_read,
		description_note = description_note,
	}
end
