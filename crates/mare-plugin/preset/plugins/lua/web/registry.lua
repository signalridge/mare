-- Provider selection and lifetime follow dsh's web registry (MIT), independently implemented.
return function(ctx, cfg, svc)
	local registries = { search = {}, fetch = {} }
	local service = {}
	local function registry(kind)
		return assert(registries[kind], "web kind must be search or fetch")
	end
	local function available(entry, model)
		if not entry.active then
			return false
		end
		if not entry.available then
			return true
		end
		local ok, value = pcall(entry.available, model)
		return entry.active and ok and value == true
	end
	local function selection(kind, model)
		local entries = registry(kind)
		local configured = cfg[kind .. "_provider"]
		if cfg[kind] == false or (kind == "search" and cfg.web_search == "disabled") then
			return nil, "disabled"
		end
		if configured then
			local e = entries[configured]
			if not e then
				return nil, "configured_missing"
			end
			if not available(e, model) then
				return nil, "configured_unavailable"
			end
			return e
		end
		local found
		for _, entry in pairs(entries) do
			if available(entry, model) then
				if found then
					return nil, "ambiguous"
				end
				found = entry
			end
		end
		return found, found and nil or "unavailable"
	end
	local function register(kind, caller, backend)
		assert(
			type(backend) == "table" and type(backend.id) == "string" and backend.id:match("^[%w_.-]+$"),
			"web backend requires a valid id"
		)
		assert(type(backend[kind]) == "function", "web backend requires " .. kind)
		assert(backend.available == nil or type(backend.available) == "function", "available must be a function")
		local entries = registry(kind)
		assert(not entries[backend.id], "WEB_DUPLICATE_PROVIDER: " .. backend.id)
		local entry = {
			id = backend.id,
			available = backend.available,
			run = backend[kind],
			active = true,
			calls = {},
			unconfined = backend.unconfined == true,
		}
		entries[entry.id] = entry
		local function dispose()
			if not entry.active then
				return
			end
			entry.active = false
			entries[entry.id] = nil
			for token in pairs(entry.calls) do
				token:cancel()
			end
			ctx.bus:emit("web/providers-changed", { kind = kind, id = entry.id, action = "removed" })
		end
		dispose = require("mare_lib").owned(caller, dispose, "web " .. kind .. " " .. entry.id)
		entry.dispose = dispose
		ctx.bus:emit("web/providers-changed", { kind = kind, id = entry.id, action = "added" })
		return dispose
	end
	function service.register_search(_, caller, backend)
		return register("search", caller, backend)
	end
	function service.register_fetch(_, caller, backend)
		return register("fetch", caller, backend)
	end
	function service.providers(_, _, kind, model)
		local out = mare.json.array({})
		for _, e in pairs(registry(kind)) do
			out[#out + 1] = { id = e.id, available = available(e, model), unconfined = e.unconfined }
		end
		table.sort(out, function(a, b)
			return a.id < b.id
		end)
		return out
	end
	function service.selection(_, _, kind, model)
		local e, reason = selection(kind, model)
		return e and { id = e.id } or { reason = reason }
	end
	local function run(kind, request, tctx)
		assert(
			type(request) == "table" and type(tctx) == "table" and tctx.cancel,
			"web call requires request and tool context"
		)
		if kind == "fetch" then
			assert(type(request.url) == "string" and request.url:match("%S"), "web fetch requires a nonblank url")
		else
			assert(
				type(request.queries) == "table" and #request.queries > 0 and #request.queries <= cfg.search_max_queries,
				"web search exceeds configured query limit"
			)
			local count = 0
			for key, query in pairs(request.queries) do
				assert(
					type(key) == "number" and key % 1 == 0 and key >= 1 and key <= #request.queries,
					"queries must be an array"
				)
				assert(type(query) == "string" and query:match("%S"), "queries must be nonblank strings")
				count = count + 1
			end
			assert(count == #request.queries, "queries must be a dense array")
		end
		local current_model = tctx.model or (svc.llm and svc.llm:current())
		local e, reason = selection(kind, current_model)
		assert(e, "WEB_PROVIDER_" .. tostring(reason):upper())
		assert(e.active, "WEB_PROVIDER_REMOVED: " .. e.id)
		if e.unconfined then
			-- an unconfined backend (e.g. an RPC callback) escapes the active sandbox: refuse it there
			local ok, err = pcall(mare.exec.refuse_unconfinable, "web provider " .. e.id)
			assert(ok, "WEB_UNCONFINED_DENIED: " .. tostring(err))
		end
		local token = tctx.cancel:child()
		assert(not token:is_cancelled(), "WEB_ABORTED")
		local call = {}
		for key, value in pairs(tctx) do
			call[key] = value
		end
		call.cancel = token
		call.model = current_model
		local input = require("mare_lib").copy_deep(request)
		if kind == "search" then
			input.mode = cfg.web_search
			input.options = {
				context_size = cfg.context_size,
				allowed_domains = cfg.allowed_domains,
				blocked_domains = cfg.blocked_domains,
				location = cfg.location,
				max_uses = cfg.native_max_uses,
				version = cfg.native_version,
			}
		end
		e.calls[token] = true
		local ok, result = pcall(function()
			local winner, value = mare.task.select(function()
				assert(e.active, "WEB_PROVIDER_REMOVED: " .. e.id)
				assert(not token:is_cancelled(), "WEB_ABORTED")
				if kind == "search" then
					return require("web.search")(e.run, input, call, cfg.search_max_results)
				end
				return e.run(input, call)
			end, function()
				token:wait()
			end)
			if not e.active then
				error("WEB_PROVIDER_REMOVED: " .. e.id)
			end
			if winner ~= 1 or token:is_cancelled() then
				error("WEB_ABORTED")
			end
			assert(type(value) == "table", "WEB_INVALID_RESULT: expected table")
			return value
		end)
		e.calls[token] = nil
		if not e.active then
			error("WEB_PROVIDER_REMOVED: " .. e.id)
		end
		if not ok then
			error(result, 0)
		end
		return result
	end
	function service.search(_, _, request, tctx)
		return run("search", request, tctx)
	end
	function service.fetch(_, _, request, tctx)
		return run("fetch", request, tctx)
	end
	ctx:effect(function()
		return function()
			local disposers = {}
			for _, entries in pairs(registries) do
				for _, entry in pairs(entries) do
					disposers[#disposers + 1] = entry.dispose
				end
			end
			for _, dispose in ipairs(disposers) do
				dispose()
			end
		end
	end, "cleanup")
	return service
end
