-- agent.service_validate: media input and output schema validation for agent prompts.
return function(ctx, follow)
	local media_lib_cache
	local function media_lib()
		if not media_lib_cache then
			media_lib_cache = require("mare_lib.media")
		end
		return media_lib_cache
	end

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
				local path = type(item.path) == "string" and item.path:lower() or ""
				local ext = path:match("%.([a-z0-9]+)$")
				if
					kind == prefix
					or mime:sub(1, #mime_prefix) == mime_prefix
					or url:sub(1, #data_prefix) == data_prefix
				then
					return true
				end
				if ext then
					local ml = media_lib()
					local exts = prefix == "video" and ml.VIDEO_MIME or (prefix == "audio" and ml.AUDIO_MIME or nil)
					if exts and exts[ext] then
						return true
					end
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

	local function accepts_media(kind)
		local llm = ctx and ctx.llm
		if not llm or type(llm.accepts) ~= "function" then
			return false, ("no model is available to accept %s input"):format(kind)
		end
		local ok, allowed, reason = pcall(llm.accepts, llm, kind)
		if not ok then
			return false, ("could not check %s support for the current model"):format(kind)
		end
		return allowed == true, reason
	end

	local function check_media_support(opts)
		for _, kind in ipairs({ "video", "audio" }) do
			local present = (kind == "video" and has_video_input(opts)) or (kind == "audio" and has_audio_input(opts))
			if present then
				local allowed, reason = accepts_media(kind)
				if not allowed then
					return ("%s input is unsupported: %s"):format(
						kind,
						tostring(reason or ("the current model does not accept " .. kind .. " input"))
					),
						kind
				end
			end
		end
		return nil, nil
	end

	local function copy_media_block(kind, item)
		local block = {
			type = kind,
			mime = type(item.mime) == "string" and item.mime ~= "" and item.mime or nil,
			data = type(item.data) == "string" and item.data or nil,
			url = type(item.url) == "string" and item.url ~= "" and item.url or nil,
			path = type(item.path) == "string" and item.path ~= "" and item.path or nil,
			name = type(item.name) == "string" and item.name ~= "" and item.name or nil,
			spill_id = type(item.spill_id) == "string" and item.spill_id ~= "" and item.spill_id or nil,
			sha256 = type(item.sha256) == "string" and item.sha256 ~= "" and item.sha256 or nil,
			size = type(item.size) == "number" and item.size or nil,
			duration_secs = type(item.duration_secs) == "number" and item.duration_secs or nil,
			transcription = kind == "audio" and type(item.transcription) == "string" and item.transcription or nil,
		}
		return block
	end

	local function parse_data_url_media(url, kind)
		if type(url) ~= "string" then
			return nil, nil
		end
		local meta, b64 = url:match("^data:([^;,]+);base64,(.*)$")
		if not meta then
			return nil, nil
		end
		local ml = media_lib()
		local norm = ml.normalize_mime(meta)
		if not norm or norm:sub(1, #kind + 1) ~= (kind .. "/") then
			return nil, nil
		end
		return norm, b64
	end

	local function validate_and_decode_media(block)
		local lib = require("mare_lib")
		local ml = media_lib()
		local kind = block.type
		local label = block.path or block.name or kind
		local raw_data = block.data
		local raw_mime = block.mime
		if (type(raw_data) ~= "string" or raw_data == "") and block.url then
			local url_mime, url_b64 = parse_data_url_media(block.url, kind)
			if not url_b64 then
				lib.fail(
					"invalid_arguments",
					("%s attachment `url` must be a `data:%s/...;base64,...` URI"):format(label, kind)
				)
			end
			raw_data = url_b64
			if not raw_mime or raw_mime == "" then
				raw_mime = url_mime
			end
		end
		local has_data = type(raw_data) == "string"
		if not has_data then
			if
				type(block.spill_id) == "string"
				and block.spill_id ~= ""
				and ml.is_sha256_hex(block.sha256)
				and type(block.size) == "number"
				and block.size > 0
				and block.size <= ml.MAX_BYTES
			then
				return nil -- valid data-less spill-backed reference (e.g. /retry or history resend)
			end
			lib.fail(
				"invalid_arguments",
				("%s attachment requires non-empty `data` or a spill reference (`spill_id`, `sha256`, `size`)"):format(
					label
				)
			)
		end
		local trimmed = raw_data:match("^%s*(.-)%s*$")
		if trimmed == "" then
			lib.fail("invalid_arguments", ("%s attachment is empty (0 bytes)"):format(label))
		end
		if #trimmed > ml.MAX_BASE64_BYTES then
			lib.fail(
				"invalid_arguments",
				("%s attachment exceeds the %s inline media limit; trim or compress the clip and try again"):format(
					label,
					ml.format_size(ml.MAX_BYTES)
				)
			)
		end
		local mime = ml.canonical_mime(raw_mime)
		local ext
		if not mime then
			local inferred_kind, inferred_mime, inferred_ext = ml.classify_ext(block.path or block.name)
			if inferred_kind == kind then
				mime, ext = inferred_mime, inferred_ext
			end
		end
		if not mime or mime:sub(1, #kind + 1) ~= (kind .. "/") then
			lib.fail("invalid_arguments", ("%s attachment requires a `mime` type of %s/*"):format(label, kind))
		end
		ext = ext or ml.ext_for_mime(mime)
		local bytes = mare.crypto.base64_decode(trimmed)
		if type(bytes) ~= "string" then
			lib.fail("invalid_arguments", ("%s attachment contains invalid base64 data"):format(label))
			return nil
		end
		if #bytes == 0 then
			lib.fail("invalid_arguments", ("%s attachment is empty (0 bytes)"):format(label))
		end
		if #bytes > ml.MAX_BYTES then
			lib.fail(
				"invalid_arguments",
				("%s attachment (%s) exceeds the %s inline media limit; trim or compress the clip and try again"):format(
					label,
					ml.format_size(#bytes),
					ml.format_size(ml.MAX_BYTES)
				)
			)
		end
		local mismatch = ml.header_mismatch(bytes, ext)
		if mismatch then
			lib.fail(
				"invalid_arguments",
				("%s attachment declares %s, but its bytes look like %s"):format(label, mime, mismatch)
			)
		end
		local ext_label = ext and ("." .. ext) or ""
		local base_name = block.name
			or (block.path and (block.path:match("([^/\\]+)$") or block.path))
			or (kind .. ext_label)
		return {
			block = block,
			bytes = bytes,
			mime = mime,
			sha256 = mare.crypto.sha256(bytes),
			name = base_name,
		}
	end

	-- Validate every audio/video block without writing anything to spill yet.
	local function validate_media(opts)
		if type(opts) ~= "table" then
			return nil
		end
		local lib = require("mare_lib")
		if
			(type(opts.videos) == "table" and #opts.videos > 0)
			or (type(opts.audio) == "table" and next(opts.audio) ~= nil)
		then
			lib.fail("invalid_arguments", "pass audio and video clips as content parts or attachments")
		end
		if list_has_media_kind(opts.images, "video") or list_has_media_kind(opts.images, "audio") then
			lib.fail("invalid_arguments", "audio and video clips must use type `audio` or `video`, not `image`")
		end
		local pending = {}
		for _, block in ipairs(opts.content or {}) do
			if type(block) == "table" and (block.type == "audio" or block.type == "video") then
				local decoded = validate_and_decode_media(block)
				if decoded then
					pending[#pending + 1] = decoded
				end
			end
		end
		return #pending > 0 and pending or nil
	end

	-- Store validated clips in session spill only after the request is claimed and admitted.
	local function store_media(pending)
		if type(pending) ~= "table" or #pending == 0 then
			return
		end
		local lib = require("mare_lib")
		local session = follow and follow.session and follow.session() or nil
		local spill = follow and follow.spill and follow.spill() or nil
		local info = session and session.info and session:info() or nil
		local session_id = info and info.session_id or nil
		if not spill or type(spill.save_bytes) ~= "function" or type(session_id) ~= "string" or session_id == "" then
			lib.fail("internal", "session spill storage is unavailable for media attachments")
			return
		end
		local spill_svc = spill --[[@as mare.SpillService]]
		for _, item in ipairs(pending) do
			local saved, serr = spill_svc:save_bytes(session_id, item.bytes, { suggested_name = item.name })
			if not saved or type(saved.spill_id) ~= "string" then
				lib.fail(
					"internal",
					("cannot store %s in session spill: %s"):format(item.name, tostring(serr or "save failed"))
				)
			end
			item.block.mime = item.mime
			item.block.data = nil
			item.block.url = nil
			item.block.spill_id = saved.spill_id
			item.block.sha256 = item.sha256
			item.block.size = #item.bytes
		end
	end

	local function validate_output_schema(opts)
		if not opts or opts.output_schema == nil then
			return nil
		end
		local ok, compiled = pcall(mare.schema.compile_output, opts.output_schema)
		if not ok then
			local lib = require("mare_lib")
			mare.log("debug", "output_schema compile failed: " .. tostring(compiled))
			return "invalid output_schema: " .. lib.clean_error(compiled)
		end
		opts.output_schema = compiled
		return nil
	end

	local function clone_list(src)
		if src == nil then
			return nil
		end
		local lib = require("mare_lib")
		local out = {}
		for i = 1, #src do
			out[i] = lib.copy_deep(src[i])
		end
		return out
	end

	local function normalize_attachments(attachments, existing_images, existing_blocks)
		local images = clone_list(existing_images)
		local blocks = clone_list(existing_blocks)
		if attachments == nil then
			return images, blocks
		end
		local lib = require("mare_lib")
		if type(attachments) ~= "table" or not lib.is_dense_list(attachments) then
			lib.fail("invalid_arguments", "attachments must be a dense array")
		end
		if #attachments == 0 then
			return (images and #images > 0) and images or nil, blocks and mare.json.array(blocks) or nil
		end
		images = images or {}
		blocks = blocks or {}
		for _, att in ipairs(attachments) do
			if type(att) ~= "table" then
				lib.fail("invalid_arguments", "each attachment must be an object")
			end
			if att.kind ~= nil and att.type ~= nil and att.kind ~= att.type then
				lib.fail("invalid_arguments", "attachment `kind` and `type` must match when both are present")
			end
			local kind = att.kind or att.type
			if type(kind) ~= "string" then
				lib.fail("invalid_arguments", "attachment requires a string `kind`")
			end
			if kind == "image" then
				if type(att.mime) ~= "string" or att.mime == "" or type(att.data) ~= "string" or att.data == "" then
					lib.fail("invalid_arguments", "image attachment requires non-empty `mime` and `data`")
				end
				local img = {
					type = "image",
					mime = att.mime,
					data = att.data,
					path = type(att.path) == "string" and att.path or nil,
				}
				images[#images + 1] = img
				blocks[#blocks + 1] = {
					type = "image",
					mime = att.mime,
					data = att.data,
					path = type(att.path) == "string" and att.path or nil,
				}
			elseif kind == "file" then
				if type(att.path) ~= "string" or att.path == "" then
					lib.fail("invalid_arguments", "file attachment requires non-empty `path`")
				end
				blocks[#blocks + 1] = {
					type = "mention",
					path = att.path,
					mime = type(att.mime) == "string" and att.mime or nil,
					name = type(att.name) == "string" and att.name or nil,
				}
			elseif kind == "audio" or kind == "video" then
				blocks[#blocks + 1] = copy_media_block(kind, att)
			else
				lib.fail("invalid_arguments", "unsupported attachment kind: " .. tostring(kind))
			end
		end
		return (#images > 0 and images or nil), (#blocks > 0 and mare.json.array(blocks) or nil)
	end

	local function normalize_input(raw_input, opts)
		local lib = require("mare_lib")
		if opts and opts.queued == true and (raw_input == nil or raw_input == "") then
			return "", opts.images, opts.image_markers, opts.content
		end
		if type(raw_input) == "string" then
			local images = clone_list(opts and opts.images or nil)
			local blocks = clone_list(opts and opts.content or nil)
			if opts and opts.attachments ~= nil then
				if type(opts.attachments) == "table" and #opts.attachments > 0 and blocks == nil then
					blocks = {}
					if raw_input ~= "" then
						blocks[#blocks + 1] = { type = "text", text = raw_input }
					end
					for _, img in ipairs(images or {}) do
						blocks[#blocks + 1] = {
							type = "image",
							mime = img.mime,
							data = img.data,
							path = type(img.path) == "string" and img.path or nil,
						}
					end
				end
				images, blocks = normalize_attachments(opts.attachments, images, blocks)
			end
			return raw_input, images, opts and opts.image_markers or nil, blocks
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
					type = "image",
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
			elseif part.type == "audio" or part.type == "video" then
				blocks[#blocks + 1] = copy_media_block(part.type, part)
			else
				lib.fail("invalid_arguments", "unsupported ContentPart type: " .. tostring(part.type))
			end
		end
		local base_images = images
		if opts and type(opts.images) == "table" and #opts.images > 0 then
			local merged_images = clone_list(images) or {}
			for _, img in ipairs(opts.images) do
				merged_images[#merged_images + 1] = lib.copy_deep(img)
				blocks[#blocks + 1] = {
					type = "image",
					mime = img.mime,
					data = img.data,
					path = type(img.path) == "string" and img.path or nil,
				}
			end
			base_images = merged_images
		end
		images, blocks = normalize_attachments(opts and opts.attachments or nil, base_images, blocks)
		return table.concat(text_parts, "\n"), images, opts and opts.image_markers or nil, mare.json.array(blocks)
	end

	return {
		check_media_support = check_media_support,
		validate_media = validate_media,
		store_media = store_media,
		validate_output_schema = validate_output_schema,
		normalize_input = normalize_input,
	}
end
