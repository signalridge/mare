-- agent.service_validate: media input and output schema validation for agent prompts.
return function(ctx)
	local VIDEO_EXTS =
		{ mp4 = true, mov = true, m4v = true, webm = true, mkv = true, avi = true, mpeg = true, mpg = true }
	local AUDIO_EXTS =
		{ mp3 = true, wav = true, ogg = true, flac = true, aac = true, m4a = true, opus = true, weba = true }

	local function list_has_media_kind(list, prefix)
		if type(list) ~= "table" then
			return false
		end
		local mime_prefix = prefix .. "/"
		local data_prefix = "data:" .. prefix .. "/"
		local exts = prefix == "video" and VIDEO_EXTS or (prefix == "audio" and AUDIO_EXTS or nil)
		for _, item in ipairs(list) do
			if type(item) == "table" then
				local kind = item.kind or item.type
				local mime = type(item.mime) == "string" and item.mime:lower() or ""
				local url = type(item.url) == "string" and item.url:lower() or ""
				local path = type(item.path) == "string" and item.path:lower() or ""
				local ext = path:match("%.([a-z0-9]+)$")
				if
					kind == prefix
					or mime:sub(1, #mime_prefix) == mime_prefix
					or url:sub(1, #data_prefix) == data_prefix
					or (exts and ext and exts[ext])
				then
					return true
				end
			end
		end
		return false
	end

	local function has_video_input(opts)
		if type(opts) ~= "table" then
			return false
		end
		if type(opts.videos) == "table" and #opts.videos > 0 then
			return true
		end
		return list_has_media_kind(opts.attachments, "video")
			or list_has_media_kind(opts.content, "video")
			or list_has_media_kind(opts.images, "video")
	end

	local function has_audio_input(opts)
		if type(opts) ~= "table" then
			return false
		end
		if type(opts.audio) == "table" and next(opts.audio) ~= nil then
			return true
		end
		return list_has_media_kind(opts.attachments, "audio")
			or list_has_media_kind(opts.content, "audio")
			or list_has_media_kind(opts.images, "audio")
	end

	local function check_media_support(opts)
		if has_video_input(opts) then
			return "video input is unsupported: no video-capable backend or model is available", "video"
		end
		if has_audio_input(opts) then
			return "audio input in prompt is unsupported: no audio-capable backend or model is available", "audio"
		end
		return nil, nil
	end

	local function validate_output_schema(opts)
		if not opts or opts.output_schema == nil then
			return nil
		end
		local ok, compiled = pcall(mare.schema.compile_output, opts.output_schema)
		if not ok then
			return "invalid output_schema: " .. tostring(compiled)
		end
		opts.output_schema = compiled
		return nil
	end

	local function normalize_input(raw_input, opts)
		local lib = require("mare_lib")
		if opts and opts.queued == true and (raw_input == nil or raw_input == "") then
			return "", opts.images, opts.image_markers, opts.content
		end
		if type(raw_input) == "string" then
			return raw_input,
				opts and opts.images or nil,
				opts and opts.image_markers or nil,
				opts and opts.content or nil
		end
		if type(raw_input) ~= "table" or #raw_input == 0 then
			lib.fail("invalid_arguments", "input must be a string or non-empty ContentPart array")
		end
		local text_parts, images, blocks = {}, {}, {}
		for _, part in ipairs(raw_input) do
			if type(part) ~= "table" or type(part.type) ~= "string" then
				lib.fail("invalid_arguments", "each ContentPart must be an object with a string `type`")
			end
			if part.type == "text" then
				if type(part.text) ~= "string" then
					lib.fail("invalid_arguments", "text part requires string `text`")
				end
				text_parts[#text_parts + 1] = part.text
				blocks[#blocks + 1] = { type = "text", text = part.text }
			elseif part.type == "image" then
				if type(part.mime) ~= "string" or part.mime == "" or type(part.data) ~= "string" or part.data == "" then
					lib.fail("invalid_arguments", "image part requires non-empty `mime` and `data`")
				end
				images[#images + 1] = {
					mime = part.mime,
					data = part.data,
					path = type(part.path) == "string" and part.path or nil,
				}
				blocks[#blocks + 1] = {
					type = "image",
					mime = part.mime,
					data = part.data,
					path = type(part.path) == "string" and part.path or nil,
				}
			elseif part.type == "file" then
				if type(part.path) ~= "string" or part.path == "" then
					lib.fail("invalid_arguments", "file part requires non-empty `path`")
				end
				blocks[#blocks + 1] = {
					type = "mention",
					path = part.path,
					mime = type(part.mime) == "string" and part.mime or nil,
					name = type(part.name) == "string" and part.name or nil,
				}
			elseif part.type == "audio" then
				blocks[#blocks + 1] = {
					type = "audio",
					mime = type(part.mime) == "string" and part.mime ~= "" and part.mime or nil,
					data = type(part.data) == "string" and part.data or nil,
					duration_secs = type(part.duration_secs) == "number" and part.duration_secs or nil,
					transcription = type(part.transcription) == "string" and part.transcription or nil,
				}
			elseif part.type == "video" then
				blocks[#blocks + 1] = {
					type = "video",
					mime = type(part.mime) == "string" and part.mime ~= "" and part.mime or nil,
					data = type(part.data) == "string" and part.data or nil,
					duration_secs = type(part.duration_secs) == "number" and part.duration_secs or nil,
				}
			else
				lib.fail("invalid_arguments", "unsupported ContentPart type: " .. tostring(part.type))
			end
		end
		return table.concat(text_parts, "\n"),
			(#images > 0 and images or (opts and opts.images or nil)),
			opts and opts.image_markers or nil,
			mare.json.array(blocks)
	end

	return {
		check_media_support = check_media_support,
		validate_output_schema = validate_output_schema,
		normalize_input = normalize_input,
	}
end
