-- images: drawing the image blocks of a message / tool result into the transcript, for the
-- hooks registered by plugins/images.lua (the entry layer); loaded on the first image a terminal
-- with an image protocol has to show (SPEC §3.2.1, §6.5.1).
--
-- render(cfg) -> show(content, indent?): `cfg` is the plugin's config (the size limits).
return function(cfg)
	local function nodes_for(content)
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

	local function show(content, indent)
		local nodes = nodes_for(content)
		if #nodes == 0 then
			return
		end
		local node = mare.ui.Lines(nodes)
		if indent then
			node = mare.ui.Indent(indent, node, indent)
		end
		mare.ui.finish(mare.ui.push("image", { node = node }))
	end

	return show
end
