-- file-ref: `@path` completion in the editor; referenced files are attached to the prompt.
return {
	name = "file-ref",
	config = { max_bytes = 100 * 1024, limit = 30 },
	apply = function(ctx, cfg)
		local files, scanned_at = nil, 0

		local function all_files()
			local now = mare.task.clock()
			if not files or now - scanned_at > 30000 then
				files = mare.fs.walk(".", { limit = 50000, dirs = true })
				-- extra workspace directories (/add-dir): absolute paths
				if mare.workspace then
					for _, d in ipairs(mare.workspace.dirs()) do
						if d ~= mare.cwd then
							for _, p in ipairs(mare.fs.walk(d, { limit = 20000, dirs = true })) do
								files[#files + 1] = d .. "/" .. p
							end
						end
					end
				end
				scanned_at = now
			end
			return files
		end

		ctx:on("workspace/changed", function()
			files = nil
		end)

		ctx:on("input/complete", function(ev)
			local tok = ev.token or ""
			if string.sub(tok, 1, 1) ~= "@" then
				return nil
			end
			local q = string.sub(tok, 2)
			local items = {}
			for _, p in ipairs(mare.text.fuzzy(q, all_files(), cfg.limit)) do
				items[#items + 1] = {
					label = "@" .. p,
					insert = "@" .. p .. (string.sub(p, -1) == "/" and "" or " "),
					icon = ui.file_icon(p),
					style = ui.filetype_style(p),
				}
			end
			return items
		end)

		-- attach referenced files' contents to the user message
		ctx:on("input/transform", function(msg)
			local text = msg.content[1] and msg.content[1].text or ""
			local seen, attached = {}, {}
			for ref in string.gmatch(" " .. text, "%s@([^%s]+)") do
				local p = string.gsub(ref, "[,.;:!?)]+$", "")
				if not seen[p] then
					seen[p] = true
					local st = mare.fs.stat(p)
					if st and st.kind == "file" and st.size <= cfg.max_bytes then
						local data = mare.fs.read(p)
						if data and not string.find(string.sub(data, 1, 4000), "\0", 1, true) then
							attached[#attached + 1] = ('<file path="%s">\n%s\n</file>'):format(p, data)
						end
					elseif st and st.kind == "dir" then
						local names = {}
						for _, e in ipairs(mare.fs.list(p)) do
							names[#names + 1] = e.name .. (e.kind == "dir" and "/" or "")
						end
						attached[#attached + 1] = ('<directory path="%s">\n%s\n</directory>'):format(
							p,
							table.concat(names, "\n")
						)
					end
				end
			end
			if #attached > 0 then
				table.insert(msg.content, { type = "text", text = table.concat(attached, "\n\n") })
			end
			return msg
		end)
	end,
	optional = { "tools" },
}
