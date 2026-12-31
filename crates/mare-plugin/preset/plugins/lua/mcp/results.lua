-- mcp.results: MCP results as content parts, long-text cuts, image support;
-- part of the `mcp` plugin (plugins/mcp.lua), loaded at the start of its apply.
local lib = require("mare_lib")

return function(D)
	local ctx, cfg = D.ctx, D.cfg
	local clean_meta = D.clean_meta or function(s)
		return s
	end

	-- ---- results --------------------------------------------------------------------

	local function images_supported()
		local ok, model = pcall(function()
			local llm = D.svc.llm
			return llm and llm:current()
		end)
		return not (ok and type(model) == "table" and lib.model_images(model) == false)
	end

	--- `data` in the session's spill store (released with the session and swept by age, like
	--- bash spills); `<state>/mcp-output` only when there is no spill service or it fails
	local function save_spill(data, kind)
		local spill = D.svc.spill
		if spill then
			local session = D.svc.session
			local info = session and session:info()
			local owner = (type(info) == "table" and type(info.session_id) == "string" and info.session_id ~= "")
					and info.session_id
				or "host"
			local ok, saved
			if kind == "bin" then
				ok, saved = pcall(spill.save_bytes, spill, owner, data, { suggested_name = "mcp.bin" })
			else
				ok, saved = pcall(spill.save_owned, spill, owner, data, { suggested_name = "mcp.txt" })
			end
			if ok and type(saved) == "table" and type(saved.path) == "string" and saved.path ~= "" then
				return true, saved.path
			end
		end
		return pcall(mare.mcp.spill, data, kind)
	end

	--- long text: middle cut, full text in a private file named in the result
	local function limit_text(text)
		local limit = cfg.text_limit or 20480
		if #text <= limit then
			return text
		end
		local ok, path = save_spill(text, "txt")
		if not ok or type(path) ~= "string" or path == "" then
			error("MCP result could not be saved; refusing to return a truncated result: " .. tostring(path))
		end
		local half = math.floor(limit / 2)
		-- both cuts land on UTF-8 boundaries
		local head = mare.text.cut(text, half)
		local tail = mare.text.cut(text, half, { keep = "tail" })
		local cut = #text - #head - #tail
		local where = "; the full result is in " .. path
		local envs = ctx and ctx.get and ctx:get("environments") or nil
		if envs and envs.child_binding and envs:child_binding() ~= nil then
			local sess = D.svc.session
			local sid = sess and sess.info and sess:info().session_id or nil
			if require("mare_lib.local_spill").is_local_spill_path(path, sid) then
				where = "; the full result is saved locally (readable with read) at " .. path
			else
				where = "; the full result is saved locally outside the session spill store (not readable in this remote session) at "
					.. path
			end
		end
		return ("%s\n…%d chars truncated%s…\n%s"):format(head, cut, where, tail)
	end

	local function validate_image(c)
		if type(c.data) ~= "string" then
			return nil,
				("[image (%s) omitted: invalid or unsupported image data]"):format(tostring(c.mimeType or "image"))
		end
		local validated, err = mare.image.validate(c.data)
		if validated then
			return { type = "image", data = validated.data, mime = validated.mime }, nil
		end
		return nil,
			("[image (%s) omitted: %s]"):format(
				tostring(c.mimeType or "image"),
				tostring(err or "invalid or unsupported image data")
			)
	end

	--- a successful result whose text block is the JSON form of its structuredContent (the
	--- copy the MCP spec asks servers to send for older clients): the model needs it only once
	local function has_structured_copy(result)
		if result.isError == true then
			return false
		end
		for _, c in ipairs(type(result.content) == "table" and result.content or {}) do
			if c.type == "text" and type(c.text) == "string" then
				local ok, decoded = pcall(mare.json.decode, c.text)
				if ok and lib.equal_values(decoded, result.structuredContent) then
					return true
				end
			end
		end
		return false
	end

	local function content_of(server, result)
		local parts = mare.json.array()
		local images = images_supported()
		for _, c in ipairs(type(result.content) == "table" and result.content or {}) do
			if c.type == "text" then
				parts[#parts + 1] = { type = "text", text = c.text or "" }
			elseif c.type == "image" and c.data then
				if images then
					local block, omitted = validate_image(c)
					if block then
						parts[#parts + 1] = block
					else
						parts[#parts + 1] = { type = "text", text = omitted }
					end
				else
					parts[#parts + 1] = {
						type = "text",
						text = ("[image (%s) omitted: the current model doesn't accept images]"):format(
							tostring(c.mimeType or "image")
						),
					}
				end
			elseif c.type == "resource" and type(c.resource) == "table" then
				local r = c.resource
				parts[#parts + 1] = {
					type = "text",
					text = r.text or ("[binary resource %s (%s), %d bytes base64]"):format(
						tostring(r.uri),
						tostring(r.mimeType or "?"),
						#(r.blob or "")
					),
				}
			elseif c.type == "resource_link" then
				local label = (c.name and clean_meta(tostring(c.name)))
					or (c.title and clean_meta(tostring(c.title)))
					or tostring(c.uri)
				parts[#parts + 1] = {
					type = "text",
					text = ("[resource] %s — %s (read it with read_mcp_resource server=%q uri=%q)"):format(
						label,
						tostring(c.uri),
						server,
						tostring(c.uri)
					),
				}
			elseif c.type == "audio" then
				parts[#parts + 1] = {
					type = "text",
					text = ("[audio (%s) returned by the server: mare can't pass audio to the model]"):format(
						tostring(c.mimeType or "audio")
					),
				}
			else
				parts[#parts + 1] =
					{ type = "text", text = ("[unsupported MCP content type %q]"):format(tostring(c.type)) }
			end
		end
		if result.structuredContent ~= nil and not has_structured_copy(result) then
			local s = mare.json.encode(result.structuredContent)
			parts[#parts + 1] = { type = "text", text = (#parts > 0 and "structuredContent: " or "") .. s }
		end
		for _, p in ipairs(parts) do
			if p.type == "text" then
				p.text = limit_text(p.text)
			end
		end
		return parts
	end

	return {
		images_supported = images_supported,
		limit_text = limit_text,
		save_spill = save_spill,
		content_of = content_of,
		validate_image = validate_image,
	}
end
