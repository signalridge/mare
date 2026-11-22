-- llm.validate: declaration validation for providers, wires, and user config `providers.<id>` entries.
local M = {}

local function check_kind(v, kind)
	if kind == "nonempty_string" then
		return type(v) == "string" and v ~= "", "a non-empty string"
	elseif kind == "string" then
		return type(v) == "string", "a string"
	elseif kind == "positive_number" then
		return type(v) == "number" and v > 0, "a positive number"
	elseif kind == "boolean" then
		return type(v) == "boolean", "a boolean"
	elseif kind == "function" then
		return type(v) == "function", "a function"
	elseif kind == "table" then
		return type(v) == "table", "a table"
	elseif kind == "function_or_table" then
		return type(v) == "function" or type(v) == "table", "a function or table"
	elseif kind == "function_or_string" then
		return type(v) == "function" or type(v) == "string", "a function or string"
	elseif kind == "string_or_boolean" then
		return type(v) == "string" or type(v) == "boolean", "a string or boolean"
	elseif kind == "string_array" then
		if type(v) ~= "table" then
			return false, "an array of strings"
		end
		local n = #v
		for k, item in pairs(v) do
			if math.type(k) ~= "integer" or k < 1 or k > n or type(item) ~= "string" or item == "" then
				return false, "an array of non-empty strings"
			end
		end
		return true
	end
	return true
end

local PROVIDER_FIELDS = {
	provider = "nonempty_string",
	label = "string",
	default_model = "string",
	default_context = "positive_number",
	default_max_output = "positive_number",
	default_reasoning = "boolean",
	defer_loading = "boolean",
	no_key = "boolean",
	models = "table",
	stream = "function",
	wire = "nonempty_string",
	endpoint = "function",
	warm_url = "function",
	login = "function_or_table",
	login_label = "string",
	auth_keys = "string_array",
	oauth_key = "nonempty_string",
	oauth_label = "string",
	revoke = "function",
	auth_mode = "function_or_string",
	catalog_target = "function",
	catalog_scope = "function",
	catalog = "function",
	list_models = "function",
	on_unauthorized = "function",
	is_configured = "function",
	prepare = "function",
	compact = "function",
	tool_id_policy = "table",
	route = "nonempty_string",
	routes = "table",
	model_routes = "table",
	models_dev_routes = "boolean",
	unavailable_for = "function",
	errors = "table",
	aliases = "table",
	model_defaults = "table",
	hosted_tools = "table",
	models_dev = "string_or_boolean",
	replace = "boolean",
}

local MODEL_FIELDS = {
	model_id = "nonempty_string",
	name = "string",
	route = "nonempty_string",
	protocol = "string",
	edit_tool = "string",
	verbosity = "string",
	context_window = "positive_number",
	context_window_measured = "boolean",
	max_output = "positive_number",
	reasoning = "boolean",
	reasoning_summary = "boolean",
	images = "boolean",
	hidden = "boolean",
	adaptive = "boolean",
	thinking_level = "boolean",
	defer_loading = "boolean",
	replay_unsigned_thinking = "boolean",
	reasoning_default = "boolean",
	max_output_default = "boolean",
	efforts = "string_array",
	cost = "table",
	truncation = "table",
	input = "table",
	params = "table",
	effort_map = "table",
	unavailable = "string_or_boolean",
}

local WIRE_FIELDS = {
	name = "nonempty_string",
	route = "string",
	path = "string",
	auth = "string_array",
	config = "table",
	errors = "table",
	encode = "function",
	decoder = "function",
	finalize = "function",
	error = "function",
	retry = "function",
}

local function check_fields(tbl, schema, scope)
	for field, kind in pairs(schema) do
		local val = tbl[field]
		if val ~= nil then
			local ok, expected = check_kind(val, kind)
			if not ok then
				return false, field, ("expected %s for field `%s`, got %s"):format(expected, field, type(val)), scope
			end
		end
	end
	return true
end

local function is_plain_map(tbl)
	return type(tbl) == "table" and (#tbl == 0 or next(tbl, #tbl) ~= nil)
end

local function validate_models(models, pname)
	local n = #models
	for k in pairs(models) do
		if math.type(k) ~= "integer" or k < 1 or k > n then
			return false, "models", ("provider %q: field `models` must be a list of model tables"):format(pname)
		end
	end
	for i = 1, n do
		local m = models[i]
		if type(m) ~= "table" or (#m > 0) then
			return false,
				("models[%d]"):format(i),
				("provider %q: field `models[%d]` must be a model table"):format(pname, i)
		end
		if type(m.model_id) ~= "string" or m.model_id == "" then
			return false,
				("models[%d].model_id"):format(i),
				("provider %q: field `models[%d].model_id` must be a non-empty string"):format(pname, i)
		end
		local ok, field, why = check_fields(m, MODEL_FIELDS)
		if not ok then
			return false,
				("models[%d].%s"):format(i, field),
				("provider %q (%s): %s"):format(pname, ("models[%d]"):format(i), why)
		end
		if m.id ~= nil then
			return false,
				("models[%d].id"):format(i),
				("provider %q: model field `id` was renamed to `model_id`"):format(pname)
		end
		if m.vision ~= nil then
			return false,
				("models[%d].vision"):format(i),
				("provider %q: model field `vision` was replaced by `images`"):format(pname)
		end
		if type(m.cost) == "table" then
			for _, ck in ipairs({ "input", "output", "cache_read", "cache_write" }) do
				if m.cost[ck] ~= nil and type(m.cost[ck]) ~= "number" then
					return false,
						("models[%d].cost.%s"):format(i, ck),
						("provider %q: field `models[%d].cost.%s` must be a number"):format(pname, i, ck)
				end
			end
		end
	end
	return true
end

--- Validate a provider declaration passed to `llm:register_provider`.
--- Returns `ok, key, reason, unknown_fields`.
---@param p unknown
---@param existing_providers? table<string, table>
---@return boolean, string, string, string[]|nil
function M.provider(p, existing_providers)
	if not is_plain_map(p) then
		return false,
			"provider:unnamed",
			("provider `<unnamed>`: field `<root>` — expected a provider table, got %s"):format(type(p))
	end
	if type(p.provider) ~= "string" or p.provider == "" then
		return false, "provider:unnamed", "provider `<unnamed>`: field `provider` — must be a non-empty string"
	end
	local pname = p.provider
	if existing_providers and existing_providers[pname] ~= nil and p.replace ~= true then
		return false,
			"provider:" .. pname,
			("provider %q: field `provider` — duplicate provider name (keeping first declaration)"):format(pname)
	end
	local ok, field, why = check_fields(p, PROVIDER_FIELDS)
	if not ok then
		return false, "provider:" .. pname, ("provider %q: field `%s` — %s"):format(pname, field, why)
	end
	if p.models ~= nil then
		local mok, mfield, mwhy = validate_models(p.models, pname)
		if not mok then
			return false, "provider:" .. pname, mwhy .. (" (field `%s`)"):format(mfield)
		end
	end
	local unknown = {}
	for k in pairs(p) do
		if PROVIDER_FIELDS[k] == nil then
			unknown[#unknown + 1] = tostring(k)
		end
	end
	table.sort(unknown)
	return true, "", "", unknown
end

--- Normalize a service caller to a defined external plugin name, else `nil` (host/eval/RPC/self).
---@param caller table|nil
---@param service_ctx table|nil
---@param name string|nil
---@return string|nil
function M.plugin_caller(caller, service_ctx, name)
	if caller == nil or (service_ctx ~= nil and rawequal(caller, service_ctx)) then
		return nil
	end
	if type(name) ~= "string" or name == "" or name == "root" or name == "<root>" then
		return nil
	end
	if mare.plugins and mare.plugins.status and not mare.plugins.status(name).defined then
		return nil
	end
	return name
end

--- Report a declaration problem on `plugin` when `mare.plugins.report_problem` is installed.
---@param plugin string|nil
---@param key string
---@param message string
function M.report_problem(plugin, key, message)
	if plugin and mare.plugins and mare.plugins.report_problem then
		mare.plugins.report_problem(plugin, key, message)
	end
end

--- Clear a declaration problem on `plugin` when `mare.plugins.clear_problem` is installed.
---@param plugin string|nil
---@param key string
function M.clear_problem(plugin, key)
	if plugin and mare.plugins and mare.plugins.clear_problem then
		mare.plugins.clear_problem(plugin, key)
	end
end

--- Whether `caller_plugin` declared provider `pname` in its definition `providers = { ... }`
--- or via user config (`mare.config.providers` / `endpoints`).
function M.is_declared_provider(caller_plugin, pname)
	if mare.config and type(mare.config.providers) == "table" and type(mare.config.providers[pname]) == "table" then
		return true
	end
	if mare.config and type(mare.config.plugins) == "table" then
		local eps = type(mare.config.plugins[caller_plugin]) == "table" and mare.config.plugins[caller_plugin].endpoints
		if type(eps) == "table" and type(eps[pname]) == "table" then
			return true
		end
	end
	if not (mare.plugins and mare.plugins.status) then
		return true
	end
	local st = mare.plugins.status(caller_plugin)
	for _, declared_name in ipairs((st and st.providers) or {}) do
		if declared_name == pname then
			return true
		end
	end
	return false
end

--- Validate a wire spec passed to `llm:register_wire`.
--- Returns `ok, key, message`.
---@param name unknown
---@param spec table
---@return boolean, string, string
function M.wire(name, spec)
	if type(name) ~= "string" or name == "" then
		return false, "wire:unnamed", "register_wire needs a wire name"
	end
	local key = "wire:" .. name
	if type(spec) ~= "table" then
		return false, key, ("register_wire(%s): spec must be a table"):format(name)
	end
	if type(spec.encode) ~= "function" then
		return false, key, ("register_wire(%s) needs spec.encode"):format(name)
	end
	if type(spec.decoder) ~= "function" then
		return false, key, ("register_wire(%s) needs spec.decoder"):format(name)
	end
	local ok, field, why = check_fields(spec, WIRE_FIELDS)
	if not ok then
		return false, key, ("register_wire(%s): field `%s` — %s"):format(name, field, why)
	end
	return true, key, ""
end

local API_TO_ROUTE = {
	chat = "chat",
	responses = "responses",
	anthropic = "anthropic",
	google = "google",
}

--- Convert a user config `providers.<id>` table into a validated `mare.Provider` declaration.
--- Optional `opts` supplies runtime hooks (`stream`, `endpoint`, `login`, `is_configured`, `list_models`, etc.).
function M.provider_from_config(id, pc, opts)
	if type(id) ~= "string" or id == "" then
		return nil, "provider config entry needs a non-empty provider id"
	end
	if not is_plain_map(pc) then
		return nil, ("provider %q config must be a table"):format(id)
	end
	opts = opts or {}
	local base_url = pc.base_url or opts.base_url
	if type(base_url) ~= "string" or base_url == "" then
		return nil, ("provider %q config needs a non-empty `base_url` string"):format(id)
	end
	local api = pc.api or pc.wire_api or pc.route or opts.route or "chat"
	if type(api) ~= "string" or api == "" then
		return nil, ("provider %q config field `api`/`wire_api` must be a non-empty string"):format(id)
	end
	local route = API_TO_ROUTE[api] or api
	local wire = pc.wire or opts.wire
	local models_copy
	if pc.models ~= nil then
		if type(pc.models) ~= "table" then
			return nil, ("provider %q config field `models` must be an array of model tables"):format(id)
		end
		models_copy = {}
		-- Preserve `[providers.<id>]` mare.toml user-config compatibility where model entries still use `id`.
		for i, m in ipairs(pc.models) do
			if type(m) == "table" and m.model_id == nil and m.id ~= nil then
				local copy = table.copy(m)
				copy.model_id = copy.id
				copy.id = nil
				models_copy[i] = copy
			else
				models_copy[i] = m
			end
		end
	elseif opts.models ~= nil then
		models_copy = opts.models
	else
		models_copy = {}
	end

	local default_reasoning
	if pc.default_reasoning ~= nil then
		default_reasoning = pc.default_reasoning
	elseif pc.reasoning ~= nil then
		default_reasoning = pc.reasoning ~= false
	else
		default_reasoning = opts.default_reasoning
	end

	local decl = {
		provider = id,
		label = pc.label or opts.label or id,
		route = route,
		wire = wire,
		routes = pc.routes or opts.routes,
		model_routes = pc.model_routes or opts.model_routes,
		models_dev_routes = pc.models_dev_routes ~= nil and pc.models_dev_routes or opts.models_dev_routes,
		default_model = pc.default_model or opts.default_model,
		default_context = pc.default_context or opts.default_context or 128000,
		default_max_output = pc.default_max_output or opts.default_max_output or 16384,
		default_reasoning = default_reasoning,
		no_key = pc.no_key ~= nil and pc.no_key or opts.no_key,
		login_label = pc.login_label or opts.login_label,
		models_dev = pc.models_dev ~= nil and pc.models_dev or opts.models_dev,
		tool_id_policy = pc.tool_id_policy or opts.tool_id_policy,
		errors = pc.errors or opts.errors,
		aliases = pc.aliases or opts.aliases,
		model_defaults = pc.model_defaults or opts.model_defaults,
		hosted_tools = pc.hosted_tools or opts.hosted_tools,
		models = models_copy,
		stream = opts.stream,
		endpoint = opts.endpoint,
		warm_url = opts.warm_url,
		login = opts.login,
		is_configured = opts.is_configured,
		catalog_target = opts.catalog_target,
		catalog_scope = opts.catalog_scope,
		catalog = opts.catalog,
		list_models = opts.list_models,
		on_unauthorized = opts.on_unauthorized,
		prepare = opts.prepare,
		compact = opts.compact,
		unavailable_for = opts.unavailable_for,
	}
	local ok, _, reason = M.provider(decl)
	if not ok then
		return nil, reason
	end
	return decl
end

return M
