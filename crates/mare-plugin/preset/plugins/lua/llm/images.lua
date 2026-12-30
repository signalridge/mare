-- llm.images: provider-neutral image generation and editing through a provider's `images` hook.
-- part of the `llm` plugin (plugins/llm.lua), loaded lazily on first call.
return function(D)
	local providers, llm = D.providers, D.llm
	local readiness = require("llm.readiness")

	local function sanitize_message(msg)
		local s = type(msg) == "table" and tostring(msg.message or msg.error or "image generation failed")
			or tostring(msg)
		s = s:gsub("data:[^;,%s]+;base64,[A-Za-z0-9+/=%s_-]+", "[image omitted]")
		return mare.text.redact(s)
	end

	local function provider_ready(name, p)
		local pcfg = D.api_keys.provider_cfg(name) or {}
		local missing = readiness.missing_credentials(p, pcfg, function(n)
			return D.how_to_login(n)
		end)
		return missing == nil, missing
	end

	local function ready_image_providers()
		local out = {}
		for name, p in pairs(providers) do
			if type(p) == "table" and type(p.images) == "function" then
				if provider_ready(name, p) then
					out[#out + 1] = name
				end
			end
		end
		table.sort(out)
		return out
	end

	local function validate_edit_images(images)
		if type(images) ~= "table" or #images == 0 then
			return false, 'generate_image op "edit" requires a non-empty images array'
		end
		for i, img in ipairs(images) do
			if
				type(img) ~= "table"
				or type(img.data) ~= "string"
				or img.data == ""
				or type(img.mime) ~= "string"
				or img.mime == ""
			then
				return false, ("generate_image images[%d] must have non-empty string data and mime"):format(i)
			end
		end
		return true
	end

	--- Names of ready providers that declare `images`.
	function llm.image_providers(_, _)
		return ready_image_providers()
	end

	--- Generate or edit an image through a provider's `images` method.
	--- Returns `{ images, model, provider }` or `nil, err, kind`.
	function llm.generate_image(self, caller, opts)
		if type(opts) ~= "table" then
			return nil, "generate_image options must be a table", "invalid"
		end
		if opts.op ~= "generate" and opts.op ~= "edit" then
			return nil, 'generate_image op must be "generate" or "edit"', "invalid"
		end
		if type(opts.prompt) ~= "string" or opts.prompt == "" then
			return nil, "generate_image requires a non-empty prompt", "invalid"
		end
		if opts.op == "edit" then
			local ok_imgs, img_err = validate_edit_images(opts.images)
			if not ok_imgs then
				return nil, img_err, "invalid"
			end
		elseif opts.images ~= nil and (type(opts.images) ~= "table" or #opts.images > 0) then
			return nil, 'generate_image op "generate" does not accept input images; use op "edit"', "invalid"
		end
		if opts.cancel and opts.cancel:is_cancelled() then
			return nil, "cancelled", "cancelled"
		end

		local pname
		if opts.provider ~= nil then
			if type(opts.provider) ~= "string" or opts.provider == "" then
				return nil, "generate_image provider must be a non-empty string", "invalid"
			end
			local p = providers[opts.provider]
			if not p then
				return nil, ("unknown provider: %s"):format(opts.provider), "images_unsupported"
			end
			if type(p.images) ~= "function" then
				return nil,
					("provider %s does not support image generation"):format(opts.provider),
					"images_unsupported"
			end
			local ready, missing = provider_ready(opts.provider, p)
			if not ready then
				return nil, missing, "auth"
			end
			pname = opts.provider
		else
			local cur = self:current(caller)
			local cur_name = cur and cur.provider or nil
			local cur_p = cur_name and providers[cur_name] or nil
			if cur_p and type(cur_p.images) == "function" and provider_ready(cur_name, cur_p) then
				pname = cur_name
			else
				local list = ready_image_providers()
				if list[1] then
					pname = list[1]
				elseif cur_p and type(cur_p.images) == "function" then
					local _, missing = provider_ready(cur_name, cur_p)
					return nil, missing, "auth"
				else
					return nil, "no configured provider supports image generation", "images_unsupported"
				end
			end
		end

		local accessor = self:provider(caller, pname)
		if not accessor or type(accessor.images) ~= "function" then
			return nil, ("provider %s does not support image generation"):format(pname), "images_unsupported"
		end
		local call_req = {
			op = opts.op,
			prompt = opts.prompt,
			images = opts.images,
			background = opts.background,
			size = opts.size,
			quality = opts.quality,
			model = opts.model,
			cancel = opts.cancel,
			purpose = opts.purpose or "image",
		}
		local ok, res, err, kind = pcall(accessor.images, call_req)
		if not ok then
			if opts.cancel and opts.cancel:is_cancelled() then
				return nil, "cancelled", "cancelled"
			end
			return nil, sanitize_message(res), "server"
		end
		if not res then
			if opts.cancel and opts.cancel:is_cancelled() then
				return nil, "cancelled", "cancelled"
			end
			return nil, sanitize_message(err or "image generation failed"), kind or "server"
		end
		if type(res) ~= "table" or type(res.images) ~= "table" or #res.images == 0 then
			return nil, "provider returned no images", "malformed_response"
		end
		return {
			images = res.images,
			model = res.model,
			provider = pname,
		}
	end
end
