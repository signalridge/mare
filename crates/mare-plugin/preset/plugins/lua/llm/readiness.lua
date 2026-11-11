-- llm: is the selected model ready to be sent to? (SPEC §3.3, §3.6 part six). Loaded on the first
-- prompt (SPEC §3.2.1: entry layer + lua/). Runs in the llm plugin's env.
--
-- The llm part of the readiness contract, checked in this order, the first failure refusing the
-- prompt as "not sent: <reason>" before anything is persisted or sent:
--   1. a model is selected (pi agent-session.ts:2243 "No model selected" before the prompt is taken);
--   2. its provider plugin hasn't failed (SPEC §3.3; llm.provider_failure blames the exact plugin);
--   3. its provider is registered;
--   4. the provider has credentials (pi agent-session.ts:2247-2259 checks auth before sending),
--      and can serve this model (`unavailable_for(model)`: e.g. the wire plugin of the model's
--      route is disabled or failed — only the models on that route are refused);
--   5. the provider's `prepare` (run in request/prepare: e.g. refreshing a ChatGPT token that is
--      about to expire, Codex login/src/auth/manager.rs `auth()`) didn't refuse; a temporary
--      failure is retried a little first (llm.prepare).
-- Only the active `llm` service judges: a replacement llm owns its own readiness.
local M = {}

--- The reason no model is selected, worded for this frontend (headless: `mare login`, not /login).
function M.no_model()
	return mare.mode == "tui" and "no model configured — use /login and /model"
		or "no model configured — run `mare login <provider>` (or set its API key variable) and pass --model"
end

--- The provider's missing credentials, or nil: a provider with a login whose key isn't configured
--- (a key command, `api_key = { cmd = ... }`, is always tried).
function M.missing_credentials(p, pcfg, how_to_login)
	if p.login and not p.no_key and type(pcfg.api_key) ~= "table" and p.is_configured and not p.is_configured() then
		return ("%s is not configured: %s"):format(p.label or p.name, how_to_login(p.name))
	end
	return nil
end

local function provider_cfg(name)
	return (mare.config.providers or {})[name] or {}
end

--- M.new(env) -> {prepare = fn(event), ready = fn(req) -> vote | nil}
--- env: {active = fn() -> bool, current = fn() -> model | nil, provider = fn(name) -> p | nil,
---       provider_failure = fn(name) -> reason | nil, how_to_login = fn(name) -> string}
function M.new(env)
	-- the selected model's provider refused to prepare, for this prompt: {ref, reason}
	local refused = nil
	local R = {}

	function R.prepare(event)
		refused = nil
		if not env.active() then
			return
		end
		local m = (type(event) == "table" and event.model) or env.current()
		local p = m and not m.unavailable and env.provider(m.provider)
		if not p or not p.prepare or M.missing_credentials(p, provider_cfg(m.provider), env.how_to_login) then
			return
		end
		local why = require("llm.prepare").run(p, m, type(event) == "table" and event.cancel or nil, env.how_to_login)
		if why then
			refused = { ref = m.ref, reason = why }
		end
	end

	function R.ready(req)
		if not env.active() then
			return nil
		end
		local m = (type(req) == "table" and req.model) or env.current()
		if not m then
			return { decision = "deny", reason = M.no_model() }
		end
		local p = env.provider(m.provider)
		local why = m.unavailable
			or env.provider_failure(m.provider)
			or (not p and ("provider %s is not available"):format(tostring(m.provider)))
			or M.missing_credentials(p, provider_cfg(m.provider), env.how_to_login)
			or (p.unavailable_for and p.unavailable_for(m))
			or (refused and refused.ref == m.ref and refused.reason)
		if why then
			return { decision = "deny", reason = ("model %s: %s"):format(m.ref, why) }
		end
		return nil
	end

	return R
end

return M
