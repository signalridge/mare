-- mare_lib.internal.errors: internal part of mare_lib, not public API; require("mare_lib") instead.
-- Errors: `fail`, structured and cleaned error messages, and tool argument validation. Called once
-- per mare_lib load with its table `M`; installs these fields there.
return function(M)
	function M.fail(code, message, data)
		error(mare.error(code, message, data), 0)
	end

	--- Normalize an error string or table into `{ code, message, data? }` for wire events and results.
	function M.structured_error(err, code, data)
		if err == nil then
			return nil
		end
		if type(err) == "table" and type(err.code) == "string" and type(err.message) == "string" then
			local cleaned = M.clean_error(err.message)
			local out = { code = err.code, message = cleaned ~= "" and cleaned or err.message }
			if err.data ~= nil then
				out.data = err.data
			end
			return out
		end
		local msg = M.clean_error(err)
		if msg == "" then
			return nil
		end
		local out = {
			code = (type(code) == "string" and code ~= "" and code) or "error",
			message = msg,
		}
		if data ~= nil then
			out.data = data
		end
		return out
	end

	--- Extract the human-readable message from a structured `{ code, message }` error or plain string.
	function M.error_message(err)
		if err == nil then
			return nil
		end
		if type(err) == "table" and type(err.message) == "string" then
			return err.message
		end
		return tostring(err)
	end

	local function strip_error_prefix(s)
		return s:match("^runtime error:%s*(.*)$")
			or s:match('^%[string "[^\r\n]-"%]:%d+:%s*(.*)$')
			or s:match("^%[C%]:%s*(.*)$")
			or s:match("^%a:[^:\r\n]*%.lua:%d+:%s*(.*)$")
			or s:match("^[^:\r\n]*%.lua:%d+:%s*(.*)$")
			or s:match("^=[^:\r\n]+:%d+:%s*(.*)$")
			or s:match("^@[^:\r\n]+:%d+:%s*(.*)$")
			or s:match("^core/[^:\r\n]+:%d+:%s*(.*)$")
			or s:match("^preset/[^:\r\n]+:%d+:%s*(.*)$")
			or s:match("^builtin/[^:\r\n]+:%d+:%s*(.*)$")
			or s:match("^kernel/[^:\r\n]+:%d+:%s*(.*)$")
			or s:match("^forward_callable:%d+:%s*(.*)$")
			or s:match("^callback:%d+:%s*(.*)$")
			or s:match("^rpc%-invoke:%d+:%s*(.*)$")
			or s:match("^release:%d+:%s*(.*)$")
			or s:match("^sandbox:%d*:%s*(.*)$")
			or s:match("^[^:\r\n]+:%d+:%s*(runtime error:.*)$")
			or s:match('^[^:\r\n]+:%d+:%s*(%[string ".*)$')
			or s:match("^[^:\r\n]+:%d+:%s*(%a:[^:\r\n]*%.lua:%d+:.*)$")
			or s:match("^[^:\r\n]+:%d+:%s*([^:\r\n]*%.lua:%d+:.*)$")
			or s:match("^[^:\r\n]+:%d+:%s*(core/[^:\r\n]+:%d+:.*)$")
			or s:match("^[^:\r\n]+:%d+:%s*(preset/[^:\r\n]+:%d+:.*)$")
			or s:match("^[^:\r\n]+:%d+:%s*(builtin/[^:\r\n]+:%d+:.*)$")
			or s:match("^[^:\r\n]+:%d+:%s*(kernel/[^:\r\n]+:%d+:.*)$")
	end

	local function clean_error_text(s)
		s = string.match(s, "^(.-)%s*stack traceback:") or s
		while true do
			local next_s = strip_error_prefix(s)
			if not next_s then
				break
			end
			s = next_s
		end
		local head, tail = s:match("^(.- failed:%s*)(.+)$")
		if head and tail then
			local cleaned_tail = clean_error_text(tail)
			s = cleaned_tail ~= "" and (head .. cleaned_tail) or head
		end
		return (string.gsub(s, "%s+$", ""))
	end

	--- Strip mlua `runtime error:` prefixes, trailing `stack traceback:`, and Lua `file:line:`
	--- prefixes from an error value for model/UI display while preserving genuine host/port
	--- messages and coded `mare.Error` (`code: message`) prefixes.
	function M.clean_error(err)
		if err == nil then
			return ""
		end
		if type(err) == "table" and type(err.message) == "string" then
			local mt = getmetatable(err)
			local has_tostring = type(mt) == "table" and type(mt.__tostring) == "function"
			if has_tostring and type(err.code) == "string" and err.code ~= "" then
				local cleaned_msg = clean_error_text(err.message)
				if cleaned_msg ~= "" then
					return err.code .. ": " .. cleaned_msg
				end
				return err.code
			end
			return clean_error_text(has_tostring and tostring(err) or err.message)
		end
		local s = M.error_message(err)
		if s == nil then
			s = tostring(err)
		end
		return clean_error_text(s)
	end

	--- Validate an optional integer argument (>= 1); returns an error tool result table or nil.
	function M.validate_positive_int(tool, field, val)
		if val == nil then
			return nil
		end
		if type(val) ~= "number" or math.tointeger(val) == nil or val < 1 then
			return { content = ("%s: %s must be a positive integer (>= 1)"):format(tool, field), is_error = true }
		end
		return nil
	end
end
