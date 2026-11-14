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
	local string_value = { type = "string" }
	local boolean_value = { type = "boolean" }
	local scope_value = { type = "string", enum = mare.json.array({ "session", "global" }) }
	local any_object = { type = "object" }
	local function method(parameters, result, handler)
		return { parameters = parameters, result = result, handler = handler }
	end

	return {
		capabilities = method(object({ ref = string_value }), any_object, function(service, caller, arguments)
			local cap, err = service.capabilities(service, caller, arguments.ref)
			if not cap then
				error(err or "unknown model", 0)
			end
			return cap
		end),
		set_model = method(
			object({ ref = string_value, scope = scope_value }, { "ref" }),
			any_object,
			function(service, caller, arguments)
				local scope = arguments.scope or "global"
				local m = service.set_model(service, caller, arguments.ref, { scope = scope })
				return {
					ref = m.ref,
					id = m.id,
					provider = m.provider,
					name = m.name,
					scope = scope,
				}
			end
		),
		set_effort = method(
			object({
				effort = string_value,
				scope = scope_value,
				override_scope = string_value,
				also_global = boolean_value,
			}, { "effort" }),
			any_object,
			function(service, caller, arguments)
				local scope = arguments.scope or "global"
				service.set_effort(service, caller, arguments.effort, {
					persistence = scope,
					scope = arguments.override_scope,
					also_global = arguments.also_global,
				})
				return {
					effort = service.effort(service, caller),
					global_effort = service.global_effort(service, caller),
					scope = scope,
					active_scope = service.active_scope(service, caller),
				}
			end
		),
		auth_status = method(object({ provider = string_value }), any_object, function(service, caller, arguments)
			return service.auth_status(service, caller, arguments.provider)
		end),
		auth_login = method(
			object({
				provider = string_value,
				method = { type = "string", enum = mare.json.array({ "chatgpt", "device", "api_key", "auto" }) },
				key = string_value,
			}, { "provider" }),
			any_object,
			function(service, caller, arguments)
				if arguments.key == nil and mare.mode == "rpc" and not mare.ui.connected() then
					error("interactive auth_login requires capabilities.ui or an explicit key", 0)
				end
				service.login(service, caller, arguments.provider, {
					method = arguments.method,
					key = arguments.key,
				})
				local st = service.auth_status(service, caller, arguments.provider)
				return {
					ok = true,
					provider = arguments.provider,
					status = st.providers and st.providers[1] or nil,
				}
			end
		),
		auth_logout = method(
			object({ provider = string_value }, { "provider" }),
			any_object,
			function(service, caller, arguments)
				local res = service.logout(service, caller, arguments.provider)
				return {
					removed = mare.json.array(res.removed or {}),
					warnings = mare.json.array(res.warnings or {}),
					kept = mare.json.array(res.kept or {}),
				}
			end
		),
	}
end
