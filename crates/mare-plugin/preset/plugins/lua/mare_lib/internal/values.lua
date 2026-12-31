-- mare_lib.internal.values: internal part of mare_lib, not public API; require("mare_lib") instead.
-- Values: deep copy and equality, history find/replace, tool policy info/binding and argv template
-- expansion. Called once per mare_lib load with its table `M`; installs these fields there.
return function(M)
	--- Policy-relevant subset of a tool definition (or call info), copied deeply for command declarations.
	function M.tool_policy_info(src)
		src = src or {}
		return {
			side_effect = src.side_effect,
			idempotent = src.idempotent,
			unconfined = src.unconfined,
			permission_request = src.permission_request == true,
			command_tool = src.command_tool == true,
			command = type(src.command) == "table" and M.copy_deep(src.command) or nil,
			access = type(src.access) == "table" and M.copy_deep(src.access) or nil,
			access_state = src.access_state,
			access_version = src.access_version,
			tool_version = src.tool_version,
		}
	end

	--- Canonical binding of a policy-facing call to its execution declaration. This is data,
	--- never an approval token: the caller retains its own authoritative expected binding.
	function M.policy_binding(call, info)
		return mare.crypto.sha256(mare.json.encode_strict({
			id = call.id,
			name = call.name,
			cwd = call.cwd,
			arguments = call.arguments,
			snapshot = call.snapshot,
			approval_key = call.approval_key,
			access = call.access,
			info = M.tool_policy_info(info),
		}))
	end

	--- Expand a `command.argv` placeholder template with `args` and optional `defaults`.
	--- Used both at execution time (`tools/command_tools.lua`) and by permission rules (`permissions/rules.lua`).
	function M.expand_argv_template(tpl, defaults, args)
		if type(tpl) ~= "table" or type(tpl[1]) ~= "string" or tpl[1] == "" or tpl[1]:find("{", 1, true) then
			return nil, "command template executable must be a literal string"
		end
		args = type(args) == "table" and args or {}
		defaults = type(defaults) == "table" and defaults or nil
		local argv = { tpl[1] }
		for i = 2, #tpl do
			local item = tpl[i]
			if type(item) ~= "string" then
				return nil, "command template item must be a string"
			end
			local only = string.match(item, "^{([%w_]+)}$")
			if only then
				local v = args[only]
				if v == nil and defaults then
					v = defaults[only]
				end
				if v ~= nil then
					local vt = type(v)
					if vt ~= "string" and vt ~= "number" and vt ~= "boolean" then
						return nil, "command template argument is not analyzable"
					end
					argv[#argv + 1] = tostring(v)
				end
			else
				local bad = false
				local replaced = string.gsub(item, "{([%w_]+)}", function(k)
					local v = args[k]
					if v == nil and defaults then
						v = defaults[k]
					end
					if v ~= nil then
						local vt = type(v)
						if vt ~= "string" and vt ~= "number" and vt ~= "boolean" then
							bad = true
							return ""
						end
					end
					return v ~= nil and tostring(v) or ""
				end)
				if bad then
					return nil, "command template argument is not analyzable"
				end
				argv[#argv + 1] = replaced
			end
		end
		return argv
	end

	--- Recursive copy of a table (non-tables are returned as they are).
	---@generic T
	---@param t T
	---@return T
	function M.copy_deep(t)
		if type(t) ~= "table" then
			return t
		end
		local o = mare and mare.json and mare.json.is_array and mare.json.is_array(t) and mare.json.array() or {}
		for k, v in pairs(t) do
			o[k] = M.copy_deep(v)
		end
		if mare and mare.json and mare.json.is_array and mare.json.is_array(t) then
			return mare.json.array(o)
		end
		return o
	end

	--- Compare persisted state values recursively without changing table identity semantics.
	function M.same_state(a, b)
		if type(a) ~= type(b) then
			return false
		end
		if type(a) ~= "table" then
			return a == b
		end
		for k, v in pairs(a) do
			if not M.same_state(v, b[k]) then
				return false
			end
		end
		for k in pairs(b) do
			if a[k] == nil then
				return false
			end
		end
		return true
	end

	--- Compare JSON-shaped values without expanding an entire history on the Lua stack.
	function M.equal_values(left, right)
		if left == right then
			return true
		end
		if type(left) ~= "table" or type(right) ~= "table" then
			return false
		end
		local is_array = mare.json.is_array
		local stack, n = { left, right }, 2
		local seen, steps = nil, 0
		while n > 0 do
			local b, a = stack[n], stack[n - 1]
			stack[n], stack[n - 1] = nil, nil
			n = n - 2
			if a ~= b then
				if type(a) ~= "table" or type(b) ~= "table" or is_array(a) ~= is_array(b) then
					return false
				end
				steps = steps + 1
				local skip = false
				if seen then
					local sa = seen[a]
					if sa and sa[b] then
						skip = true
					else
						if not sa then
							sa = {}
							seen[a] = sa
						end
						sa[b] = true
					end
				elseif steps > 64 then
					seen = { [a] = { [b] = true } }
				end
				if not skip then
					local count_a = 0
					for k, v in pairs(a) do
						local bv = b[k]
						if bv == nil then
							return false
						end
						count_a = count_a + 1
						if v ~= bv then
							if type(v) ~= "table" or type(bv) ~= "table" then
								return false
							end
							n = n + 2
							stack[n - 1], stack[n] = v, bv
						end
					end
					local count_b = 0
					for _ in pairs(b) do
						count_b = count_b + 1
						if count_b > count_a then
							return false
						end
					end
					if count_b ~= count_a then
						return false
					end
				end
			end
		end
		return true
	end

	--- Compare message arrays regardless of whether their outer table has a JSON array marker.
	function M.equal_messages(left, right)
		if #left ~= #right then
			return false
		end
		for i = 1, #left do
			if not M.equal_values(left[i], right[i]) then
				return false
			end
		end
		return true
	end

	--- Find exactly one contiguous occurrence of history in messages, in linear comparisons.
	function M.find_history(messages, history)
		local n = #history
		if n == 0 or #messages < n then
			return nil
		end
		local equal_values = M.equal_values
		local prefix, j = { 0 }, 0
		for i = 2, n do
			local eq = equal_values(history[i], history[j + 1])
			while j > 0 and not eq do
				j = prefix[j]
				eq = equal_values(history[i], history[j + 1])
			end
			if eq then
				j = j + 1
			end
			prefix[i] = j
		end
		local found
		j = 0
		for i = 1, #messages do
			local eq = equal_values(messages[i], history[j + 1])
			while j > 0 and not eq do
				j = prefix[j]
				eq = equal_values(messages[i], history[j + 1])
			end
			if eq then
				j = j + 1
			end
			if j == n then
				if found then
					return nil
				end
				found = i - n + 1
				j = prefix[j]
			end
		end
		return found
	end

	function M.replace_history(messages, start, count, replacement)
		local out = mare.json.array()
		for i = 1, start - 1 do
			out[#out + 1] = messages[i]
		end
		for _, message in ipairs(replacement) do
			out[#out + 1] = message
		end
		for i = start + count, #messages do
			out[#out + 1] = messages[i]
		end
		return out
	end
end
