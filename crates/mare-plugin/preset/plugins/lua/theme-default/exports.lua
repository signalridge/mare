-- The provider owns its JSON adaptation. The host only sees ordinary service exports.
return function()
	local function object(properties, required)
		return {
			type = "object",
			properties = properties or {},
			required = mare.json.array(required or {}),
			additionalProperties = false,
		}
	end
	local string_value, boolean_value = { type = "string" }, { type = "boolean" }
	local style = object({
		fg = string_value,
		bg = string_value,
		bold = boolean_value,
		dim = boolean_value,
		italic = boolean_value,
		underline = boolean_value,
		strike = boolean_value,
		reverse = boolean_value,
	})
	local styles = { type = "object", additionalProperties = style }
	local variant = object({
		base = { type = "string", enum = mare.json.array({ "dark", "light" }) },
		palette = { type = "object", additionalProperties = string_value },
		styles = styles,
		syntax = string_value,
	})
	local definition = object({
		name = string_value,
		label = string_value,
		base = variant.properties.base,
		palette = variant.properties.palette,
		styles = styles,
		syntax = string_value,
		icons = { type = "object", additionalProperties = string_value },
		variants = object({ dark = variant, light = variant }, { "dark", "light" }),
	}, { "name" })
	local snapshot = { type = "object" }
	local function method(parameters, result, handler)
		return { parameters = parameters, result = result, handler = handler }
	end
	return {
		list = method(object(), { type = "array", items = { type = "object" } }, function(service)
			return service.list()
		end),
		inspect = method(object(), { type = "array", items = { type = "object" } }, function(service)
			return service.inspect()
		end),
		get = method(object(), snapshot, function(service)
			return service.get()
		end),
		select = method(
			object({ name = string_value, save = boolean_value }, { "name" }),
			snapshot,
			function(service, caller, arguments)
				return service.select(service, caller, arguments.name, { save = arguments.save })
			end
		),
		preview = method(object({ name = string_value }, { "name" }), snapshot, function(service, caller, arguments)
			return service.preview(service, caller, arguments.name)
		end),
		cancel_preview = method(object(), snapshot, function(service, caller)
			return service.cancel_preview(service, caller)
		end),
		register = method(
			object({ definition = definition }, { "definition" }),
			snapshot,
			function(service, caller, arguments)
				service.register(service, caller, arguments.definition)
				return service.get()
			end
		),
		unregister = method(
			object({ name = string_value }, { "name" }),
			boolean_value,
			function(service, caller, arguments)
				return service.unregister(service, caller, arguments.name)
			end
		),
		override = method(
			object({ id = string_value, styles = styles }, { "id", "styles" }),
			snapshot,
			function(service, caller, arguments)
				service.override(service, caller, arguments.id, arguments.styles)
				return service.get()
			end
		),
		reset = method(object({ id = string_value }, { "id" }), boolean_value, function(service, caller, arguments)
			return service.reset(service, caller, arguments.id)
		end),
	}
end
