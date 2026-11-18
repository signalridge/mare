-- llm: why a provider that isn't registered is unavailable, when a provider plugin failed or is
-- disabled (SPEC §3.3). Loaded only when a model's provider is missing (SPEC §3.2.1: entry
-- layer + lua/). Runs in the llm plugin's env.
--
-- provider_failure(name) -> reason | nil: blames the failed plugin that declares provider
-- `name` — `provider-<name>`, or a plugin that registers several providers under names of its
-- own (below) — and nobody else. nil when no failed plugin declares it: the model reference is
-- then simply unknown (a misspelled provider), not "unavailable".
--
-- A failed plugin registered nothing, so the names it would have registered come from what it
-- reads: provider-openai-compat registers one provider per endpoint (its built-in endpoints, the
-- `endpoints` of its plugin config, and `mare.config.providers` entries speaking Chat Completions);
-- provider-openai registers openai and the `wire_api = "responses"` entries (opencode-go is
-- provider-opencode-go's, matched by its name). The
-- built-in lists are checked against the plugins' own defaults by a test.
local M = {}

-- the endpoints provider-openai-compat ships (its `config.endpoints` defaults)
M.COMPAT_BUILTIN = { "deepseek", "kimi", "openrouter", "ollama" }
-- the names provider-openai registers on its own
M.OPENAI_BUILTIN = { "openai" }
-- provider names owned by other plugins: never a Chat Completions / Responses endpoint
local OTHER_BUILTIN = { anthropic = true, google = true, faux = true, ["opencode-go"] = true }

local function listed(list, name)
	for _, n in ipairs(list) do
		if n == name then
			return true
		end
	end
	return false
end

local function plugin_config(plugin)
	local plugins = mare.config and mare.config.plugins
	return type(plugins) == "table" and type(plugins[plugin]) == "table" and plugins[plugin] or {}
end

--- `mare.config.providers.<name>` entries: { base_url, wire_api = "chat" (default) | "responses" }
local function declared_endpoint(name, wire)
	local pc = mare.config and mare.config.providers and mare.config.providers[name]
	return type(pc) == "table"
		and type(pc.base_url) == "string"
		and (pc.wire_api or "chat") == wire
		and not OTHER_BUILTIN[name]
		and not listed(M.OPENAI_BUILTIN, name)
end

--- does the failed plugin `plugin` declare provider `name`?
function M.declares(plugin, name)
	if plugin == "provider-" .. name then
		return true
	end
	if mare.plugins and mare.plugins.declaring then
		for _, p in ipairs(mare.plugins.declaring("providers", name)) do
			if p == plugin then
				return true
			end
		end
	end
	if plugin == "provider-openai-compat" then
		local eps = plugin_config(plugin).endpoints
		return listed(M.COMPAT_BUILTIN, name)
			or (type(eps) == "table" and type(eps[name]) == "table")
			or declared_endpoint(name, "chat")
	elseif plugin == "provider-openai" then
		return listed(M.OPENAI_BUILTIN, name) or declared_endpoint(name, "responses")
	end
	return false
end

--- disabled(name) -> reason | nil: provider `name` is missing because the plugin that declares
--- it is turned off (`enabled = false`; `plugins.preset = "minimal"` keeps
--- every built-in provider). The same rule as a failed one: the model stays selected and its
--- prompts are refused, never a silent switch to another provider (Codex
--- core/src/session/mod.rs:1322-1340 keeps a session's model; Kimi provider-manager.ts:96-104
--- refuses a model whose provider isn't there).
function M.disabled(name)
	if not mare.plugins then
		return nil
	end
	local seen = {}
	local candidates = { "provider-" .. name, "provider-openai-compat", "provider-openai" }
	if mare.plugins.declaring then
		for _, p in ipairs(mare.plugins.declaring("providers", name)) do
			candidates[#candidates + 1] = p
		end
	end
	for _, plugin in ipairs(candidates) do
		if not seen[plugin] then
			seen[plugin] = true
			if mare.plugins.status(plugin).disabled and M.declares(plugin, name) then
				return ("provider %s is disabled (plugin %s) — enable it or pick another model with /model"):format(
					name,
					plugin
				)
			end
		end
	end
	return nil
end

setmetatable(M, {
	__call = function(_, name)
		local list = {}
		for _, f in ipairs(mare.plugins.failures()) do
			if (f.plugin:sub(1, 9) == "provider-" or M.declares(f.plugin, name)) and M.declares(f.plugin, name) then
				list[#list + 1] = f
			end
		end
		if #list == 0 then
			return nil
		end
		local parts = {}
		for _, f in ipairs(list) do
			parts[#parts + 1] = f.summary
		end
		return ("provider %s is unavailable: %s — fix it and /reload"):format(name, table.concat(parts, "; "))
	end,
})

return M
