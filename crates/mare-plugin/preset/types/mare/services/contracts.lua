---@meta _
-- Service contracts are independent of individual implementations. The kernel loads this
-- manifest before plugins run and validates each provided implementation.
--
-- A full contract (SPEC 5.8.1) is `{ doc, methods = { name = spec } }`. Each spec: `doc`,
-- `params` (JSON Schema, object root), `order` (positional Lua arguments; a trailing "..."
-- collects the remaining parameters into the final opts table), `result` (JSON Schema),
-- `expose` = lua (default) | spi | both | remote, `access` = primary (default) | peer,
-- `scope` = host (default) | workspace | session, `registration` (Lua returns a disposer,
-- JSON callers get {registration_id}), `optional`, and for a lua/spi method that performs a
-- public operation `authorizes` (the remote method whose authorization it needs). The kernel
-- derives the Lua proxy guard and the RPC adapter from it. Name-only `{ required, optional }`
-- lists are the form of domains that have not migrated yet.
local function object(properties, required, open)
	return {
		type = "object",
		properties = properties,
		required = required,
		additionalProperties = open or false,
	}
end
local integer, number, string = { type = "integer" }, { type = "number" }, { type = "string" }
local function list_of(items)
	return object({ data = { type = "array", items = items }, next_cursor = string }, { "data" })
end
local usage_totals = object({
	input = integer,
	output = integer,
	cache_read = integer,
	cache_write = integer,
	cache_write_1h = integer,
	cost = number,
	cost_unknown = boolean,
	requests = integer,
	subscription_requests = integer,
	side_requests = integer,
	last_context = integer,
	last_cache_read = integer,
}, {
	"input",
	"output",
	"cache_read",
	"cache_write",
	"cost",
	"requests",
	"subscription_requests",
	"side_requests",
	"last_context",
	"last_cache_read",
})
local boolean = { type = "boolean" }
local function map(values)
	return { type = "object", additionalProperties = values }
end
-- Theme styles: definitions accept the known attributes only; results carry what the UI reports.
local theme_style = object({
	fg = string,
	bg = string,
	bold = boolean,
	dim = boolean,
	italic = boolean,
	underline = boolean,
	strike = boolean,
	reverse = boolean,
})
local theme_styles = map(theme_style)
local appearance = { type = "string", enum = { "dark", "light" } }
local theme_variant = object({ base = appearance, palette = map(string), styles = theme_styles, syntax = string })
local theme_definition = object({
	name = string,
	label = string,
	base = appearance,
	palette = map(string),
	styles = theme_styles,
	syntax = string,
	icons = map(string),
	variants = object({ dark = theme_variant, light = theme_variant }, { "dark", "light" }),
}, { "name" })
local theme_snapshot = object({
	preference = string,
	active = string,
	appearance = appearance,
	dark = string,
	light = string,
	preview = string,
	revision = integer,
	styles = map({ type = "object" }),
	syntax = string,
	component = {},
	icons = map(string),
}, { "preference", "active", "appearance", "dark", "light", "revision", "styles", "component", "icons" })
-- Lua declares it as mare.ThemeSnapshot (styles as mare.Style, component as mare.Node)
theme_snapshot.title = "mare.ThemeSnapshot"
local theme_descriptor = object({
	name = string,
	label = string,
	variants = { type = "array", items = appearance },
	origin = string,
}, { "name", "label", "variants", "origin" })
-- A model descriptor (llm:capabilities): identity, abilities, route and parameters.
local cost = object({ input = number, output = number, cache_read = number, cache_write = number })
local model_parameter = object({
	id = string,
	name = string,
	type = string,
	default = {},
	tooltip = string,
	cycleable = boolean,
	statusline = {},
	visible = {},
	values = { type = "array" },
	options = {
		type = "array",
		items = object(
			{ value = {}, name = string, tooltip = string, cost = { type = { "number", "object" } } },
			{ "value" }
		),
	},
}, { "id", "values", "options" })
local model = object({
	ref = string,
	id = string,
	provider = string,
	name = string,
	context_window = integer,
	max_output = integer,
	reasoning = boolean,
	defer_loading = boolean,
	images = boolean,
	video = boolean,
	realtime = boolean,
	edit_tool = { type = "string", enum = { "apply_patch", "replace" } },
	cost = cost,
	route = string,
	wire_route = string,
	route_error = string,
	available = boolean,
	unavailable_reason = string,
	ready = boolean,
	ready_reason = string,
	efforts = { type = "array", items = string },
	default_effort = string,
	parameters = { type = "array", items = model_parameter },
}, {
	"ref",
	"id",
	"provider",
	"reasoning",
	"defer_loading",
	"images",
	"video",
	"realtime",
	"available",
	"ready",
	"efforts",
	"parameters",
})
-- A provider's masked login state (llm:auth_status rows); never a secret value.
local provider_status = object({
	provider = string,
	label = string,
	logged_in = boolean,
	no_key = boolean,
	method = string,
	account = string,
	expires = number,
	source = string,
	overridden = { type = "array", items = string },
	hint = string,
}, { "provider", "logged_in", "overridden" })
-- Provider snapshot from the llm/rate-limits event (primary?, secondary?, credits?, reached?, …)
-- plus the time it arrived; the provider decides the other fields.
-- one quota window of a subscription (provider-openai wire.lua parse_rate_limits)
local quota_window = object(
	{ used_percent = number, window_minutes = number, reset_at = number },
	{ "used_percent" },
	true
)
local rate_limit = object({
	at = number,
	primary = quota_window,
	secondary = quota_window,
	credits = string,
	reached = string,
	limit_name = string,
}, { "at" }, true)
return {
	["theme"] = {
		doc = "Replaceable theme service. All returned data is copied and JSON-safe.",
		errors = { unknown_theme = { doc = "no installed or registered theme has that name" } },
		methods = {
			list = {
				doc = "Installed and registered themes, sorted by name.",
				expose = "both",
				access = "peer",
				result = list_of(theme_descriptor),
			},
			get = { doc = "The active theme snapshot.", expose = "both", access = "peer", result = theme_snapshot },
			inspect = { doc = "Builtin, dynamic, inactive and override-only style tokens.", access = "peer" },
			register = {
				doc = "Register a theme owned by the caller. Duplicate or invalid definitions fail without "
					.. "changing state; releasing the registration removes only it, and releasing the "
					.. "selected theme restores auto.",
				expose = "both",
				access = "peer",
				params = object({ definition = theme_definition }, { "definition" }),
				order = { "definition" },
				registration = true,
			},
			select = {
				doc = "Validate, optionally save atomically, then publish the selection. save defaults to "
					.. "false (process only); init.lua still wins on the next start.",
				expose = "both",
				access = "peer",
				params = object({ name = string, save = boolean }, { "name" }),
				order = { "name", "..." },
				result = theme_snapshot,
				errors = { "unknown_theme" },
			},
			preview = {
				doc = "Preview a theme. Affects rendering only, never the preference; ends with its caller.",
				expose = "both",
				access = "peer",
				params = object({ name = string }, { "name" }),
				order = { "name" },
				result = theme_snapshot,
				errors = { "unknown_theme" },
			},
			cancel_preview = {
				doc = "End the current preview.",
				expose = "both",
				access = "peer",
				result = theme_snapshot,
			},
			override = {
				doc = "An owned style layer; later layers win, config.theme and explicit ui.style win over "
					.. "layers. Replacing a layer id keeps one layer; an older registration cannot remove "
					.. "its replacement.",
				expose = "both",
				access = "peer",
				params = object({ id = string, styles = theme_styles }, { "id", "styles" }),
				order = { "id", "styles" },
				registration = true,
			},
		},
	},
	["query"] = {
		required = { "register", "providers", "supports", "call" },
		optional = {},
	},
	["agent"] = {
		required = {
			"prompt",
			"try_prompt",
			"steer",
			"follow_up",
			"abort",
			"queued",
			"edit_queued",
			"move_queued",
			"prepare_commit",
			"halt",
			"busy",
			"messages",
			"activity",
			"register_activity",
			"set_messages",
			"adopt_session",
			"session_revision",
			"check_session_revision",
			"set_tool_states",
			"set_pending_request",
			"pending_request",
			"append",
			"state",
			"persist_error",
			"notify",
		},
		optional = { "queue_custom", "continue" },
	},
	["approvals"] = {
		required = {
			"policy",
			"set",
			"revision",
			"version",
			"gate",
			"request",
			"register_reviewer",
			"admit",
			"inheritance",
			"review_required",
			"delegation_services",
		},
		optional = {},
	},
	["changes"] = { required = { "turns", "diffs", "rewind" }, optional = {} },
	["commands"] = { required = { "register", "local_only", "alias", "run", "list", "get" }, optional = {} },
	["compact"] = {
		required = { "run", "register_stage", "measure", "abort" },
		optional = { "threshold", "busy", "offload_images" },
	},
	["context"] = {
		required = {
			"section",
			"remove",
			"variable",
			"system_prompt",
			"replaced",
			"files",
			"skills",
			"templates",
			"expand_template",
			"invalidate",
		},
		optional = {},
	},
	["copy"] = { required = { "last", "text", "write", "response", "blocks", "align_tables" }, optional = {} },
	["images"] = { required = { "show" }, optional = {} },
	["jobs"] = { required = { "start", "track", "get", "list", "background", "kill", "read" }, optional = {} },
	["web"] = {
		required = { "register_search", "register_fetch", "providers", "selection", "search", "fetch" },
		optional = {},
	},
	["llm"] = {
		doc = "Models, providers, credentials and model requests.",
		errors = {
			unknown_model = { doc = "no model with that ref or alias" },
			model_unavailable = {
				doc = "the model exists but cannot be selected now (not ready, or a listener such as "
					.. "compaction refused the switch); the message says why",
			},
			no_effort = { doc = "no model is selected, or it has no reasoning effort parameter" },
			unknown_effort = { doc = "the effort is not a level or option of the current model" },
			unknown_provider = { doc = "no provider with that name, or it has no login" },
			needs_ui = { doc = "an interactive login needs a connected UI or an explicit key" },
			login_failed = { doc = "the login did not complete; the message says why" },
		},
		methods = {
			list_models = {
				doc = "Every visible model with its abilities, sorted by ref.",
				expose = "both",
				access = "peer",
				result = list_of(model),
			},
			get_model = {
				doc = "The session's current model, or with ref any model the providers resolve (hidden "
					.. "ones and ids a provider serves without listing them included); never changes the selection.",
				expose = "both",
				access = "peer",
				scope = "session",
				params = object({
					ref = {
						type = "string",
						description = "describe this model instead (hidden or unlisted ones too); the selection is unchanged",
					},
				}),
				order = { "ref" },
				result = model,
			},
			set_model = {
				doc = "Select a model after admitting its context budget; scope session keeps the default, "
					.. "global (the default) also saves it. A compaction error keeps the old selection.",
				expose = "both",
				access = "peer",
				scope = "session",
				params = object(
					{ ref = string, scope = { type = "string", enum = { "session", "global" } }, save = boolean },
					{ "ref" }
				),
				order = { "ref", "..." },
				result = model,
				errors = { "unknown_model", "model_unavailable" },
			},
			set_effort = {
				doc = "Set the reasoning effort of the current model. persistence session|global (default "
					.. "global) decides whether it is remembered; scope names an override scope; also_global "
					.. "updates the unscoped value as well.",
				expose = "both",
				access = "peer",
				scope = "session",
				params = object({
					effort = string,
					persistence = { type = "string", enum = { "session", "global" } },
					scope = string,
					also_global = boolean,
					save = boolean,
				}, { "effort" }),
				order = { "effort", "..." },
				result = object({}),
				errors = { "no_effort", "unknown_effort" },
			},
			list_providers = {
				doc = "Providers and their masked login state; never a secret value.",
				expose = "both",
				access = "peer",
				result = list_of(provider_status),
			},
			login = {
				doc = "Run a provider's login. Without key the flow is interactive and needs a connected UI; "
					.. "Lua callers may pass their own say/ask/choose functions.",
				-- Lua-only option fields, each with its LuaLS function type
				callbacks = {
					say = "fun(text: string)",
					ask = "fun(title: string, opts?: table): string|nil",
					choose = "fun(title: string, items: table[]): integer|nil",
				},
				expose = "both",
				params = object({
					provider = string,
					method = { type = "string", enum = { "chatgpt", "device", "api_key", "auto" } },
					key = string,
				}, { "provider" }),
				order = { "provider", "..." },
				result = object({}),
				errors = { "unknown_provider", "needs_ui", "login_failed" },
			},
			logout = {
				doc = "Remove every stored credential of a provider (revoked first where possible); kept "
					.. "lists the environment and config sources that cannot be removed here.",
				expose = "both",
				params = object({ provider = string }, { "provider" }),
				order = { "provider" },
				result = object({
					removed = { type = "array", items = string },
					warnings = { type = "array", items = string },
					kept = { type = "array", items = string },
				}, { "removed", "warnings", "kept" }),
				errors = { "unknown_provider" },
			},
			-- Internal methods: default access primary, so work done for a peer cannot call them;
			-- plain reads without secrets or side effects are marked access = "peer".
			register_provider = {},
			-- used by provider plugins: a provider's config (it may carry secrets), the login io
			-- for an interactive flow, whether a browser can be opened
			provider_config = {},
			login_io = {},
			no_browser = { access = "peer" },
			-- where a provider's key would come from, never the secret; refresh a provider's
			-- model catalogue now
			api_key_source = {},
			refresh_models = {},
			efforts = { access = "peer" },
			providers = { access = "peer" },
			provider = {},
			models = { access = "peer" },
			resolve = { access = "peer" },
			current = { access = "peer" },
			ready = { access = "peer" },
			prepare = {},
			restore_snapshot = {
				doc = "Session state for resume fallbacks (provider plumbing).",
				expose = "spi",
				access = "peer",
			},
			select_model = {
				doc = "set_model with history restoration flags (provider plumbing).",
				expose = "spi",
				authorizes = "set_model",
				errors = { "unknown_model", "model_unavailable" },
			},
			select_effort = {
				doc = "set_effort with history restoration flags (provider plumbing).",
				expose = "spi",
				authorizes = "set_effort",
				errors = { "no_effort", "unknown_effort" },
			},
			reset_session_model = {
				doc = "Fallback to the default model when a session model cannot be restored.",
				authorizes = "set_model",
			},
			reset_session_effort = {
				doc = "Fallback to the default effort when a session effort cannot be restored.",
				authorizes = "set_effort",
			},
			effort = { access = "peer" },
			raw_effort = { access = "peer" },
			clamp_effort = { access = "peer" },
			effort_options = { access = "peer" },
			define_params = {},
			param_list = { access = "peer" },
			resolve_params = {},
			apply_params = {},
			set_param = {},
			cycle_param = {},
			explain_params = { access = "peer" },
			explain_lines = { access = "peer" },
			route_of = { access = "peer" },
			register_wire = {},
			wire = {},
			describe_wire = { access = "peer" },
			wire_owner = { access = "peer" },
			remember_param = {},
			note_param = {},
			params_log = { access = "peer" },
			spawn_params = {},
			stream = {},
			classify = { access = "peer" },
			http_error = {},
			close_response = {},
			stream_error = {},
			transform_messages = {},
			fingerprint = { access = "peer" },
			invalidate_api_key = {},
			complete = {},
			supports_remote_compact = { access = "peer" },
			compact_remote = {},
			text_of = { access = "peer" },
			auth_get = {},
			auth_set = {},
			logged_in = { access = "peer" },
			credential_sources = {},
			status_lines = { access = "peer" },
			has_credentials = { access = "peer" },
			alias_target = { access = "peer" },
			refresh_catalog = {},
			api_key = {},
			has_api_key = { access = "peer" },
			has_auth = { access = "peer" },
			-- Lua methods of the provider declared in its public types
			active_scope = { access = "peer" },
			global_effort = { access = "peer" },
			scoped_effort = { access = "peer" },
			recent = { access = "peer" },
			set_active_scope = {},
			clear_scope = {},
			login_api_key = {},
			base_url = { access = "peer" },
			cancel_side_requests = { optional = true },
			side_requests_pending = { optional = true, access = "peer" },
			capabilities = { optional = true, access = "peer" },
			auth_status = { optional = true, access = "peer" },
		},
	},
	["mcp"] = {
		required = { "status" },
		optional = { "list", "connect", "reconnect", "resources", "read", "prompts", "get", "catalog" },
	},
	["output"] = {
		required = { "register", "list", "save", "read", "remove", "save_bytes", "read_bytes" },
		optional = {},
	},
	["message"] = {
		required = { "register_type", "unregister_type", "append", "get_type", "types" },
		optional = {},
	},
	["permissions"] = {
		required = {
			"preset",
			"set",
			"presets",
			"rules",
			"check",
			"rule_verdict",
			"describe",
			"add_rules",
			"request",
			"grants",
			"describe_request",
			"resolve_request",
			"commit_request",
			"policy_revision",
			"is_partial",
		},
		optional = {},
	},
	["pkg"] = { required = { "news" }, optional = {} },
	["review"] = { required = { "run", "viewer" }, optional = {} },
	["session"] = {
		required = {
			"record",
			"records",
			"set_sandbox_mode",
			"info",
			"available",
			"switching",
			"child",
			"children",
			"short_id",
			"open_transcript",
			"entries",
			"path_to",
			"leaf",
			"load",
			"new",
			"set_leaf",
			"set_name",
			"rename",
			"label",
			"archive",
			"unarchive",
			"delete",
			"rewind",
			"rewind_conversation",
			"fork",
			"list",
			"commit",
			"append_compaction",
			"append_prune",
			"transition",
		},
		optional = {
			"set_default_sandbox_mode",
			"live_snapshot",
			"claim_operation",
			"release_operation",
			"hold",
		},
	},
	["sandbox"] = {
		required = { "catalog", "execute", "run", "cancel", "reset", "status", "start", "wait", "list" },
		optional = {},
	},
	["status"] = { required = { "get" }, optional = {} },
	["terminal"] = {
		required = { "open", "send", "read", "signal", "resize", "close", "list" },
		optional = {},
	},
	["tools"] = {
		required = {
			"snippets",
			"register",
			"shadow",
			"command",
			"get",
			"list",
			"definitions",
			"bind_declarations",
			"execute",
			"edit_mode",
			"observe",
			"observation",
			"fs_guard",
			"fs_commit",
			"with_file_lock",
			"readonly",
			"side_effect",
			"disable",
			"enable",
			"shell_command",
			"shell",
			"process_env",
			"register_executor",
			"touch",
		},
		optional = { "env_policy", "executor" },
	},
	["ui"] = {
		required = {
			"widget",
			"status",
			"invalidate",
			"key",
			"action",
			"entry_renderer",
			"markdown_transform",
			"transform_markdown",
		},
		optional = {
			"card",
			"renderer",
			"style",
			"artifact_image",
			"markdown_presenter",
			"markdown_document",
			"markdown_snapshot",
			"markdown_cancel",
			"markdown_forget",
			"markdown_presenters",
			"editor",
			"set_editor",
			"editor_hint",
			"editor_config",
			"questions",
		},
	},
	["update-check"] = { required = { "check" }, optional = {} },
	["usage"] = {
		doc = "Token and cost accounting of the session.",
		methods = {
			get = {
				doc = "Totals, context tokens and rate limits of the session in one object.",
				expose = "both",
				access = "peer",
				scope = "session",
				result = object({
					totals = usage_totals,
					context_tokens = integer,
					rate_limits = { type = "object", additionalProperties = rate_limit },
				}, { "totals", "context_tokens", "rate_limits" }),
			},
			-- Lua-only, with wire schemas so a remote provider can implement the whole contract.
			totals = {
				doc = "The session's totals: reset by a new session, recounted on resume.",
				result = usage_totals,
			},
			context_tokens = { doc = "Tokens occupying the context window after the last request.", result = integer },
			set_context = {
				doc = "Update the context token estimate and emit usage/changed; notify = false is silent.",
				params = object({ tokens = integer, notify = boolean }, { "tokens" }),
				order = { "tokens", "..." },
			},
			cost_text = {
				doc = 'Cost as text: "$0.1234", "subscription, not billed", or both.',
				access = "peer",
				params = object({ format = string }),
				order = { "format" },
				result = string,
			},
			rate_limits = {
				doc = "Latest subscription quota per provider (the llm/rate-limits event).",
				access = "peer",
				result = { type = "object", additionalProperties = rate_limit },
			},
			quota_lines = {
				doc = "Subscription quota as display lines, one per window (/status, the statusline).",
				access = "peer",
				result = {
					type = "array",
					items = object({ text = string, warning = boolean, gauge = number }, { "text" }),
				},
			},
		},
	},
}
