-- The rule a sub-agent's "always allow" saves, rebuilt on the parent's side (SPEC §5.9 part six)
-- for the `permissions` plugin (the entry layer, plugins/permissions.lua; SPEC §3.2.1).
--
-- The amendment arrives from the child VM, whose Lua (spawn-time plugins included) the parent
-- does not trust: it could offer `{ tool = "write" }` or a bare `{ argv = { "rm" } }` and label
-- it with a harmless description. The rule is written to the shared table every agent reads, so
-- the parent derives it itself from the call the user approved — like Codex, where the parent
-- session owns the exec policy and appends the amendment (`core/src/exec_policy.rs:437-484`):
--   - a command: the prefix the parent itself would offer for one of the command's segments
--     (the child's `argv` must equal it), the parent's default `deny_args`, the requested
--     `sandbox_permissions` as the scope, the child's directory if it lies in the parent's;
--   - a tool: only a tool the parent's own registry marks unconfined (the only tools a remembered
--     tool rule is offered for).
-- Anything else is not saved (the approval still covers that call, and identical ones of that
-- child). D = { prefix_of, deny_args, shell_tools, unconfined(name) -> bool }.
local function same_list(a, b)
	if type(a) ~= "table" or type(b) ~= "table" or #a ~= #b then
		return false
	end
	for i = 1, #a do
		if tostring(a[i]) ~= tostring(b[i]) then
			return false
		end
	end
	return true
end

return function(D)
	--- -> rule | nil, why
	return function(call, amendment)
		if type(call) ~= "table" or type(amendment) ~= "table" or amendment.decision ~= "allow" then
			return nil, "not an allow rule"
		end
		local args = type(call.arguments) == "table" and call.arguments or {}
		if D.shell_tools[call.name] then
			if type(args.command) ~= "string" or type(amendment.argv) ~= "table" then
				return nil, "no command"
			end
			local shell = call.name == "powershell" and "powershell" or "bash"
			local parsed = mare.text.shell_parse(args.command, { shell = shell })
			if not (parsed and parsed.analyzable) then
				return nil, "the command is not analyzable"
			end
			for _, seg in ipairs(parsed.segments or {}) do
				local prefix = D.prefix_of(seg.argv)
				if prefix and same_list(prefix, amendment.argv) then
					-- the child's directory when it is this session's directory or inside it;
					-- otherwise this session's (a child can't widen a rule to `/`)
					local here, cwd = mare.cwd, amendment.cwd
					if not (type(cwd) == "string" and (cwd == here or cwd:sub(1, #here + 1) == here .. "/")) then
						cwd = here
					end
					local scope = args.sandbox_permissions
					return {
						argv = prefix,
						deny_args = D.deny_args,
						decision = "allow",
						scope = type(scope) == "string" and scope or nil,
						cwd = cwd,
						expires = "never",
					}
				end
			end
			return nil, "the rule doesn't match the approved command"
		end
		if amendment.tool ~= call.name then
			return nil, "the rule names another tool"
		end
		if not D.unconfined(call.name) then
			return nil, "only unconfined tools are remembered by name"
		end
		return { tool = call.name, decision = "allow" }
	end
end
