-- permissions.rule_env: environment scoping for permission rules, plus the rule lookup
-- helpers moved out of permissions.rules so that file stays below its size baseline.
--
-- Semantics for `rule.env`:
--   * `env = "local"`: matches local calls only (never remote).
--   * `env = "<id>"`: matches calls on that remote environment id only (never local or other envs).
--   * `env` omitted (nil): matches local calls normally; on a remote call, `allow` rules never
--     match (a local approval must not auto-run unconfined on a remote server), while `prompt`
--     and `forbidden` rules still match conservatively so guardrails stay active everywhere.
local M = {}

local MAX_ENV_LEN = 64

--- Normalize a call environment value: nil / "" / "local" -> nil (local).
function M.norm_env(env)
	if env == nil or env == "" or env == "local" then
		return nil
	end
	return env
end

--- Validate an optional `rule.env` field. Returns an error string on failure, or nil when valid.
function M.validate_env(env)
	if env == nil then
		return nil
	end
	if type(env) ~= "string" or env == "" then
		return "invalid rule field env"
	end
	if env == "local" then
		return nil
	end
	if #env > MAX_ENV_LEN or not env:match("^[a-z0-9][a-z0-9-]*$") then
		return "invalid rule field env"
	end
	return nil
end

--- Return true when `rule` applies to a call running on `call_env` (nil = local).
function M.env_matches(rule, call_env)
	local target = M.norm_env(call_env)
	local r_env = rule.env
	if r_env ~= nil then
		if r_env == "local" then
			return target == nil
		end
		return target == r_env
	end
	if target == nil then
		return true
	end
	return rule.decision ~= "allow"
end

--- Return the strictest valid rule matching `pred` (forbidden > prompt > allow).
function M.strictest(all_rules, validate_rule, severity, pred)
	local best
	for _, r in ipairs(all_rules()) do
		local err, ignored = validate_rule(r)
		if not err and not ignored and pred(r) and (not best or severity[r.decision] > severity[best.decision]) then
			best = r
		end
	end
	return best
end

--- Return the strictest argv rule matching one parsed segment in `(cwd, shell, env)`.
function M.rule_for(deps, seg, nested_shell, cwd, shell, env)
	return M.strictest(deps.all_rules, deps.validate_rule, deps.severity, function(r)
		if not r.argv or r.path or r.op or (nested_shell and r.decision == "allow") then
			return false
		end
		if not M.env_matches(r, env) then
			return false
		end
		if r.decision == "allow" then
			return deps.argv_match(r, seg.argv, seg.argv, cwd, shell)
		end
		return deps.argv_match(r, seg.argv, seg.argv, cwd, shell)
			or deps.argv_match(r, seg.argv, seg.unwrapped or seg.argv, cwd, shell)
	end)
end

--- Return the strictest tool-level rule matching `call` in `env`.
function M.tool_rule(deps, call, env)
	return M.strictest(deps.all_rules, deps.validate_rule, deps.severity, function(r)
		return r.tool
			and not r.path
			and not r.op
			and r.tool == call.name
			and M.env_matches(r, env)
			and deps.cwd_ok(r.cwd, call.cwd, r.decision ~= "allow")
	end)
end

return M
