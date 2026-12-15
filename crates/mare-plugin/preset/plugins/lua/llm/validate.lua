-- llm.validate: declaration validation for providers, wires, and user config `providers.<id>` entries.
local M = {}

local NONEMPTY_STRING = { type = "string", minLength = 1 }
local STRING = { type = "string" }
local POS_NUMBER = { type = "number", exclusiveMinimum = 0 }
local NONNEG_NUMBER = { type = "number", minimum = 0 }
local POS_INTEGER = { type = "integer", minimum = 1 }
local BOOLEAN = { type = "boolean" }
local TABLE = { type = "object", additionalProperties = true }
local STRING_OR_BOOL = { oneOf = { STRING, BOOLEAN } }
local NONEMPTY_STR_ARRAY = { type = "array", items = NONEMPTY_STRING }
local TOOL_UPDATE = {
	oneOf = {
		{ type = "string", enum = { "addition_only" } },
		{ type = "boolean", enum = { false } },
	},
}
local ANY = {}

local COST_SCHEMA = {
	type = "object",
	additionalProperties = true,
	properties = {
		input = { type = "number" },
		output = { type = "number" },
		cache_read = { type = "number" },
		cache_write = { type = "number" },
	},
}

local LOGIN_SCHEMA = {
	type = "object",
	additionalProperties = false,
	required = { "methods" },
	properties = {
		methods = {
			type = "array",
			minItems = 1,
			items = { type = "string", enum = { "oauth", "device", "api_key" } },
		},
	},
}

local ESTIMATE_HINTS_SCHEMA = {
	type = "object",
	additionalProperties = false,
	properties = {
		image_types = NONEMPTY_STR_ARRAY,
		image_mime_keys = NONEMPTY_STR_ARRAY,
		capped_fields = {
			type = "object",
			additionalProperties = { type = "integer", minimum = 0 },
		},
	},
}

local SHARED_PROVIDER_PROPS = {
	provider = NONEMPTY_STRING,
	label = STRING,
	default_model = STRING,
	default_context = POS_NUMBER,
	default_max_output = POS_NUMBER,
	default_reasoning = BOOLEAN,
	tool_update = TOOL_UPDATE,
	no_key = BOOLEAN,
	wire = NONEMPTY_STRING,
	route = NONEMPTY_STRING,
	routes = TABLE,
	model_routes = TABLE,
	models_dev_routes = BOOLEAN,
	aliases = TABLE,
	model_defaults = TABLE,
	hosted_tools = TABLE,
	models_dev = STRING_OR_BOOL,
	reasoning_toggle_off = BOOLEAN,
	key_prefixes = NONEMPTY_STR_ARRAY,
	cache_retention = STRING,
	max_request_body_bytes = POS_INTEGER,
	replace = BOOLEAN,
	login_label = STRING,
}

local PROVIDER_ONLY_STATIC_PROPS = {
	auth_keys = NONEMPTY_STR_ARRAY,
	oauth_key = NONEMPTY_STRING,
	oauth_label = STRING,
	auth_mode = STRING,
	login = LOGIN_SCHEMA,
	tool_id_policy = TABLE,
	errors = TABLE,
}

local PROVIDER_FUNC_FIELDS = {
	stream = true,
	endpoint = true,
	warm_url = true,
	revoke = true,
	catalog_target = true,
	catalog_scope = true,
	catalog = true,
	list_models = true,
	on_unauthorized = true,
	is_configured = true,
	prepare = true,
	compact = true,
	unavailable_for = true,
}

local MODEL_PROPS = {
	model_id = NONEMPTY_STRING,
	name = STRING,
	route = NONEMPTY_STRING,
	protocol = STRING,
	edit_tool = STRING,
	context_window = POS_NUMBER,
	context_window_measured = BOOLEAN,
	max_output = POS_NUMBER,
	reasoning = BOOLEAN,
	hidden = BOOLEAN,
	tool_update = TOOL_UPDATE,
	cache_retention = STRING,
	max_output_default = BOOLEAN,
	efforts = NONEMPTY_STR_ARRAY,
	default_effort = STRING,
	cost = COST_SCHEMA,
	truncation = TABLE,
	input = NONEMPTY_STR_ARRAY,
	params = TABLE,
	effort_map = TABLE,
	max_request_body_bytes = POS_INTEGER,
	unavailable = STRING_OR_BOOL,
}

local DATA_ONLY_STATIC_PROPS = {
	wire_api = NONEMPTY_STRING,
	base_url = NONEMPTY_STRING,
	dialect = STRING,
	api_key = ANY,
	api_key_env = STRING,
	headers = TABLE,
	query_params = TABLE,
	proxy = STRING,
	retries = NONNEG_NUMBER,
	stream_idle_timeout_ms = POS_NUMBER,
	connect_timeout_ms = POS_NUMBER,
	login_hint = STRING,
	list_models = BOOLEAN,
	drop_fields = TABLE,
	transport = STRING,
}

local WIRE_STATIC_PROPS = {
	name = NONEMPTY_STRING,
	route = STRING,
	path = STRING,
	auth = NONEMPTY_STR_ARRAY,
	config = TABLE,
	errors = TABLE,
	hosted_tools = NONEMPTY_STR_ARRAY,
	estimate_hints = ESTIMATE_HINTS_SCHEMA,
}

local WIRE_FUNC_FIELDS = {
	encode = true,
	decoder = true,
	filter_tools = true,
	finalize = true,
	is_progress = true,
	error = true,
	retry = true,
	provider = true,
	enrich_model = true,
}

local WIRE_APIS = {
	chat = { route = "chat", wire = "openai-chat" },
	responses = { route = "responses", wire = "openai-responses" },
	anthropic = { route = "anthropic", wire = "anthropic-messages" },
	google = { route = "google", wire = "google-generate" },
}
M.WIRE_APIS = WIRE_APIS

local KIND_SCHEMAS = {
	nonempty_string = NONEMPTY_STRING,
	string = STRING,
	positive_number = POS_NUMBER,
	positive_integer = POS_INTEGER,
	nonnegative_number = NONNEG_NUMBER,
	boolean = BOOLEAN,
	tool_update = TOOL_UPDATE,
	table = TABLE,
	string_or_boolean = STRING_OR_BOOL,
	string_array = NONEMPTY_STR_ARRAY,
	any = ANY,
}

local function merge_props(...)
	local out = {}
	for _, tbl in ipairs({ ... }) do
		if tbl then
			for k, v in pairs(tbl) do
				out[k] = v
			end
		end
	end
	return out
end

local PROVIDER_STATIC_PROPS = merge_props(SHARED_PROVIDER_PROPS, PROVIDER_ONLY_STATIC_PROPS)
local DATA_BASE_STATIC_PROPS = merge_props(SHARED_PROVIDER_PROPS, DATA_ONLY_STATIC_PROPS)

--- The wire-independent provider fields every data entry accepts.
local DATA_PROVIDER_FIELDS = {}
for k in pairs(DATA_BASE_STATIC_PROPS) do
	DATA_PROVIDER_FIELDS[k] = true
end
DATA_PROVIDER_FIELDS.models = true
M.DATA_PROVIDER_FIELDS = DATA_PROVIDER_FIELDS

local KNOWN_PROVIDER_FIELDS = {}
for k in pairs(PROVIDER_STATIC_PROPS) do
	KNOWN_PROVIDER_FIELDS[k] = true
end
for k in pairs(PROVIDER_FUNC_FIELDS) do
	KNOWN_PROVIDER_FIELDS[k] = true
end
KNOWN_PROVIDER_FIELDS.models = true

local function is_array(t)
	if type(t) ~= "table" then
		return false
	end
	local n = #t
	local count = 0
	for k in pairs(t) do
		if math.type(k) ~= "integer" or k < 1 or k > n then
			return false
		end
		count = count + 1
	end
	return count == n
end

local function is_plain_map(tbl)
	return type(tbl) == "table" and (#tbl == 0 or next(tbl, #tbl) ~= nil)
end

local function schema_for_kind(kind)
	if KIND_SCHEMAS[kind] then
		return KIND_SCHEMAS[kind]
	end
	if type(kind) == "string" and kind:sub(1, 5) == "enum:" then
		local allowed = {}
		for choice in kind:sub(6):gmatch("[^|]+") do
			allowed[#allowed + 1] = choice
		end
		if #allowed > 0 then
			return { type = "string", enum = allowed }
		end
	end
	return nil
end

local function wire_extra_schemas(fields)
	if not fields then
		return nil, nil
	end
	local extra_props, extra_checks = {}, nil
	for k, kind in pairs(fields) do
		local sc = schema_for_kind(kind)
		if sc then
			extra_props[k] = sc
		else
			extra_checks = extra_checks or {}
			extra_checks[k] = kind
		end
	end
	return extra_props, extra_checks
end

local function check_extra_kind(v, kind)
	if kind == "function" then
		return type(v) == "function", "a function"
	elseif kind == "function_or_table" then
		return type(v) == "function" or type(v) == "table", "a function or table"
	elseif kind == "function_or_string" then
		return type(v) == "function" or type(v) == "string", "a function or string"
	end
	return true
end

local function build_decl_schema(base_props, required, extra_p_props, extra_m_props)
	local m_props = merge_props(MODEL_PROPS, extra_m_props)
	local p_props = merge_props(base_props, extra_p_props)
	p_props.models = {
		type = "array",
		items = {
			type = "object",
			additionalProperties = true,
			required = { "model_id" },
			properties = m_props,
		},
	}
	return mare.schema.compile_external({
		type = "object",
		additionalProperties = true,
		required = required,
		properties = p_props,
	}),
		p_props,
		m_props
end

local DEFAULT_PROVIDER_SCHEMA, DEFAULT_PROVIDER_PROPS, DEFAULT_MODEL_PROPS =
	build_decl_schema(PROVIDER_STATIC_PROPS, { "provider" }, nil, nil)
local DEFAULT_DATA_SCHEMA, DEFAULT_DATA_PROPS = build_decl_schema(DATA_BASE_STATIC_PROPS, { "base_url" }, nil, nil)
local WIRE_SCHEMA = mare.schema.compile_external({
	type = "object",
	additionalProperties = true,
	properties = WIRE_STATIC_PROPS,
})

local function collect_wire_fields(wire_specs, key)
	if type(wire_specs) ~= "table" then
		return nil
	end
	local out
	local function add(ws)
		local fields = type(ws) == "table" and type(ws[key]) == "table" and ws[key] or nil
		if fields then
			out = out or {}
			for k, v in pairs(fields) do
				out[k] = v
			end
		end
	end
	if #wire_specs > 0 then
		for _, ws in ipairs(wire_specs) do
			add(ws)
		end
	else
		add(wire_specs)
	end
	return out
end

local function copy_array_if_empty(val, prop_schema)
	if prop_schema and prop_schema.type == "array" and type(val) == "table" and is_array(val) and #val == 0 then
		return mare.json.array({})
	end
	if prop_schema == TABLE and type(val) == "table" then
		return {}
	end
	if prop_schema == ANY and (type(val) == "table" or type(val) == "function" or type(val) == "userdata") then
		return true
	end
	return val
end

local function format_schema_error(err)
	local s = tostring(err):gsub("^[^\n]*runtime error:%s*", ""):gsub("\n.*$", "")
	s = s:gsub("%$/models/(%d+)/", function(n)
		return ("models[%d]."):format(tonumber(n) + 1)
	end)
	s = s:gsub("%$/([%w_%.%[%]]+)", "`%1`")
	return s
end

local function build_model_static(m, m_props, extra_m_checks, pname, idx)
	local out = {}
	for k, v in pairs(m) do
		if extra_m_checks and extra_m_checks[k] then
			local ok, expected = check_extra_kind(v, extra_m_checks[k])
			if not ok then
				return nil,
					("models[%d].%s"):format(idx, k),
					("provider %q (models[%d]): expected %s for field `%s`, got %s"):format(
						pname,
						idx,
						expected,
						k,
						type(v)
					)
			end
		elseif type(v) == "function" then
			return nil,
				("models[%d].%s"):format(idx, tostring(k)),
				("expected non-function value for field `%s`, got function"):format(tostring(k))
		else
			out[k] = copy_array_if_empty(v, m_props[k])
		end
	end
	return out
end

local function validate_models_shape(models, pname)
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
	end
	return true
end

local function collect_unknown_models(models, extra_m)
	local unknown = {}
	for i, m in ipairs(models) do
		for k in pairs(m) do
			if MODEL_PROPS[k] == nil and (not extra_m or extra_m[k] == nil) then
				unknown[#unknown + 1] = ("models[%d].%s"):format(i, tostring(k))
			end
		end
	end
	return unknown
end

local function prepare_static_entry(tbl, p_props, m_props, extra_p_checks, extra_m_checks, id_name, allow_mixed_hooks)
	local out = {}
	for k, v in pairs(tbl) do
		if k == "models" then
			if v ~= nil then
				if not is_array(v) then
					return nil, "models", ("provider %q: field `models` must be a list of model tables"):format(id_name)
				end
				local mok, mf, mwhy = validate_models_shape(v, id_name)
				if not mok then
					return nil, mf, mwhy
				end
				local list = mare.json.array({})
				for i, m in ipairs(v) do
					local sm, mf2, mwhy2 = build_model_static(m, m_props, extra_m_checks, id_name, i)
					if not sm then
						return nil, mf2, mwhy2
					end
					list[i] = sm
				end
				out.models = list
			end
		elseif allow_mixed_hooks and PROVIDER_FUNC_FIELDS[k] then
			if type(v) ~= "function" then
				return nil, k, ("expected a function for field `%s`, got %s"):format(k, type(v))
			end
		elseif allow_mixed_hooks and k == "auth_mode" then
			if type(v) ~= "function" and type(v) ~= "string" then
				return nil, k, ("expected a function or string for field `auth_mode`, got %s"):format(type(v))
			end
			if type(v) == "string" then
				out.auth_mode = v
			end
		elseif allow_mixed_hooks and k == "login" then
			if type(v) == "table" then
				if type(v.run) ~= "function" then
					return nil, "login", "field `login.run` — must be a function"
				end
				local lc = {}
				for lk, lv in pairs(v) do
					if lk ~= "run" then
						lc[lk] = copy_array_if_empty(lv, lk == "methods" and LOGIN_SCHEMA.properties.methods or nil)
					end
				end
				out.login = lc
			elseif type(v) ~= "function" then
				return nil, k, ("expected a function or table for field `login`, got %s"):format(type(v))
			end
		elseif extra_p_checks and extra_p_checks[k] then
			local ok, expected = check_extra_kind(v, extra_p_checks[k])
			if not ok then
				return nil, k, ("expected %s for field `%s`, got %s"):format(expected, k, type(v))
			end
		elseif type(v) == "function" then
			return nil, tostring(k), ("expected non-function value for field `%s`, got function"):format(tostring(k))
		else
			out[k] = copy_array_if_empty(v, p_props[k])
		end
	end
	return out
end

--- Validate a provider declaration passed to `llm:register_provider`.
--- Returns `ok, key, reason, unknown_fields`.
---@param p unknown
---@param existing_providers? table<string, table>
---@param wire_specs? table|table[]
---@return boolean, string, string, string[]|nil
function M.provider(p, existing_providers, wire_specs)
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
	local extra_p = collect_wire_fields(wire_specs, "provider_fields")
	local extra_m = collect_wire_fields(wire_specs, "model_fields")
	local schema, p_props, m_props = DEFAULT_PROVIDER_SCHEMA, DEFAULT_PROVIDER_PROPS, DEFAULT_MODEL_PROPS
	local extra_p_checks, extra_m_checks
	if extra_p or extra_m then
		local ep_props, ep_checks = wire_extra_schemas(extra_p)
		local em_props, em_checks = wire_extra_schemas(extra_m)
		extra_p_checks, extra_m_checks = ep_checks, em_checks
		schema, p_props, m_props = build_decl_schema(PROVIDER_STATIC_PROPS, { "provider" }, ep_props, em_props)
	end

	local static_p, bad_field, bad_why =
		prepare_static_entry(p, p_props, m_props, extra_p_checks, extra_m_checks, pname, true)
	if not static_p then
		return false, "provider:" .. pname, ("provider %q: field `%s` — %s"):format(pname, bad_field, bad_why)
	end
	local ok, verr = pcall(schema.validate, schema, static_p)
	if not ok then
		return false, "provider:" .. pname, ("provider %q: %s"):format(pname, format_schema_error(verr))
	end

	local unknown = {}
	for k in pairs(p) do
		if not KNOWN_PROVIDER_FIELDS[k] and (not extra_p or extra_p[k] == nil) then
			unknown[#unknown + 1] = tostring(k)
		end
	end
	if p.models ~= nil then
		for _, k in ipairs(collect_unknown_models(p.models, extra_m)) do
			unknown[#unknown + 1] = k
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

--- Whether `caller_plugin` declared provider `pname` in its effective definition `providers = { ... }`.
function M.is_declared_provider(caller_plugin, pname)
	if not (mare.plugins and mare.plugins.declaring) then
		return true
	end
	return table.find(mare.plugins.declaring("providers", pname) or {}, caller_plugin) ~= nil
end

--- Resolve wire name and route from a data/config provider entry (`wire` / `wire_api`).
--- Returns `wire_name, route_name` or `nil, nil, err`.
function M.resolve_wire(id, entry)
	local wire_field = entry.wire
	local api_field = entry.wire_api
	if wire_field ~= nil and (type(wire_field) ~= "string" or wire_field == "") then
		return nil, nil, ("provider %q field `wire` must be a non-empty string"):format(id)
	end
	if api_field ~= nil and (type(api_field) ~= "string" or api_field == "") then
		return nil, nil, ("provider %q field `wire_api` must be a non-empty string"):format(id)
	end
	if api_field ~= nil then
		local info = WIRE_APIS[api_field]
		if not info then
			return nil,
				nil,
				("provider %q field `wire_api` has unknown value %q (expected chat, responses, anthropic, or google)"):format(
					id,
					api_field
				)
		end
		if wire_field ~= nil and wire_field ~= info.wire then
			return nil,
				nil,
				("provider %q specifies conflicting `wire` (%q) and `wire_api` (%q)"):format(id, wire_field, api_field)
		end
		return info.wire, info.route
	end
	if wire_field ~= nil then
		return wire_field, entry.route
	end
	return WIRE_APIS.chat.wire, WIRE_APIS.chat.route
end

--- Validate a data-tier provider entry against common data fields and optional wire `provider_fields`.
--- Returns `ok, err, unknown_fields`.
function M.data_entry(id, entry, wire_spec)
	if type(id) ~= "string" or id == "" then
		return false, "provider data entry needs a non-empty provider id"
	end
	if type(entry) ~= "table" then
		return false, ("provider %q data entry must be a table"):format(id)
	end
	if type(entry.base_url) ~= "string" or entry.base_url == "" then
		return false, ("provider %q config needs a non-empty `base_url` string"):format(id), nil, "base_url"
	end
	if entry.models ~= nil and not is_array(entry.models) then
		return false, ("provider %q config field `models` must be an array of model tables"):format(id), nil, "models"
	end
	local extra = collect_wire_fields(wire_spec, "provider_fields")
	local extra_m = collect_wire_fields(wire_spec, "model_fields")
	local schema, p_props, m_props = DEFAULT_DATA_SCHEMA, DEFAULT_DATA_PROPS, DEFAULT_MODEL_PROPS
	local extra_checks, extra_m_checks
	if extra or extra_m then
		local ep_props, ep_checks = wire_extra_schemas(extra)
		local em_props, em_checks = wire_extra_schemas(extra_m)
		extra_checks, extra_m_checks = ep_checks, em_checks
		schema, p_props, m_props = build_decl_schema(DATA_BASE_STATIC_PROPS, { "base_url" }, ep_props, em_props)
	end

	local static_entry, bad_field, bad_why =
		prepare_static_entry(entry, p_props, m_props, extra_checks, extra_m_checks, id, false)
	if not static_entry then
		return false, ("provider %q: %s"):format(id, bad_why), nil, bad_field
	end
	local ok, verr = pcall(schema.validate, schema, static_entry)
	if not ok then
		return false, ("provider %q: %s"):format(id, format_schema_error(verr))
	end

	local unknown = {}
	for k in pairs(entry) do
		if type(k) == "string" and DATA_PROVIDER_FIELDS[k] == nil and (not extra or extra[k] == nil) then
			unknown[#unknown + 1] = k
		end
	end
	if entry.models ~= nil then
		for _, k in ipairs(collect_unknown_models(entry.models, extra_m)) do
			unknown[#unknown + 1] = k
		end
	end
	table.sort(unknown)
	return true, nil, unknown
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
	if name:find(".", 1, true) ~= nil then
		return false, key, ("register_wire(%s): wire name must not contain `.`"):format(name)
	end
	if type(spec) ~= "table" then
		return false, key, ("register_wire(%s): spec must be a table"):format(name)
	end
	if type(spec.encode) ~= "function" then
		return false, key, ("register_wire(%s) needs spec.encode"):format(name)
	end
	if type(spec.decoder) ~= "function" then
		return false, key, ("register_wire(%s) needs spec.decoder"):format(name)
	end
	for k in pairs(WIRE_FUNC_FIELDS) do
		if spec[k] ~= nil and type(spec[k]) ~= "function" then
			return false,
				key,
				("register_wire(%s): field `%s` — expected a function, got %s"):format(name, k, type(spec[k]))
		end
	end
	for _, field_map_name in ipairs({ "provider_fields", "model_fields" }) do
		if spec[field_map_name] ~= nil then
			if type(spec[field_map_name]) ~= "table" then
				return false,
					key,
					("register_wire(%s): `%s` must be a table mapping field names to type strings"):format(
						name,
						field_map_name
					)
			end
			for k, v in pairs(spec[field_map_name]) do
				if type(k) ~= "string" or k == "" or type(v) ~= "string" or v == "" then
					return false,
						key,
						("register_wire(%s): `%s` entries must map non-empty field names to type strings"):format(
							name,
							field_map_name
						)
				end
			end
		end
	end

	local static_spec = {}
	for k, v in pairs(spec) do
		if WIRE_STATIC_PROPS[k] then
			static_spec[k] = copy_array_if_empty(v, WIRE_STATIC_PROPS[k])
		end
	end
	local ok, verr = pcall(WIRE_SCHEMA.validate, WIRE_SCHEMA, static_spec)
	if not ok then
		return false, key, ("register_wire(%s): %s"):format(name, format_schema_error(verr))
	end
	return true, key, ""
end

--- Convert a user config `providers.<id>` table into a validated `mare.Provider` declaration.
--- Optional `opts` supplies runtime hooks (`stream`, `endpoint`, `login`, `is_configured`, `list_models`, etc.).
function M.provider_from_config(id, pc, opts, wire_spec)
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
	local api = pc.wire_api or pc.route or opts.route or "chat"
	if type(api) ~= "string" or api == "" then
		return nil, ("provider %q config field `wire_api` must be a non-empty string"):format(id)
	end
	local api_info = WIRE_APIS[api]
	local route = (api_info and api_info.route) or api
	if pc.wire ~= nil and opts.wire ~= nil and pc.wire ~= opts.wire then
		return nil,
			("provider %q config specifies wire %q, expected %q"):format(id, tostring(pc.wire), tostring(opts.wire))
	end
	local wire = pc.wire or opts.wire
	local models_copy
	if pc.models ~= nil then
		if not is_array(pc.models) then
			return nil, ("provider %q config field `models` must be an array of model tables"):format(id)
		end
		models_copy = pc.models
	elseif opts.models ~= nil then
		models_copy = opts.models
	else
		models_copy = {}
	end

	local function pick(a, b)
		if a ~= nil then
			return a
		end
		return b
	end

	local default_reasoning = pick(pc.default_reasoning, opts.default_reasoning)

	local decl = {
		provider = id,
		label = pc.label or opts.label or id,
		route = route,
		wire = wire,
		routes = pc.routes or opts.routes,
		model_routes = pc.model_routes or opts.model_routes,
		models_dev_routes = pick(pc.models_dev_routes, opts.models_dev_routes),
		default_model = pc.default_model or opts.default_model,
		default_context = pc.default_context or opts.default_context or require("mare_lib").DEFAULT_CONTEXT_WINDOW,
		default_max_output = pc.default_max_output or opts.default_max_output or 16384,
		default_reasoning = default_reasoning,
		tool_update = pick(pc.tool_update, opts.tool_update),
		no_key = pick(pc.no_key, opts.no_key),
		login_label = pc.login_label or opts.login_label,
		models_dev = pick(pc.models_dev, opts.models_dev),
		reasoning_toggle_off = pick(pc.reasoning_toggle_off, opts.reasoning_toggle_off),
		key_prefixes = pc.key_prefixes or opts.key_prefixes,
		tool_id_policy = pc.tool_id_policy or opts.tool_id_policy,
		errors = pc.errors or opts.errors,
		aliases = pc.aliases or opts.aliases,
		model_defaults = pc.model_defaults or opts.model_defaults,
		hosted_tools = pc.hosted_tools or opts.hosted_tools,
		cache_retention = pc.cache_retention or opts.cache_retention,
		max_request_body_bytes = pc.max_request_body_bytes or opts.max_request_body_bytes,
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
	local extra_p = collect_wire_fields(wire_spec, "provider_fields")
	if extra_p then
		for k in pairs(extra_p) do
			if decl[k] == nil then
				decl[k] = pick(pc[k], opts[k])
			end
		end
	end
	local ok, _, reason = M.provider(decl, nil, wire_spec)
	if not ok then
		return nil, reason
	end
	return decl
end

return M
