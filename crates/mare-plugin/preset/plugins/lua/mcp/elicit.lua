-- mcp.elicit: elicitation requests as a UI form (headless declines);
-- part of the `mcp` plugin (plugins/mcp.lua), loaded at the start of its apply.
-- ---- elicitation: a form in the UI; headless always declines --

local function clean_meta(s)
	if type(s) ~= "string" or s == "" then
		return s
	end
	return mare.text.strip_invisible(s)
end

---@param ev {id?: any, params?: table, property_order?: string[], cancel?: mare.Token}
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
	local function notify_cancelled(reason)
		if reason == "unavailable" or not mare.ui.connected() then
			return
		end
		if ev.cancel and ev.cancel:is_cancelled() then
			return
		end
		mare.ui.notify(("Cancelled %s input request"):format(e.name), "info")
	end
	if p.mode == "url" then
		local url = type(p.url) == "string" and p.url:match("^%s*(.-)%s*$") or ""
		local scheme = url:lower():match("^([a-z][a-z0-9+.-]*)://")
		if (scheme ~= "http" and scheme ~= "https") or url:find("[%c%s]") then
			return answer({ action = "decline" })
		end
		local msg = type(p.message) == "string" and clean_meta(p.message):match("^%s*(.-)%s*$") or ""
		local body = msg ~= "" and (msg .. "\n\nURL: " .. url) or ("URL: " .. url)
		local i, ierr = mare.ui.select({
			title = ("MCP %s wants to open a URL"):format(e.name),
			body = body,
			items = { "Open URL", "Decline", "Cancel" },
			allow_search = false,
			cancel = ev.cancel,
		})
		if i ~= 1 then
			if not i then
				notify_cancelled(ierr)
			end
			return answer({ action = i == 2 and "decline" or "cancel" })
		end
		local ok_open, err_open = pcall(mare.proc.open, url)
		if not ok_open then
			mare.log("warn", ("mcp %s: failed to open elicitation URL %s: %s"):format(e.name, url, tostring(err_open)))
			return answer({ action = "decline" })
		end
		return answer({ action = "accept" })
	end
	local i, ierr = mare.ui.select({
		title = ("MCP %s asks for input"):format(e.name),
		body = clean_meta(tostring(p.message or "")),
		items = { "Answer", "Decline", "Cancel" },
		allow_search = false,
		background = true,
	})
	if i ~= 1 then
		if not i then
			notify_cancelled(ierr)
		end
		return answer({ action = i == 2 and "decline" or "cancel" })
	end
	local schema = type(p.requestedSchema) == "table" and p.requestedSchema or {}
	local props = type(schema.properties) == "table" and schema.properties or {}
	local names, seen = {}, {}
	local order_hint = type(ev.property_order) == "table" and ev.property_order
		or (type(schema["x-mare-order"]) == "table" and schema["x-mare-order"])
		or nil
	if order_hint then
		for _, k in ipairs(order_hint) do
			if type(k) == "string" and props[k] ~= nil and not seen[k] then
				seen[k] = true
				names[#names + 1] = k
			end
		end
	end
	local rest = {}
	for k in pairs(props) do
		if not seen[k] then
			rest[#rest + 1] = k
		end
	end
	table.sort(rest)
	for _, k in ipairs(rest) do
		names[#names + 1] = k
	end
	local content = {}
	for idx, k in ipairs(names) do
		local f = props[k]
		local ftitle = type(f.title) == "string" and clean_meta(f.title) or nil
		local fdesc = type(f.description) == "string" and clean_meta(f.description) or nil
		local step_tag = #names > 1 and (" (%d/%d)"):format(idx, #names) or ""
		local title = ("%s%s%s"):format(ftitle or k, step_tag, fdesc and (" — " .. fdesc) or "")
		local enum = f.enum or (type(f.items) == "table" and f.items.enum)
		if f.type == "boolean" then
			local j, jerr = mare.ui.select({
				title = title,
				items = { "yes", "no" },
				allow_search = false,
				background = true,
			})
			if not j then
				notify_cancelled(jerr)
				return answer({ action = "cancel" })
			end
			content[k] = j == 1
		elseif type(enum) == "table" then
			---@type string[]
			local enum_items = {}
			for eidx, v in ipairs(enum) do
				enum_items[eidx] = tostring(v)
			end
			local j, jerr = mare.ui.select({
				title = title,
				items = enum_items,
				allow_search = #enum_items > 3 and nil or false,
				background = true,
			})
			if not j then
				notify_cancelled(jerr)
				return answer({ action = "cancel" })
			end
			content[k] = enum[j]
		else
			local placeholder = f.default ~= nil and tostring(f.default)
				or fdesc
				or ((f.type == "integer" or f.type == "number") and ("Enter a " .. f.type))
				or (f.format and ("Enter " .. f.format))
				or "Enter value (Enter to submit, Esc to cancel)"
			local v, verr = mare.ui.input({
				title = title,
				placeholder = placeholder,
				background = true,
			})
			if v == nil then
				notify_cancelled(verr)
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
