-- webserver: host-level HTTP/WebSocket registry service.

return {
	name = "webserver",
	tags = { "minimal" },
	provide = { "webserver" },
	apply = function(ctx)
		local lib = require("mare_lib")
		local service = {}

		function service.get(_, _)
			return mare.webserver.get()
		end

		function service.list_routes(_, _)
			return { data = mare.webserver.list_routes() }
		end

		function service.list_assets(_, _)
			return { data = mare.webserver.list_assets() }
		end

		function service.list_panels(_, caller, params)
			local session_id = type(params) == "table" and params.session_id or nil
			local remote_admin = mare.contracts.is_remote_admin(caller)
			return { data = mare.webserver.list_panels(session_id, remote_admin, caller) }
		end

		---@param opts? { method?: string, handle?: fun(req: table): table }
		function service.register_route(_, caller, path, opts)
			local owner_name = lib.caller_name(caller)
			return lib.owned(
				caller,
				mare.webserver.register_route(owner_name, path, opts),
				"webserver route " .. tostring(path)
			)
		end

		---@param opts? { prefix?: string, index?: string, fallback?: string }
		function service.register_assets(_, caller, dir, opts)
			local owner_name = lib.caller_name(caller)
			return lib.owned(
				caller,
				mare.webserver.register_assets(owner_name, dir, opts),
				"webserver assets " .. tostring(dir)
			)
		end

		---@param params mare.PanelSpecV1
		function service.register_panel(_, caller, params)
			local owner_name = lib.caller_name(caller)
			local panel_id = type(params) == "table" and params.panel_id or ""
			return lib.owned(
				caller,
				mare.webserver.register_panel(owner_name, params),
				"webserver panel " .. tostring(panel_id)
			)
		end

		lib.service(ctx, "webserver", service)
	end,
}
