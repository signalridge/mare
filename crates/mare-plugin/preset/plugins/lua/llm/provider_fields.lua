-- llm.provider_fields: the field schemas of provider, model and wire declarations, and the
-- `wire_api` shorthands. Data only; llm.validate checks declarations against them.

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

local OAUTH_URL_PATTERN =
	"^(?i)(https://([A-Za-z0-9.-]+|\\[[0-9A-Fa-f:]+\\])(:[0-9]+)?|http://(127\\.0\\.0\\.1|localhost|\\[::1\\])(:[0-9]+)?)(/[!\"$%&'()*+,\\-./0-9:;<=>?@A-Z\\[\\\\\\]^_`a-z{|}~]*|\\?[!\"$%&'()*+,\\-./0-9:;<=>?@A-Z\\[\\\\\\]^_`a-z{|}~]*)?$"

local OAUTH_URL_SCHEMA = {
	type = "string",
	minLength = 1,
	pattern = OAUTH_URL_PATTERN,
}

local OAUTH_OBJECT_SCHEMA = {
	type = "object",
	additionalProperties = false,
	required = { "device_url", "token_url", "client_id" },
	properties = {
		device_url = OAUTH_URL_SCHEMA,
		token_url = OAUTH_URL_SCHEMA,
		client_id = NONEMPTY_STRING,
		scope = NONEMPTY_STRING,
		params = {
			type = "object",
			additionalProperties = STRING,
		},
		revoke_url = OAUTH_URL_SCHEMA,
		label = NONEMPTY_STRING,
	},
}

local OAUTH_SCHEMA = {
	oneOf = {
		{ type = "boolean", enum = { false } },
		OAUTH_OBJECT_SCHEMA,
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

local MEDIA_SCHEMA = {
	type = "object",
	additionalProperties = false,
	properties = {
		audio = BOOLEAN,
		video = BOOLEAN,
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
	media = MEDIA_SCHEMA,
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
	images = true,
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
	plan = BOOLEAN,
	oauth = OAUTH_SCHEMA,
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
	media = MEDIA_SCHEMA,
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

local KNOWN_PROVIDER_FIELDS = {}
for k in pairs(PROVIDER_STATIC_PROPS) do
	KNOWN_PROVIDER_FIELDS[k] = true
end
for k in pairs(PROVIDER_FUNC_FIELDS) do
	KNOWN_PROVIDER_FIELDS[k] = true
end
KNOWN_PROVIDER_FIELDS.models = true

return {
	TABLE = TABLE,
	ANY = ANY,
	LOGIN_SCHEMA = LOGIN_SCHEMA,
	OAUTH_OBJECT_SCHEMA = OAUTH_OBJECT_SCHEMA,
	OAUTH_SCHEMA = OAUTH_SCHEMA,
	MODEL_PROPS = MODEL_PROPS,
	PROVIDER_FUNC_FIELDS = PROVIDER_FUNC_FIELDS,
	WIRE_STATIC_PROPS = WIRE_STATIC_PROPS,
	WIRE_FUNC_FIELDS = WIRE_FUNC_FIELDS,
	WIRE_APIS = WIRE_APIS,
	KIND_SCHEMAS = KIND_SCHEMAS,
	PROVIDER_STATIC_PROPS = PROVIDER_STATIC_PROPS,
	DATA_BASE_STATIC_PROPS = DATA_BASE_STATIC_PROPS,
	DATA_PROVIDER_FIELDS = DATA_PROVIDER_FIELDS,
	KNOWN_PROVIDER_FIELDS = KNOWN_PROVIDER_FIELDS,
	merge_props = merge_props,
}
