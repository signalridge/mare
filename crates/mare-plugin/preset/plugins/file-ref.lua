-- file-ref: `@path` completion in the editor; referenced files are attached to the prompt.
-- `@"path with spaces"` quotes a path (dsh file-reference grammar). A reference that can't be
-- attached (missing, too large, binary, denied, over the total budget) is never dropped silently:
-- a one-line note says why and points at the read tool (pi file-processor, dsh file-reference).
return {
	name = "file-ref",
	config = {
		max_bytes = 100 * 1024, -- per file
		max_total_bytes = 256 * 1024, -- all files of one message together
		limit = 30, -- completion items
		refresh_ms = 1000, -- the file index checks for changes at most this often
	},
	apply = function(ctx, cfg)
		-- built on the first `@`, then kept current incrementally (mare.fs.index: one stat per
		-- known directory, changed directories re-listed — SPEC §3.2.1), not rescanned
		local indexes, files = nil, nil -- { {idx, prefix, gen} }, the combined list

		local function all_files()
			if not indexes then
				indexes = { { idx = mare.fs.index(".", { limit = 50000, dirs = true }), prefix = "" } }
				-- extra workspace directories (/add-dir): absolute paths
				if mare.workspace then
					for _, d in ipairs(mare.workspace.dirs()) do
						if d ~= mare.cwd then
							indexes[#indexes + 1] =
								{ idx = mare.fs.index(d, { limit = 20000, dirs = true }), prefix = d .. "/" }
						end
					end
				end
			end
			local changed = files == nil
			for _, x in ipairs(indexes) do
				local gen = x.idx:refresh({ min_interval_ms = cfg.refresh_ms })
				changed = changed or gen ~= x.gen
				x.gen = gen
			end
			if changed then
				files = {}
				for _, x in ipairs(indexes) do
					for _, p in ipairs(x.idx:files()) do
						files[#files + 1] = x.prefix .. p
					end
				end
			end
			return files
		end

		ctx:on("workspace/changed", function()
			indexes, files = nil, nil
		end)

		ctx:on("input/complete", function(ev)
			local tok = ev.token or ""
			if string.sub(tok, 1, 1) ~= "@" then
				return nil
			end
			-- `@"my dir/fi`: the quote only opens a path with spaces
			local q = string.gsub(string.sub(tok, 2), '^"', "")
			local items = {}
			for _, p in ipairs(mare.text.fuzzy(q, all_files() or {}, cfg.limit)) do
				local ref = string.find(p, "%s") and ('@"' .. p .. '"') or ("@" .. p)
				items[#items + 1] = {
					label = ref,
					insert = ref .. (string.sub(p, -1) == "/" and "" or " "),
					icon = ui.file_icon(p),
					style = ui.filetype_style(p),
				}
			end
			return items
		end)

		--- the `@` references of `text`, in order: @"quoted path", @'quoted path', @plain
		local function refs_of(text)
			local out, i = {}, 1
			text = " " .. text
			while true do
				local s, e = string.find(text, "%s@", i)
				if not s then
					break
				end
				local q = string.sub(text, e + 1, e + 1)
				local close = (q == '"' or q == "'") and string.find(text, q, e + 2, true) or nil
				if close then
					out[#out + 1] = string.sub(text, e + 2, close - 1)
					i = close + 1
				else
					local word = string.match(text, "^[^%s]+", e + 1)
					if word then
						out[#out + 1] = (string.gsub(word, "[,.;:!?)]+$", ""))
					end
					i = e + 1 + #(word or "")
				end
			end
			return out
		end

		--- (block, bytes) for one reference; a note instead of the contents when it can't be attached
		local function attach(p, left)
			local function skip(why)
				return ("[@%s not attached: %s — use the read tool if it is needed]"):format(p, why), 0
			end
			local ok, st = pcall(mare.fs.stat, p)
			if not ok then
				return skip(tostring(st))
			end
			if not st then
				return skip("no such file or directory")
			end
			if st.kind == "dir" then
				local okl, list = pcall(mare.fs.list, p)
				if not okl then
					return skip(tostring(list))
				end
				local names = {}
				for _, e in ipairs(list or {}) do
					names[#names + 1] = e.name .. (e.kind == "dir" and "/" or "")
				end
				local block = ('<directory path="%s">\n%s\n</directory>'):format(p, table.concat(names, "\n"))
				return block, #block
			end
			if st.kind ~= "file" then
				return skip("not a regular file")
			end
			if st.size > cfg.max_bytes then
				return skip(("%d bytes, over the %d-byte limit per file"):format(st.size, cfg.max_bytes))
			end
			if st.size > left then
				return skip(("the attachments of this message would exceed %d bytes"):format(cfg.max_total_bytes))
			end
			-- a read the policy denies raises: one bad reference never aborts the message
			local okr, data, err = pcall(mare.fs.read, p)
			if not okr or not data then
				return skip(tostring(okr and err or data))
			end
			if string.find(string.sub(data, 1, 4000), "\0", 1, true) then
				return skip("binary file")
			end
			if string.sub(data, 1, 3) == "\239\187\191" then
				data = string.sub(data, 4)
			end
			return ('<file path="%s">\n%s\n</file>'):format(p, data), #data
		end

		-- attach referenced files' contents to the user message
		ctx:on("input/transform", function(msg)
			local text = msg.content[1] and msg.content[1].text or ""
			local seen, attached, left = {}, {}, cfg.max_total_bytes
			for _, p in ipairs(refs_of(text)) do
				if p ~= "" and not seen[p] then
					seen[p] = true
					local block, n = attach(p, left)
					left = left - n
					attached[#attached + 1] = block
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
