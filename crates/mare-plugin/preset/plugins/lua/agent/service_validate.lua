-- agent.service_validate: media input and output schema validation for agent prompts.
return function(ctx)
	local function list_has_media_kind(list, prefix)
		if type(list) ~= "table" then
			return false
		end
		local mime_prefix = prefix .. "/"
		local data_prefix = "data:" .. prefix .. "/"
		for _, item in ipairs(list) do
			if type(item) == "table" then
				local kind = item.kind or item.type
				local mime = type(item.mime) == "string" and item.mime:lower() or ""
				local url = type(item.url) == "string" and item.url:lower() or ""
				if
					kind == prefix
					or mime:sub(1, #mime_prefix) == mime_prefix
					or url:sub(1, #data_prefix) == data_prefix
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
			local ok, model = pcall(function()
				return ctx.llm:current()
			end)
			if not (ok and type(model) == "table" and model.video == true) then
				return "video input is unsupported: no video-capable backend or model is available"
			end
			return "video input transport is not implemented for the active model"
		end
		if has_audio_input(opts) then
			return "audio input in prompt is unsupported: no audio-capable backend or model is available"
		end
		return nil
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

	return {
		check_media_support = check_media_support,
		validate_output_schema = validate_output_schema,
	}
end
