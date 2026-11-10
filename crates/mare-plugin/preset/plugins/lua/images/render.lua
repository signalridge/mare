-- images: drawing the image blocks of a message / tool result into the transcript, for the
-- hooks registered by plugins/images.lua (the entry layer); loaded on the first content that
-- carries an image (SPEC §3.2.1, §6.5.1). On a terminal without an image protocol nothing extra
-- is added (the transcript already says "[image]").

local function enabled()
	if mare.mode ~= "tui" or not mare.ui.connected() then
		return false
	end
	local caps = mare.ui.caps and mare.ui.caps() or {}
	return caps.images ~= nil and caps.images ~= "none"
end

local function nodes_for(cfg, content)
	local out = {}
	for _, b in ipairs(content or {}) do
		if type(b) == "table" and b.type == "image" and b.data then
			local ok, bytes = pcall(mare.crypto.base64_decode, b.data)
			if ok and bytes then
				out[#out + 1] = mare.ui.image({ bytes = bytes, max_rows = cfg.max_rows, max_cols = cfg.max_cols })
			end
		end
	end
	return out
end

--- show(cfg, content, indent?): render the image blocks of `content` (the plugin's config gives
--- the size limits), indented when `indent` is given
return function(cfg, content, indent)
	if not enabled() then
		return
	end
	local nodes = nodes_for(cfg, content)
	if #nodes == 0 then
		return
	end
	local node = mare.ui.Lines(nodes)
	if indent then
		node = mare.ui.Indent(indent, node, indent)
	end
	mare.ui.finish(mare.ui.push("image", { node = node }))
end
