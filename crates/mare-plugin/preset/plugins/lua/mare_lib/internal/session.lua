-- mare_lib.internal.session: internal part of mare_lib, not public API; require("mare_lib") instead.
-- Session data: identity, record listing, state.json, prompt sections, inbox validation and
-- projection, and the quarantine of unsaveable records. Called once per mare_lib load with its
-- table `M`; installs these fields there.
return function(M)
	--- Return the active session ID and epoch, or two nil values when unavailable.
	function M.session_identity(session)
		if not (session and session.info) then
			return nil, nil
		end
		local ok, info = pcall(session.info, session)
		if not ok or type(info) ~= "table" then
			return nil, nil
		end
		return info.session_id, info.session_epoch
	end

	--- Read every custom record of `kind` via paginated `session:list_records` (default branch = "all").
	function M.all_records(session, kind, opts)
		if opts ~= nil and type(opts) ~= "table" then
			M.fail("invalid_arguments", "all_records options must be a table")
		end
		local base = opts or {}
		if base.session_id ~= nil or base.session_epoch ~= nil then
			M.fail(
				"invalid_arguments",
				"session_id and session_epoch are no longer accepted; pass `owner = session:identity()`"
			)
		end
		if base.owner ~= nil and (type(base.owner) ~= "string" or base.owner == "") then
			M.fail("invalid_arguments", "session owner must be a non-empty string")
		end
		if not (session and session.list_records) then
			return {}
		end
		local out, cursor = {}, nil
		repeat
			local branch = base.branch or (base.current and "current" or "all")
			local req = {
				branch = branch,
				limit = 200,
				cursor = cursor,
				owner = base.owner,
				loaded_only = type(base.loaded_only) == "boolean" and base.loaded_only or false,
			}
			local ok, page, err = pcall(session.list_records, session, kind, req)
			if not ok then
				return nil, tostring(page)
			end
			if type(page) ~= "table" then
				return nil, err
			end
			for _, item in ipairs(page.data or {}) do
				out[#out + 1] = item
			end
			cursor = page.next_cursor
		until not cursor
		return out
	end

	--- Read one runtime choice from state.json (the whole state table when `key` is nil); `default`
	--- when it is unset. The counterpart of `save_state`. A missing, corrupt or unreadable file is
	--- never an error here: it is logged through `ctx` (when given) and the default comes back
	--- (`{}` for the whole table), so a plugin starts with its own default.
	function M.load_state(ctx, key, default)
		local read_fn = (coroutine.isyieldable() and mare.state.read_async) or mare.state.read
		local ok, st, err = pcall(read_fn)
		if not ok or type(st) ~= "table" then
			if ctx then
				pcall(ctx.log, ctx, "warn", "state.json: " .. tostring(ok and err or st))
			end
			if key == nil and default == nil then
				return {}
			end
			return default
		end
		if key == nil then
			return st
		end
		local v = st[key]
		if v == nil then
			return default
		end
		return v
	end

	--- Persist one runtime choice to state.json (mare.state locks, writes atomically and refuses to
	--- overwrite a corrupt file). Never from a child process. A failure is logged (mare.log),
	--- and with `notify` also shown in the UI when one is connected.
	function M.save_state(ctx, key, value, notify)
		if mare.mode == "child" then
			return
		end
		local set_fn = (coroutine.isyieldable() and mare.state.set_async) or mare.state.set
		local ok, err = pcall(set_fn, key, value)
		if not ok then
			mare.log("warn", "state.json: " .. tostring(err))
			if notify and mare.ui.connected() then
				mare.ui.notify("Not saved: " .. tostring(err), "warning")
			end
		end
	end

	--- Register a system prompt section owned by a plugin that applies before `context` or doesn't
	--- depend on it (tools, permissions): a follower of the `context` service (`ctx:inject({ "context" }, fn)`)
	--- — registered now if the `context` service is up and again for each new provider of it;
	--- withdrawn with that provider and when the calling plugin is disposed.
	function M.prompt_section(ctx, def)
		-- registered while the context service is up, from a follower fiber:
		-- withdrawn with it and registered again for a new provider
		ctx:inject({ "context" }, function(sub)
			sub.context:section(def)
		end)
	end

	--- The steps' order in llm's readiness chain (`llm:readiness(name, { order = ... })`, ascending;
	--- ): the same order whatever the load order and across reloads.
	M.READY_ORDER = { llm = 10, mcp = 20, context = 30 }

	-- The durable inbox uses complete identified entries; earlier text-only logs are unsupported.
	function M.validate_inbox(q)
		assert(type(q) == "table", "invalid session queue")
		local function dense(values)
			assert(type(values) == "table", "invalid session queue array")
			local count = 0
			for key in pairs(values) do
				count = count + 1
				assert(
					type(key) == "number" and key % 1 == 0 and key >= 1 and key <= #values,
					"invalid session queue array"
				)
			end
			assert(count == #values, "invalid session queue array")
		end
		local seen = {}
		for _, target in ipairs({ "steer", "follow_up" }) do
			local entries = q[target]
			if entries ~= nil then
				dense(entries)
				for _, entry in ipairs(entries) do
					assert(
						type(entry) == "table"
							and type(entry.input_id) == "string"
							and entry.input_id ~= ""
							and type(entry.text) == "string",
						"invalid session queue entry"
					)
					assert(not seen[entry.input_id], "duplicate session queue identity")
					seen[entry.input_id] = true
					if entry.images ~= nil then
						dense(entry.images)
					end
					if entry.content ~= nil then
						dense(entry.content)
					end
					if entry.image_markers ~= nil then
						dense(entry.image_markers)
						assert(#entry.image_markers == #(entry.images or {}), "invalid session queue marker count")
						local cursor = 0
						for _, marker in ipairs(entry.image_markers) do
							assert(
								type(marker) == "table"
									and type(marker.text) == "string"
									and marker.text ~= ""
									and type(marker.offset) == "number"
									and marker.offset % 1 == 0
									and marker.offset >= cursor
									and entry.text:sub(marker.offset + 1, marker.offset + #marker.text)
										== marker.text,
								"invalid session queue marker"
							)
							cursor = marker.offset + #marker.text
						end
					end
				end
			end
		end
		-- `notes`: model notifications waiting for the next request (`agent:notify`)
		if q.notes ~= nil then
			dense(q.notes)
			for _, note in ipairs(q.notes) do
				assert(
					type(note) == "table"
						and type(note.note_id) == "string"
						and note.note_id ~= ""
						and type(note.text) == "string",
					"invalid session queue note"
				)
				assert(not seen[note.note_id], "duplicate session queue identity")
				seen[note.note_id] = true
			end
		end
		return true
	end

	local function reconcile_marker_offsets(text, safe_text, image_markers, safe_markers)
		if
			type(text) ~= "string"
			or type(safe_text) ~= "string"
			or type(image_markers) ~= "table"
			or type(safe_markers) ~= "table"
		then
			return safe_markers
		end
		local cursor, safe_cursor = 0, 0
		for i, m in ipairs(image_markers) do
			local safe_m = safe_markers[i]
			if
				type(m) == "table"
				and type(safe_m) == "table"
				and type(m.text) == "string"
				and m.text ~= ""
				and type(safe_m.text) == "string"
				and type(m.offset) == "number"
				and m.offset % 1 == 0
				and m.offset >= cursor
				and text:sub(m.offset + 1, m.offset + #m.text) == m.text
			then
				local safe_gap = mare.projection.project(text:sub(cursor + 1, m.offset))
				local new_offset = safe_cursor + #safe_gap
				if safe_text:sub(new_offset + 1, new_offset + #safe_m.text) == safe_m.text then
					safe_m.offset = new_offset
				end
				cursor = m.offset + #m.text
				safe_cursor = safe_m.offset + #safe_m.text
			else
				-- Keep malformed markers invalid so `validate_inbox` continues to reject them.
				break
			end
		end
		return safe_markers
	end

	--- Project `text` and `image_markers`, recalculating marker byte offsets when projection
	--- changes text before a marker.
	function M.project_text_and_markers(text, image_markers, array_copy)
		local safe_text = mare.projection.project(text)
		if image_markers == nil then
			return safe_text, nil
		end
		local safe_markers = mare.projection.project(image_markers)
		if array_copy then
			safe_markers = array_copy(safe_markers)
		end
		return safe_text, reconcile_marker_offsets(text, safe_text, image_markers, safe_markers)
	end

	function M.project_inbox(inbox)
		if type(inbox) ~= "table" then
			return inbox
		end
		local projected = mare.projection.project(inbox)
		if type(projected) ~= "table" then
			return projected
		end
		for _, kind in ipairs({ "steer", "follow_up" }) do
			local raw_list = inbox[kind]
			local safe_list = projected[kind]
			if type(raw_list) == "table" and type(safe_list) == "table" then
				for i, raw_item in ipairs(raw_list) do
					local safe_item = safe_list[i]
					if
						type(raw_item) == "table"
						and type(safe_item) == "table"
						and raw_item.image_markers ~= nil
						and (raw_item.text ~= safe_item.text or raw_item.image_markers ~= safe_item.image_markers)
					then
						safe_item.image_markers = reconcile_marker_offsets(
							raw_item.text,
							safe_item.text,
							raw_item.image_markers,
							safe_item.image_markers
						)
					end
				end
			end
		end
		return projected
	end

	local ESCAPED_UTF8_MARKER = "[mare:escaped-utf8-v1]"

	local function has_escaped_marker_prefix(s)
		return type(s) == "string" and s:sub(1, #ESCAPED_UTF8_MARKER) == ESCAPED_UTF8_MARKER
	end

	local function sanitize_utf8(s)
		if utf8 and utf8.len(s) and not has_escaped_marker_prefix(s) then
			return s
		end
		local out = { ESCAPED_UTF8_MARKER }
		local i, n = 1, #s
		while i <= n do
			local c = s:byte(i)
			if c < 0x80 then
				if c == 0x5C then
					out[#out + 1] = "\\\\"
				else
					out[#out + 1] = string.char(c)
				end
				i = i + 1
			elseif c >= 0xC2 and c <= 0xDF and i + 1 <= n then
				local c2 = s:byte(i + 1)
				if c2 >= 0x80 and c2 <= 0xBF then
					out[#out + 1] = s:sub(i, i + 1)
					i = i + 2
				else
					out[#out + 1] = string.format("\\x%02x", c)
					i = i + 1
				end
			elseif c >= 0xE0 and c <= 0xEF and i + 2 <= n then
				local c2, c3 = s:byte(i + 1, i + 2)
				local valid = c2 >= 0x80 and c2 <= 0xBF and c3 >= 0x80 and c3 <= 0xBF
				if valid and c == 0xE0 and c2 < 0xA0 then
					valid = false
				elseif valid and c == 0xED and c2 > 0x9F then
					valid = false
				end
				if valid then
					out[#out + 1] = s:sub(i, i + 2)
					i = i + 3
				else
					out[#out + 1] = string.format("\\x%02x", c)
					i = i + 1
				end
			elseif c >= 0xF0 and c <= 0xF4 and i + 3 <= n then
				local c2, c3, c4 = s:byte(i + 1, i + 3)
				local valid = c2 >= 0x80 and c2 <= 0xBF and c3 >= 0x80 and c3 <= 0xBF and c4 >= 0x80 and c4 <= 0xBF
				if valid and c == 0xF0 and c2 < 0x90 then
					valid = false
				elseif valid and c == 0xF4 and c2 > 0x8F then
					valid = false
				end
				if valid then
					out[#out + 1] = s:sub(i, i + 3)
					i = i + 4
				else
					out[#out + 1] = string.format("\\x%02x", c)
					i = i + 1
				end
			else
				out[#out + 1] = string.format("\\x%02x", c)
				i = i + 1
			end
		end
		return table.concat(out)
	end

	local function is_dense_array(t)
		local n = #t
		if n == 0 then
			return false
		end
		for k in pairs(t) do
			if type(k) ~= "number" or k < 1 or k > n or k ~= math.floor(k) then
				return false
			end
		end
		return true
	end

	local QUARANTINE_MAX_DEPTH = 256

	local function validate_json_keys(v, seen, depth)
		if type(v) ~= "table" or seen[v] or depth >= QUARANTINE_MAX_DEPTH then
			return true
		end
		seen[v] = true
		if is_dense_array(v) then
			for i = 1, #v do
				local ok, err = validate_json_keys(v[i], seen, depth + 1)
				if not ok then
					seen[v] = nil
					return false, err
				end
			end
		else
			for k, val in pairs(v) do
				local kt = type(k)
				if kt == "string" then
					if not (utf8 and utf8.len(k)) then
						seen[v] = nil
						return false, "invalid UTF-8 object key"
					end
				elseif kt == "number" then
					if k ~= k or k == math.huge or k == -math.huge then
						seen[v] = nil
						return false, "invalid numeric object key"
					end
				else
					seen[v] = nil
					return false, "invalid object key type: " .. kt
				end
				local ok, err = validate_json_keys(val, seen, depth + 1)
				if not ok then
					seen[v] = nil
					return false, err
				end
			end
		end
		seen[v] = nil
		return true
	end

	local function sanitize_json_value(v, seen, depth)
		if mare.json and v == mare.json.null then
			return v
		end
		local t = type(v)
		if t == "string" then
			return sanitize_utf8(v)
		elseif t == "number" then
			if v ~= v or v == math.huge or v == -math.huge then
				return (mare.json and mare.json.null) or nil
			end
			return v
		elseif t == "boolean" then
			return v
		elseif t == "table" then
			if seen[v] then
				return "<cycle>"
			end
			if depth >= QUARANTINE_MAX_DEPTH then
				return "<max_depth>"
			end
			seen[v] = true
			local n = #v
			local is_arr = (mare.json and mare.json.is_array and mare.json.is_array(v)) or is_dense_array(v)
			local out = {}
			if is_arr then
				for i = 1, n do
					out[i] = sanitize_json_value(v[i], seen, depth + 1)
				end
				if mare.json and mare.json.array then
					out = mare.json.array(out)
				end
			else
				for k, val in pairs(v) do
					local sk = type(k) == "string" and k or tostring(k)
					out[sk] = sanitize_json_value(val, seen, depth + 1)
				end
			end
			seen[v] = nil
			return out
		else
			return tostring(v)
		end
	end

	--- Decode a string previously escaped by quarantine UTF-8 sanitization.
	function M.unescape_quarantine_utf8(s)
		if not has_escaped_marker_prefix(s) then
			return s
		end
		local out = {}
		local i, n = #ESCAPED_UTF8_MARKER + 1, #s
		while i <= n do
			local c = s:byte(i)
			if c == 0x5C and i + 1 <= n then
				local next_c = s:byte(i + 1)
				if next_c == 0x5C then
					out[#out + 1] = "\\"
					i = i + 2
				elseif next_c == 0x78 and i + 3 <= n then
					local hex = s:sub(i + 2, i + 3)
					if hex:match("^[0-9a-fA-F][0-9a-fA-F]$") then
						out[#out + 1] = string.char(tonumber(hex, 16))
						i = i + 4
					else
						out[#out + 1] = "\\"
						i = i + 1
					end
				else
					out[#out + 1] = "\\"
					i = i + 1
				end
			else
				out[#out + 1] = s:sub(i, i)
				i = i + 1
			end
		end
		return table.concat(out)
	end

	local function needs_quarantine_sanitization(v, seen, depth)
		local t = type(v)
		if t == "string" then
			return not (utf8 and utf8.len(v)) or has_escaped_marker_prefix(v)
		elseif t ~= "table" or seen[v] or depth >= QUARANTINE_MAX_DEPTH then
			return false
		end
		seen[v] = true
		for _, val in pairs(v) do
			if needs_quarantine_sanitization(val, seen, depth + 1) then
				seen[v] = nil
				return true
			end
		end
		seen[v] = nil
		return false
	end

	local function encode_quarantine_entry(entry)
		local keys_ok, key_err = validate_json_keys(entry, {}, 0)
		if not keys_ok then
			return nil, key_err
		end
		local line
		if not needs_quarantine_sanitization(entry, {}, 0) then
			local encode_fn = (mare.json and mare.json.encode_strict) or mare.json.encode
			local ok
			ok, line = pcall(encode_fn, entry)
			if ok and type(line) == "string" then
				return line, nil
			end
		end
		local ok_sanitized, sline = pcall(function()
			return mare.json.encode(sanitize_json_value(entry, {}, 0))
		end)
		if ok_sanitized and type(sline) == "string" then
			return sline, nil
		end
		return nil, tostring(sline or line or "quarantine encode failed")
	end

	--- Unique quarantine JSONL path under `<state_dir>/quarantine/`.
	function M.quarantine_path(state_dir, session_id)
		local sid = tostring(session_id or "unknown"):gsub("[^%w%-_]", "_")
		local ts = mare.date("%Y%m%dT%H%M%SZ")
		local suffix = mare.crypto.random_hex(4)
		return ("%s/quarantine/%s-%s-%s.jsonl"):format(state_dir, sid, ts, suffix)
	end

	--- Append failed session `entries` as JSONL to `path`, anchored to `root_dir` (refusing symlinks).
	function M.quarantine_records(path, entries, reason, root_dir)
		if type(path) ~= "string" or path == "" then
			return nil, "missing quarantine path"
		end
		local lines = {}
		for _, entry in ipairs(entries or {}) do
			local line, enc_err = encode_quarantine_entry(entry)
			if not line then
				return nil, enc_err or "quarantine encode failed"
			end
			lines[#lines + 1] = line
		end
		if #lines == 0 then
			return path, nil
		end
		local payload = table.concat(lines, "\n") .. "\n"
		---@type {mode?: integer, append?: boolean, atomic?: boolean, create_new?: boolean, sync_boundary?: string, root?: string, policies?: any[], cwd?: string, capture_snapshot?: boolean}
		local opts = { append = true, mode = 384 }
		if type(root_dir) == "string" and root_dir ~= "" then
			opts.root = root_dir
		end
		local pcall_ok, w_ok, w_err = pcall(mare.fs.write, path, payload, opts)
		if not pcall_ok then
			return nil, tostring(w_ok)
		end
		if not w_ok then
			return nil, tostring(w_err or "quarantine write failed")
		end
		return path, nil
	end

	--- Append quarantine status to a persistence error message without duplicating it.
	function M.format_save_error(err, quarantine_path, quarantine_error)
		local base = tostring(err or "session write failed")
		local tb = base:find("stack traceback:", 1, true)
		if tb then
			base = base:sub(1, tb - 1):gsub("%s+$", "")
		end
		local qpath_str
		if type(quarantine_path) == "table" then
			local parts = {}
			for _, p in ipairs(quarantine_path) do
				if type(p) == "string" and p ~= "" then
					parts[#parts + 1] = p
				end
			end
			if #parts > 0 then
				qpath_str = table.concat(parts, ", ")
			end
		elseif type(quarantine_path) == "string" and quarantine_path ~= "" then
			qpath_str = quarantine_path
		end
		local has_path = qpath_str ~= nil
		local has_err = quarantine_error and quarantine_error ~= ""
		if has_path and has_err then
			return base
				.. " (quarantined at "
				.. qpath_str
				.. "; quarantine failed: "
				.. tostring(quarantine_error)
				.. ")"
		end
		if has_path and not base:find(qpath_str, 1, true) then
			return base .. " (quarantined at " .. qpath_str .. ")"
		end
		if has_err and not base:find("quarantine", 1, true) then
			return base .. " (quarantine failed: " .. tostring(quarantine_error) .. ")"
		end
		return base
	end
end
