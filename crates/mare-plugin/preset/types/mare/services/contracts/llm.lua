---@meta _
-- The `llm` service contract. Part of the built-in contracts (see contracts/schema.lua).
local S = ...
local object, integer, string, list_of, boolean, model, provider_status =
	S.object, S.integer, S.string, S.list_of, S.boolean, S.model, S.provider_status
return {
	["llm"] = {
		essential = true,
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
				errors = { "unknown_model" },
			},
			set_model = {
				doc = "Select a model after admitting its context budget; target session keeps the default, "
					.. "global (the default) also saves it. A compaction error keeps the old selection.",
				expose = "both",
				access = "peer",
				scope = "session",
				params = object(
					{ ref = string, target = { type = "string", enum = { "session", "global" } }, save = boolean },
					{ "ref" }
				),
				order = { "ref", "..." },
				result = model,
				errors = { "unknown_model", "model_unavailable" },
			},
			set_effort = {
				doc = "Set the reasoning effort of the current model. target session|global (default "
					.. "global) decides whether it is remembered; scope_name names an override scope; also_global "
					.. "updates the unscoped value as well.",
				expose = "both",
				access = "peer",
				scope = "session",
				params = object({
					effort = string,
					target = { type = "string", enum = { "session", "global" } },
					scope_name = string,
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
			-- Internal methods (Lua/SPI-only: access tier applies only to remote-exposed methods).
			register_provider = {},
			provider_from_config = {},
			-- used by provider plugins: a provider's config (it may carry secrets), the login io
			-- for an interactive flow, whether a browser can be opened
			provider_config = {},
			login_io = {},
			no_browser = {},
			-- where a provider's key would come from, never the secret; refresh a provider's
			-- model catalogue now
			api_key_source = {},
			refresh_models = {},
			efforts = {},
			providers = {},
			provider = {},
			models = {},
			resolve = {},
			current = {},
			ready = {},
			prepare = {},
			restore_snapshot = {
				doc = "Session state for resume fallbacks (provider plumbing).",
				expose = "spi",
			},
			select_model = {
				doc = "set_model with history restoration flags (provider plumbing).",
				expose = "spi",
				errors = { "unknown_model", "model_unavailable" },
			},
			select_effort = {
				doc = "set_effort with history restoration flags (provider plumbing).",
				expose = "spi",
				errors = { "no_effort", "unknown_effort" },
			},
			reset_session_model = {
				doc = "Fallback to the default model when a session model cannot be restored.",
			},
			reset_session_effort = {
				doc = "Fallback to the default effort when a session effort cannot be restored.",
			},
			effort = {},
			raw_effort = {},
			clamp_effort = {},
			effort_options = {},
			define_params = {},
			param_list = {},
			resolve_params = {},
			apply_params = {},
			set_param = {},
			cycle_param = {},
			explain_params = {},
			explain_lines = {},
			route_of = {},
			register_wire = {},
			wire = {},
			describe_wire = {},
			wire_owner = {},
			remember_param = {},
			note_param = {},
			params_log = {},
			spawn_params = {},
			stream = {},
			classify = {},
			http_error = {},
			close_response = {},
			stream_error = {},
			transform_messages = {},
			fingerprint = {},
			invalidate_api_key = {},
			complete = {},
			supports_remote_compact = {},
			compact_remote = {},
			text_of = {},
			auth_get = {},
			auth_set = {},
			refresh_credential = {},
			logged_in = {},
			credential_sources = {},
			active_credential = {},
			status_lines = {},
			has_credentials = {},
			alias_target = {},
			model_default = {},
			refresh_catalog = {},
			api_key = {},
			has_api_key = {},
			has_auth = {},
			-- Lua methods of the provider declared in its public types
			active_scope = {},
			global_effort = {},
			scoped_effort = {},
			recent = {},
			set_active_scope = {},
			clear_scope = {},
			login_api_key = {},
			base_url = {},
			cancel_side_requests = { optional = true },
			side_requests_pending = { optional = true },
			capabilities = { optional = true },
			model_sources = { optional = true },
			invalidate_catalog = { optional = true },
			auth_status = { optional = true },
			constrain_tools = {},
			constrain_request = {},
			readiness = {},
			prepare_request = {},
			request_ready = {},
		},
	},
}
