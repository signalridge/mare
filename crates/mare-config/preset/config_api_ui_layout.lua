return function(mare, luatype, closest, C)
	local UI_STACK_REGIONS = {
		live = { hideable = false, max_height = false },
		working = { hideable = true, max_height = false },
		["above-editor"] = { hideable = true, max_height = true },
		completion = { hideable = false, max_height = true, min_height = 3 },
		editor = { hideable = false, max_height = true },
		["below-editor"] = { hideable = true, max_height = true },
		status = { hideable = false, max_height = true },
	}
	local UI_OVERLAY_REGIONS = { ["which-key"] = true, notices = true, modal = true }
	local MAX_REGION_NAME_LEN = 64

	local function parse_ui_region_name(name)
		if type(name) ~= "string" then
			error(("ui.layout region name must be a string, got %s"):format(type(name)), 0)
		end
		if #name > MAX_REGION_NAME_LEN then
			error(("unknown layout region (name too long: %d bytes, max %d)"):format(#name, MAX_REGION_NAME_LEN), 0)
		end
		if UI_STACK_REGIONS[name] then
			return name
		end
		if UI_OVERLAY_REGIONS[name] then
			error(("`%s` is an overlay region and cannot be configured in ui.layout"):format(name), 0)
		end
		local near = closest(name, UI_STACK_REGIONS)
		error(("unknown layout region `%s`%s"):format(name, near and (" — did you mean `" .. near .. "`?") or ""), 0)
	end

	local function validate_ui_config(value)
		if value == nil then
			return
		end
		if type(value) ~= "table" then
			error(("option `ui` expects a table, got %s"):format(luatype(value)), 0)
		end
		for k in pairs(value) do
			if k ~= "layout" and k ~= "working" and k ~= "tool_call" and k ~= "stopping" then
				error(("unknown key `%s` in `ui`"):format(tostring(k)), 0)
			end
		end
		for _, sub in ipairs({ "tool_call", "stopping" }) do
			if value[sub] ~= nil then
				if type(value[sub]) ~= "table" then
					error(("option `ui.%s` expects a table, got %s"):format(sub, luatype(value[sub])), 0)
				end
				for sk in pairs(value[sub]) do
					if sk ~= "spinner" then
						error(("unknown option `ui.%s.%s`"):format(sub, tostring(sk)), 0)
					end
				end
			end
		end
		local layout = value.layout
		if layout == nil then
			return
		end
		if type(layout) ~= "table" then
			error(("ui.layout must be a table or nil, got %s"):format(luatype(layout)), 0)
		end
		local n = #layout
		local order
		if n > 0 then
			order = {}
			for i = 1, n do
				order[i] = layout[i]
			end
		end
		local regions
		for k, v in pairs(layout) do
			if type(k) == "number" and k >= 1 and k <= n and math.floor(k) == k then
			-- array element already collected
			elseif k == "order" then
				if order ~= nil then
					error("ui.layout cannot specify both array items and `order`", 0)
				end
				if type(v) ~= "table" then
					error(("ui.layout.order must be a list of region names, got %s"):format(luatype(v)), 0)
				end
				order = {}
				for i = 1, #v do
					order[i] = v[i]
				end
				for ok in pairs(v) do
					if type(ok) ~= "number" or ok < 1 or ok > #v or math.floor(ok) ~= ok then
						error(("unexpected key `%s` in ui.layout.order"):format(tostring(ok)), 0)
					end
				end
			elseif k == "regions" then
				if type(v) ~= "table" then
					error(("ui.layout.regions must be a table, got %s"):format(luatype(v)), 0)
				end
				regions = v
			else
				error(("unknown key `%s` in ui.layout"):format(tostring(k)), 0)
			end
		end
		if order ~= nil then
			local seen = {}
			local editor_pos, comp_pos
			for i, name in ipairs(order) do
				parse_ui_region_name(name)
				if seen[name] then
					error(("duplicate region `%s` in ui.layout"):format(name), 0)
				end
				seen[name] = true
				if name == "editor" then
					editor_pos = i
				elseif name == "completion" then
					comp_pos = i
				end
			end
			if not editor_pos then
				error("ui.layout must include `editor`", 0)
			end
			if not seen["status"] then
				error("ui.layout must include `status`", 0)
			end
			if comp_pos and math.abs(comp_pos - editor_pos) ~= 1 then
				error("`completion` must be adjacent to `editor` in ui.layout", 0)
			end
		end
		if regions ~= nil then
			for rname, rcfg in pairs(regions) do
				parse_ui_region_name(rname)
				if type(rcfg) ~= "table" then
					error(("ui.layout.regions.%s must be a table, got %s"):format(rname, luatype(rcfg)), 0)
				end
				local spec = UI_STACK_REGIONS[rname]
				for rk, rv in pairs(rcfg) do
					if rk == "hidden" then
						if type(rv) ~= "boolean" then
							error(("ui.layout.regions.%s.hidden must be a boolean"):format(rname), 0)
						end
						if rv and not spec.hideable then
							error(("region `%s` cannot be hidden"):format(rname), 0)
						end
					elseif rk == "max_height" then
						if
							type(rv) ~= "number"
							or rv ~= rv
							or rv == math.huge
							or rv == -math.huge
							or math.floor(rv) ~= rv
							or rv < 0
						then
							error(("ui.layout.regions.%s.max_height must be a positive integer"):format(rname), 0)
						end
						if not spec.max_height then
							error(("region `%s` does not support max_height"):format(rname), 0)
						end
						local min_h = spec.min_height or 1
						if rv < min_h then
							error(("max_height for region `%s` must be at least %d"):format(rname, min_h), 0)
						end
					else
						error(("unknown key `%s` in ui.layout.regions.%s"):format(tostring(rk), rname), 0)
					end
				end
			end
		end
	end

	local WORKING_GLYPHS = {
		braille = true,
		ember = true,
		moon = true,
		phase = true,
		swell = true,
		wave = true,
		sail = true,
		bullet = true,
		pulse = true,
		none = true,
	}

	local function validate_working(v, path, say)
		if type(v) ~= "table" then
			return true
		end
		local ok = true
		local custom_glyphs = type(v.glyphs) == "table" and v.glyphs or nil
		if not custom_glyphs and type(C.ui) == "table" and type(C.ui.working) == "table" then
			custom_glyphs = type(C.ui.working.glyphs) == "table" and C.ui.working.glyphs or nil
		end
		local function check_glyph(g, where_path)
			if type(g) ~= "string" then
				return
			end
			local cg = custom_glyphs and type(custom_glyphs[g]) == "table" and custom_glyphs[g] or nil
			if not WORKING_GLYPHS[g] and not cg then
				local near = closest and closest(g, WORKING_GLYPHS) or nil
				say(
					("option `%s`: unknown glyph `%s`%s"):format(
						where_path or (path .. ".glyph"),
						g,
						near and (" — did you mean `" .. near .. "`?") or ""
					)
				)
				ok = false
			end
		end
		local check_glyph_table
		check_glyph_table = function(gt, gt_path, is_ascii)
			if type(gt) ~= "table" then
				say(("option `%s`: glyph entry must be a table, got %s"):format(gt_path, luatype(gt)))
				ok = false
				return
			end
			local has_render = type(gt.render) == "function"
			local has_frames = type(gt.frames) == "table" and #gt.frames > 0
			if not has_render and not has_frames then
				say(
					("option `%s`: glyph entry requires `frames` (non-empty list) or `render` function"):format(gt_path)
				)
				ok = false
			elseif has_frames then
				for i, f in ipairs(gt.frames) do
					if type(f) ~= "string" then
						say(("option `%s.frames[%d]`: expected string, got %s"):format(gt_path, i, luatype(f)))
						ok = false
						break
					end
				end
			end
			if gt.still ~= nil and type(gt.still) ~= "string" then
				say(("option `%s.still`: expected string, got %s"):format(gt_path, luatype(gt.still)))
				ok = false
			end
			if
				gt.ms ~= nil
				and (
					type(gt.ms) ~= "number"
					or gt.ms ~= gt.ms
					or gt.ms == math.huge
					or gt.ms == -math.huge
					or gt.ms <= 0
				)
			then
				say(("option `%s.ms`: expected positive number, got %s"):format(gt_path, tostring(gt.ms)))
				ok = false
			end
			if not is_ascii and gt.ascii ~= nil then
				check_glyph_table(gt.ascii, gt_path .. ".ascii", true)
			end
		end
		if v.glyphs ~= nil then
			if type(v.glyphs) ~= "table" then
				say(("option `%s.glyphs`: expected a table, got %s"):format(path, luatype(v.glyphs)))
				ok = false
			else
				for gname, gval in pairs(v.glyphs) do
					if type(gname) ~= "string" or gname == "" then
						say(("option `%s.glyphs`: glyph name must be a non-empty string"):format(path))
						ok = false
					else
						check_glyph_table(gval, path .. ".glyphs." .. gname)
					end
				end
			end
		end
		if v.glyph ~= nil then
			check_glyph(v.glyph, path .. ".glyph")
		end
		if v.frames ~= nil then
			check_glyph_table(v.frames, path .. ".frames", false)
		end
		if v.verbs ~= nil then
			if type(v.verbs) ~= "table" then
				say(("option `%s.verbs`: expected a table, got %s"):format(path, luatype(v.verbs)))
				ok = false
			else
				for k, val in pairs(v.verbs) do
					if type(k) ~= "string" or k == "" or type(val) ~= "string" then
						say(("option `%s.verbs`: entries must map string phase names to strings"):format(path))
						ok = false
						break
					end
				end
			end
		end
		return ok
	end

	return validate_ui_config, validate_working
end
