-- llm: why a provider that isn't registered is unavailable, when a provider plugin failed
-- (SPEC §3.3). Loaded only when a model's provider is missing and some plugin failed (SPEC
-- §3.2.1: entry layer + lua/). Runs in the llm plugin's env.
--
-- provider_failure(name) -> reason | nil: `provider-<name>` when that plugin failed, otherwise
-- every failed `provider-*` plugin (one plugin may register several providers); nil when no
-- provider plugin failed.
return function(name)
	local exact, any = nil, {}
	for _, f in ipairs(mare._plugin_failures()) do
		if f.plugin == "provider-" .. name then
			exact = f
		elseif f.plugin:sub(1, 9) == "provider-" then
			any[#any + 1] = f
		end
	end
	local list = exact and { exact } or any
	if #list == 0 then
		return nil
	end
	local parts = {}
	for _, f in ipairs(list) do
		parts[#parts + 1] = f.summary
	end
	return ("provider %s is unavailable: %s — fix it and /reload"):format(name, table.concat(parts, "; "))
end
