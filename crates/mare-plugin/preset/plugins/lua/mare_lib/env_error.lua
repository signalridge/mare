-- mare_lib.env_error: single formatter for ENV_* transport and binding errors across
-- tools, environments, and shell-mode, with distinct wording for model vs user readers.
local function unwrap_model_offline(id, err)
	if type(err) ~= "string" then
		return err
	end
	local inner =
		err:match("^Could not reach " .. id:gsub("(%W)", "%%%1") .. ": (.*)%. The call did not run%. Tell the user")
	if inner then
		return inner
	end
	return err
end

--- Format an ENV_* error code for either `"model"` (default) or `"user"`.
---@param id string
---@param err any
---@param code? string
---@param opts? { audience?: "model"|"user", bin?: string }
---@return string
return function(id, err, code, opts)
	local audience = (type(opts) == "table" and opts.audience == "user") and "user" or "model"
	local bin = type(opts) == "table" and opts.bin or nil
	if code == "ENV_NOT_DECLARED" then
		if audience == "user" then
			return ("Environment %s is no longer configured. Restore it in your config or start a new session."):format(
				id
			)
		end
		return ("This session is bound to %s, which is no longer configured. Tell the user."):format(id)
	elseif code == "ENV_CHANGED" then
		if audience == "user" then
			return ("%s's configuration changed. Run the command again."):format(id)
		end
		return ("%s's configuration changed after this call was approved. Call the tool again."):format(id)
	elseif code == "ENV_EXECUTOR_MISSING" then
		local detail = tostring(err or "executor missing")
		if audience == "user" then
			if bin then
				return ("mare could not be started on %s at %s (%s). Install mare on %s or set `bin` in its declaration."):format(
					id,
					bin,
					detail,
					id
				)
			end
			return ("mare could not be started on %s (%s). Check the environment's command declaration."):format(
				id,
				detail
			)
		end
		if bin then
			return ("mare could not be started on %s at %s."):format(id, bin)
		end
		return ("mare could not be started on %s (%s)."):format(id, detail)
	elseif code == "ENV_LOST" then
		if audience == "user" then
			return ("The connection to %s dropped while this command was running, so it may or may not have taken effect. Check its result on %s before running it again."):format(
				id,
				id
			)
		end
		return ("The connection to %s dropped while this call was running, so it may or may not have taken effect. Check its result on %s before repeating it."):format(
			id,
			id
		)
	elseif code == "ENV_UNSUPPORTED" then
		return tostring(err or ("Not supported on " .. id))
	end
	if audience == "user" then
		local detail = unwrap_model_offline(id, err)
		return ("Could not reach %s: %s. The command did not run."):format(id, tostring(detail or "connection failed"))
	end
	return ("Could not reach %s: %s. The call did not run. Tell the user; don't try it on another machine."):format(
		id,
		tostring(err or "connection failed")
	)
end
