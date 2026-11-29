return function(llm, name, entry)
	local envs = (type(entry.api_key_env) == "string" and entry.api_key_env ~= "") and { entry.api_key_env } or {}
	local cfg_has_key = type(((mare.config.providers or {})[name] or {}).api_key) ~= "nil"
	local raw_key = not cfg_has_key and type(entry.api_key) == "string" and entry.api_key ~= "" and entry.api_key or nil

	local function live_entry()
		local eff = llm:provider_config(name)
		if type(eff) == "table" and next(eff) ~= nil then
			return eff
		end
		return entry
	end

	local function api_key(eff, respect_no_key)
		if respect_no_key and eff and eff.no_key then
			return nil
		end
		return raw_key or llm:api_key(name, envs)
	end

	local function missing_key_error(eff)
		return {
			message = ("%s is not configured: run /login %s or set %s"):format(
				name,
				name,
				eff.api_key_env or "an API key"
			),
			retryable = false,
		}
	end

	local function is_configured()
		return entry.no_key or raw_key ~= nil or llm:has_api_key(name, envs)
	end

	local function catalog_scope()
		if live_entry().no_key then
			return "no_key"
		end
		return raw_key ~= nil and ("api_key:" .. mare.crypto.sha256(raw_key)) or nil
	end

	local login = not entry.no_key
			and {
				methods = { "api_key" },
				run = function(lio)
					llm:login_api_key(name, nil, lio)
				end,
			}
		or nil

	return {
		envs = envs,
		raw_key = raw_key,
		live_entry = live_entry,
		api_key = api_key,
		missing_key_error = missing_key_error,
		login = login,
		login_label = "API key",
		is_configured = is_configured,
		catalog_scope = catalog_scope,
	}
end
