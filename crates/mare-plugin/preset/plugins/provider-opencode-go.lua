-- provider-opencode-go: the opencode Go subscription (SPEC §5.1), one gateway with a route per
-- model. The gateway serves a model over several wire formats; which one a model takes is a
-- property of the model (pi ai/src/types.ts:853 per-model `api`, opencode provider.ts:1267-1274
-- per-model `npm`; a provider-level protocol would override every model, dsh
-- llm-pi-ai/README.md:264). This plugin owns the shared parts — gateway address, API key, the
-- `x-opencode-session` header on every route, the catalogue — and hands each request to the
-- wire of the model's route: `responses` → "openai-responses", `anthropic` →
-- "anthropic-messages" (llm wire registry; whichever plugin registers them, its `describe`
-- giving the path and its definition's `wires` the plugin to blame). The chat route stays off.
--
--   mare.plugin("provider-opencode-go", { model_routes = { ["glm-*"] = "anthropic" } })
--   mare.model { provider = "opencode-go", id = "glm-5.3-flash", route = "anthropic" }

return {
	name = "provider-opencode-go",
	inject = { "llm" },
	-- a provider: the minimal profile keeps it (SPEC §3.5.1)
	tags = { "provider" },
	config = {
		-- the gateway root; each route's address is base_url .. path
		base_url = "https://opencode.ai/inference/go",
		-- route → { path, wire (llm wire name), auth, replay_unsigned_thinking, drop_fields }. A
		-- route's address is base_url .. path .. the wire's own path (its `describe`); a wire
		-- that isn't there is blamed on the plugin declaring it (`wires = { … }`)
		routes = {
			responses = { path = "/openai/v1", wire = "openai-responses" },
			-- Bearer auth like the Responses route (a Claude Code capture sends Authorization, no
			-- x-api-key); the gateway returns glm's thinking unsigned: replayed within the
			-- current tool loop
			anthropic = {
				path = "/anthropic",
				wire = "anthropic-messages",
				auth = "bearer",
				replay_unsigned_thinking = true,
			},
			-- models.dev lists glm / deepseek on Chat Completions; no chat wire is registered yet
			-- chat = { path = "/openai/v1", wire = "openai-chat" },
		},
		-- every model's route unless something below picks another (today's behaviour)
		default_route = "responses",
		-- { ["<glob>"] = route } over model ids (or provider/id); the longest pattern wins
		model_routes = {},
		-- take a listed model's route from its models.dev protocol (only onto configured routes)
		models_dev_routes = false,
		-- a stable per-session header on every request of a session, main and auxiliary
		-- (400 MissingSessionID without it; opencode docs console/go)
		session_header = "x-opencode-session",
		-- the gateway rejects `custom` (freeform) tools with a 400 (found by the Harbor evals)
		custom_tools = false,
	},
	apply = function(ctx, cfg)
		require("provider-opencode-go.provider")({ ctx = ctx, cfg = cfg, llm = ctx.llm })
	end,
}
