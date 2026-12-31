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

--- Return `(is_remote, remote_home_or_nil)` for a policy call's environment fields.
function M.remote_info(env, env_home)
	if M.norm_env(env) == nil then
		return false, nil
	end
	if type(env_home) == "string" and env_home ~= "" then
		return true, env_home
	end
	return true, nil
end

local function non_empty(s)
	return (type(s) == "string" and s ~= "") and s or nil
end

--- Return a deduplicated list containing `a` and `b` (skipping nil/empty values).
function M.pair_roots(a, b)
	local out = {}
	if type(a) == "string" and a ~= "" then
		out[1] = a
	end
	if type(b) == "string" and b ~= "" and b ~= a then
		out[#out + 1] = b
	end
	return out
end

--- Build the target location table passed through rule, cwd, glob, and reminder checks.
function M.where_of(info, call_cwd)
	local env = info and M.norm_env(info.environment) or nil
	if env == nil then
		return { remote = false }
	end
	return {
		remote = true,
		env = env,
		home = non_empty(info.environment_home),
		real_home = non_empty(info.environment_real_home),
		base = non_empty(info.environment_cwd) or non_empty(call_cwd),
		real_base = non_empty(info.environment_real_cwd),
	}
end

--- Parse a tool command representation with remote-aware `home` (never falling back to local home).
function M.parse_repr(repr, shell, parse_cwd, where)
	local home_opt
	if where and where.remote then
		home_opt = where.home or ""
	end
	if repr.kind == "shell" then
		return mare.text.shell_parse(repr.text, {
			shell = shell,
			cwd = parse_cwd,
			home = home_opt,
		})
	elseif repr.kind == "argv" then
		return mare.text.shell_parse(repr.argv, {
			shell = shell,
			cwd = parse_cwd,
			home = home_opt,
		})
	end
	return {
		analyzable = false,
		reason = repr.reason or "command representation is not analyzable",
		segments = {},
	}
end

--- Evaluate whether `r.path` compiles on the target and return `(globs, deny_verdict_or_skip)`.
function M.rule_globs(path_globs, r, where)
	if not r.path then
		return nil, false
	end
	local globs, gerr = path_globs(r.path, where)
	if globs then
		return globs, false
	end
	if r.decision ~= "allow" then
		return nil, { decision = "forbidden", justification = gerr or "path pattern could not be evaluated" }
	end
	return nil, true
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

--- Return the strictest argv rule matching one parsed segment in `(cwd, shell, where)`.
function M.rule_for(deps, seg, nested_shell, cwd, shell, where)
	local env = where and where.env or nil
	return M.strictest(deps.all_rules, deps.validate_rule, deps.severity, function(r)
		if not r.argv or r.path or r.op or (nested_shell and r.decision == "allow") then
			return false
		end
		if not M.env_matches(r, env) then
			return false
		end
		if r.decision == "allow" then
			return deps.argv_match(r, seg.argv, seg.argv, cwd, shell, where)
		end
		return deps.argv_match(r, seg.argv, seg.argv, cwd, shell, where)
			or deps.argv_match(r, seg.argv, seg.unwrapped or seg.argv, cwd, shell, where)
	end)
end

--- Return the strictest tool-level rule matching `call` in `where`.
function M.tool_rule(deps, call, where)
	local env = where and where.env or nil
	return M.strictest(deps.all_rules, deps.validate_rule, deps.severity, function(r)
		return r.tool
			and not r.path
			and not r.op
			and r.tool == call.name
			and M.env_matches(r, env)
			and deps.cwd_ok(r.cwd, call.cwd, r.decision ~= "allow", where)
	end)
end

return M
