-- mcp.elicit: elicitation requests as a UI form (headless declines);
-- part of the `mcp` plugin (plugins/mcp.lua), loaded at the start of its apply.
-- ---- elicitation: a form in the UI; headless always declines --

local function clean_meta(s)
	if type(s) ~= "string" or s == "" then
		return s
	end
	if mare.text and mare.text.strip_invisible then
		return mare.text.strip_invisible(s)
	end
	return s
end

---@param ev {id?: any, params?: table, cancel?: mare.Token}
local function elicit(e, client, ev, ctx, svc)
	local p = type(ev.params) == "table" and ev.params or {}
	local function answer(r)
		pcall(client.respond, client, ev.id, r)
	end
	local approvals = svc and svc.approvals
	if approvals then
		-- no mandatory policy of its own ("ask"): the approval policy's gates and reviewer
		-- decide; answering lets the request through to the form below
		local result = approvals:request("mcp_elicitation", { server = e.name, request = p }, function()
			return { decision = "ask" }
		end, function()
			return { decision = "allow" }
		end)
		if result.decision ~= "allow" then
			return answer({ action = "decline" })
		end
	end
	if ctx then
		local ok, handled = pcall(ctx.bus.bail, ctx.bus, "mcp/elicit", {
			server = e.name,
			id = ev.id,
			params = p,
		}, ev.cancel)
		if ok and type(handled) == "table" and type(handled.action) == "string" then
			return answer(handled)
		end
	end
	if not mare.ui.can_respond() then
		return answer({ action = "decline" })
	end
	if p.mode == "url" then
		local url = type(p.url) == "string" and p.url:match("^%s*(.-)%s*$") or ""
		local scheme = url:lower():match("^([a-z][a-z0-9+.-]*)://")
		if (scheme ~= "http" and scheme ~= "https") or url:find("[%c%s]") or not (mare.proc and mare.proc.open) then
			return answer({ action = "decline" })
		end
		local msg = type(p.message) == "string" and clean_meta(p.message):match("^%s*(.-)%s*$") or ""
		local body = msg ~= "" and (msg .. "\n\nURL: " .. url) or ("URL: " .. url)
		local i = mare.ui.select({
			title = ("MCP %s wants to open a URL"):format(e.name),
			body = body,
			items = { "Open URL", "Decline", "Cancel" },
			cancel = ev.cancel,
		})
		if i ~= 1 then
			return answer({ action = i == 2 and "decline" or "cancel" })
		end
		local ok_open, err_open = pcall(mare.proc.open, url)
		if not ok_open then
			mare.log("warn", ("mcp %s: failed to open elicitation URL %s: %s"):format(e.name, url, tostring(err_open)))
			return answer({ action = "decline" })
		end
		return answer({ action = "accept" })
	end
	local i = mare.ui.select({
		title = ("MCP %s asks for input"):format(e.name),
		body = clean_meta(tostring(p.message or "")),
		items = { "Answer", "Decline", "Cancel" },
		background = true,
	})
	if i ~= 1 then
		return answer({ action = i == 2 and "decline" or "cancel" })
	end
	local schema = type(p.requestedSchema) == "table" and p.requestedSchema or {}
	local props = type(schema.properties) == "table" and schema.properties or {}
	local names = {}
	for k in pairs(props) do
		names[#names + 1] = k
	end
	table.sort(names)
	local content = {}
	for _, k in ipairs(names) do
		local f = props[k]
		local ftitle = type(f.title) == "string" and clean_meta(f.title) or nil
		local fdesc = type(f.description) == "string" and clean_meta(f.description) or nil
		local title = ("%s%s"):format(ftitle or k, fdesc and (" — " .. fdesc) or "")
		local enum = f.enum or (type(f.items) == "table" and f.items.enum)
		if f.type == "boolean" then
			local j = mare.ui.select({ title = title, items = { "yes", "no" }, background = true })
			if not j then
				return answer({ action = "cancel" })
			end
			content[k] = j == 1
		elseif type(enum) == "table" then
			---@type mare.SelectItem[]
			local enum_items = {}
			for idx, v in ipairs(enum) do
				enum_items[idx] = tostring(v)
			end
			local j = mare.ui.select({ title = title, items = enum_items, background = true })
			if not j then
				return answer({ action = "cancel" })
			end
			content[k] = enum[j]
		else
			local v = mare.ui.input({
				title = title,
				placeholder = f.default and tostring(f.default) or "",
				background = true,
			})
			if v == nil then
				return answer({ action = "cancel" })
			end
			if f.type == "number" or f.type == "integer" then
				v = tonumber(v)
			end
			content[k] = v
		end
	end
	answer({ action = "accept", content = content })
end

return { elicit = elicit }
