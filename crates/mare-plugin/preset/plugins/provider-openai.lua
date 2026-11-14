-- provider-openai: Responses API. Two auth modes sharing one request format:
--   * ChatGPT subscription (Codex OAuth)  → https://chatgpt.com/backend-api/codex/responses
--   * API key (OPENAI_API_KEY or /login)  → https://api.openai.com/v1/responses
-- Refs: pi-ai openai-responses.ts / openai-codex-responses.ts, auth/oauth/openai-codex.ts

local CLIENT_ID = "app_EMoamEEZ73f0CkXaXp7hrann"
local AUTH_BASE = "https://auth.openai.com"
local REDIRECT_URI = "http://localhost:1455/auth/callback"

local M = {}

return {
	name = "provider-openai",
	inject = { "llm" },
	-- a provider: the minimal profile keeps it (SPEC §3.5.1)
	tags = { "provider" },
	-- the llm wire it registers (llm:register_wire), known even while this plugin is off
	wires = { "openai-responses" },
	config_types = { base_url = "string", verbosity = "string", session_header = "string", web_search = "string" },
	config = {
		base_url = nil, -- API-key endpoint override (default https://api.openai.com/v1)
		codex_base_url = "https://chatgpt.com/backend-api",
		auth_base_url = AUTH_BASE,
		verbosity = nil, -- override the model default (low|medium|high)
		stream_idle_timeout_ms = 300000,
		originator = "mare",
		-- extra request headers, merged over the computed ones (e.g. a proxy's auth header)
		headers = {},
		-- "auto" | "websocket" | "http" | any name a transport plugin answers on
		-- `provider/transport`. auto: a Responses WebSocket (one long connection reused across
		-- turns, Codex responses_websocket.rs) on the official OpenAI / ChatGPT endpoints, HTTP
		-- streaming elsewhere (custom base URLs, gateways) and whenever a proxy is configured;
		-- a WebSocket that can't connect falls back to HTTP for the rest of the session
		transport = "auto",
		websocket_connect_timeout_ms = 15000,
		-- request header carrying the session id on every request of a session (main and
		-- auxiliary: compaction, summaries), for endpoints that require one; nil = none
		session_header = nil,
		-- OpenAI hosted web_search tool (Codex hosted_spec.rs / tool_spec.rs):
		-- nil / "disabled" = off (explicit opt-in);
		-- "cached" | "indexed" | "live" = declare `{ type = "web_search", ... }` on OpenAI requests.
		web_search = nil,
		-- Optional policy/config passthrough: { filters = { allowed_domains = ... },
		-- user_location = { type = "approximate", country?, region?, city?, timezone? },
		-- search_context_size = "low"|"medium"|"high", search_content_types = { "text", "image" } }
		web_search_config = nil,
	},
	M = M,
	apply = function(ctx, cfg)
		if cfg.web_search ~= nil then
			assert(
				cfg.web_search == "disabled"
					or cfg.web_search == "cached"
					or cfg.web_search == "indexed"
					or cfg.web_search == "live",
				"provider-openai: web_search must be disabled, cached, indexed or live"
			)
		end
		if cfg.web_search_config ~= nil then
			assert(type(cfg.web_search_config) == "table", "provider-openai: web_search_config must be a table")
			local scs = cfg.web_search_config.search_context_size
			if scs ~= nil then
				assert(
					scs == "low" or scs == "medium" or scs == "high",
					"provider-openai: web_search_config.search_context_size must be low, medium or high"
				)
			end
		end
		-- structural submodules (plugins/lua/provider-openai/), loaded here in dependency order;
		-- the definition's `M` becomes the wire module's own table here (empty before apply)
		require("provider-openai.wire")(M)
		local D = { ctx = ctx, cfg = cfg, M = M, CLIENT_ID = CLIENT_ID, AUTH_BASE = AUTH_BASE }
		D.auth = require("provider-openai.auth")(D)
		D.login = require("provider-openai.login")(D)
		D.websocket = require("provider-openai.websocket")(D)
		require("provider-openai.requests")(D)
	end,
}
