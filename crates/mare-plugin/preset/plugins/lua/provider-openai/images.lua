-- provider-openai.images: OpenAI Images API (/images/generations, /images/edits) for both
-- API-key and ChatGPT (Codex OAuth) logins; part of the `provider-openai` plugin.
local DEFAULT_MODEL = "gpt-image-2"
local DEFAULT_QUALITY = "auto"
local DEFAULT_SIZE = "auto"
-- Matches Codex ext/image-generation/src/tool.rs (32 MiB decoded image cap).
local MAX_IMAGE_BYTES = 32 * 1024 * 1024
local MAX_IMAGE_B64_BYTES = math.ceil(MAX_IMAGE_BYTES / 3) * 4
-- Bounds the full JSON response body (image base64 + envelope + usage metadata).
local MAX_RESPONSE_BYTES = 48 * 1024 * 1024
local IMAGES_TIMEOUT_MS = 180000

local OUTPUT_MIMES = {
	png = "image/png",
	jpeg = "image/jpeg",
	jpg = "image/jpeg",
	webp = "image/webp",
	gif = "image/gif",
}

local function valid_cost(v)
	return type(v) == "number" and v == v and v >= 0 and v < math.huge
end

local function escape_pattern(s)
	return (s:gsub("([%^%$%(%)%%%.%[%]%*%+%-%?])", "%%%1"))
end

local function sanitize_error(msg, secrets)
	local s = tostring(msg or "image request failed")
	for _, secret in ipairs(secrets or {}) do
		if type(secret) == "string" and #secret >= 4 then
			s = s:gsub(escape_pattern(secret), "[REDACTED]")
		end
	end
	s = s:gsub("data:[^;,%s]+;base64,[A-Za-z0-9+/=%s_-]+", "[image omitted]")
	return mare.text.redact(s)
end

local function parse_usage(u, is_chatgpt)
	if is_chatgpt then
		if type(u) ~= "table" then
			return nil, true
		end
		local cached = u.input_tokens_details and u.input_tokens_details.cached_tokens or 0
		local written = u.input_tokens_details and u.input_tokens_details.cache_write_tokens or 0
		return {
			input = math.max(0, (u.input_tokens or 0) - cached - written),
			output = u.output_tokens or 0,
			cache_read = cached,
			cache_write = written,
			reasoning = (u.output_tokens_details and tonumber(u.output_tokens_details.reasoning_tokens))
				or tonumber(u.reasoning_tokens),
		},
			true
	end
	-- API-key image calls never fall back to chat-model token rates: mark cost_unknown unless the
	-- provider explicitly reports a valid USD cost.
	if type(u) ~= "table" then
		return { cost_unknown = true }, nil
	end
	local cached = u.input_tokens_details and u.input_tokens_details.cached_tokens or 0
	local written = u.input_tokens_details and u.input_tokens_details.cache_write_tokens or 0
	local out = {
		input = math.max(0, (u.input_tokens or 0) - cached - written),
		output = u.output_tokens or 0,
		cache_read = cached,
		cache_write = written,
		reasoning = (u.output_tokens_details and tonumber(u.output_tokens_details.reasoning_tokens))
			or tonumber(u.reasoning_tokens),
	}
	if valid_cost(u.cost) then
		out.cost = u.cost
	else
		out.cost_unknown = true
	end
	return out, nil
end

local function build_body(req)
	local model = (type(req.model) == "string" and req.model ~= "") and req.model or DEFAULT_MODEL
	local body = {
		model = model,
		prompt = req.prompt,
		quality = req.quality or DEFAULT_QUALITY,
		size = req.size or DEFAULT_SIZE,
	}
	if req.background ~= nil then
		body.background = req.background
	end
	if req.op == "edit" then
		local refs = {}
		for i, img in ipairs(req.images or {}) do
			refs[i] = { image_url = ("data:%s;base64,%s"):format(img.mime, img.data) }
		end
		body.images = refs
	end
	return body, model
end

local function set_auth_header(headers, value)
	for existing in pairs(headers) do
		if type(existing) == "string" and string.lower(existing) == "authorization" then
			headers[existing] = nil
		end
	end
	if value then
		headers["authorization"] = value
	end
end

local function bearer_secret(headers)
	for k, v in pairs(headers or {}) do
		if type(k) == "string" and string.lower(k) == "authorization" and type(v) == "string" then
			local tok = v:match("^[Bb]earer%s+(.+)$")
			return tok or v
		end
	end
	return nil
end

return function(D, H)
	local ctx, cfg, M = D.ctx, D.cfg, D.M
	local llm, oauth, api_key, fresh_oauth = D.auth.llm, D.auth.oauth, D.auth.api_key, D.auth.fresh_oauth
	local auth_mode, merge_cfg_headers, ensure_codex_models = H.auth_mode, H.merge_cfg_headers, H.ensure_codex_models

	local function is_cancelled(req)
		return req.cancel ~= nil and req.cancel:is_cancelled()
	end

	local function resolve_request(req, mode, override_oauth)
		local path = req.op == "edit" and "edits" or "generations"
		local pc = llm:provider_config("openai") or {}
		local http_opts = {
			proxy = pc.proxy,
			connect_timeout_ms = pc.connect_timeout_ms,
		}
		if mode == "chatgpt" then
			local codex_models = ensure_codex_models()
			local base, berr = codex_models.valid_base(cfg.codex_base_url)
			if not base then
				return nil, berr, "invalid"
			end
			local a = override_oauth
			if not a then
				local ok_auth, res_a = pcall(fresh_oauth, false, req.cancel, http_opts)
				if not ok_auth then
					if is_cancelled(req) then
						return nil, "cancelled", "cancelled"
					end
					local msg = type(res_a) == "table" and res_a.message or tostring(res_a)
					local kind = type(res_a) == "table" and res_a.kind or "auth"
					return nil, sanitize_error(msg), kind
				end
				a = res_a
			end
			if is_cancelled(req) then
				return nil, "cancelled", "cancelled"
			end
			if not a or type(a.access) ~= "string" or a.access == "" then
				return nil, "OpenAI is not configured: run /login openai or set OPENAI_API_KEY", "auth"
			end
			local headers = {
				["chatgpt-account-id"] = a.account_id or "",
				["originator"] = cfg.originator,
				["accept"] = "application/json",
			}
			local auto_auth = "Bearer " .. a.access
			headers["authorization"] = auto_auth
			for k, v in pairs(cfg.headers or {}) do
				if v ~= nil and string.lower(tostring(k)) == "authorization" then
					set_auth_header(headers, nil)
				end
				headers[k] = v
			end
			return {
				url = base .. "/codex/images/" .. path,
				headers = headers,
				codex = true,
				access = a.access,
				proxy = pc.proxy,
				connect_timeout_ms = pc.connect_timeout_ms,
			}
		end
		if mode == "api_key" then
			local key = api_key()
			if not key or key == "" then
				return nil, "OpenAI is not configured: run /login openai or set OPENAI_API_KEY", "auth"
			end
			local base = llm:base_url("openai", cfg.base_url or "https://api.openai.com/v1"):gsub("/+$", "")
			local headers = merge_cfg_headers({ ["accept"] = "application/json" })
			if not bearer_secret(headers) then
				headers["authorization"] = "Bearer " .. key
			end
			return {
				url = base .. "/images/" .. path,
				headers = headers,
				codex = false,
				access = key,
				proxy = pc.proxy,
				connect_timeout_ms = pc.connect_timeout_ms,
			}
		end
		return nil, "OpenAI is not configured: run /login openai or set OPENAI_API_KEY", "auth"
	end

	local function build_http_error(resp, secrets)
		local err = llm:http_error("OpenAI images", resp, {
			provider = "openai",
			codes = M.ERRORS.provider_codes,
			image_limit = M.ERRORS.image_limit,
			map = M.ERRORS.provider_map,
		})
		local msg = type(err) == "table" and (err.message or err.raw_message) or tostring(err)
		local kind = type(err) == "table" and err.kind or "server"
		return nil, sanitize_error(msg, secrets), kind
	end

	local function parse_response(text, model, is_chatgpt, secrets)
		local ok_j, j = pcall(mare.json.decode, text)
		if not ok_j or type(j) ~= "table" or type(j.data) ~= "table" or #j.data == 0 then
			return nil, sanitize_error("OpenAI images returned no image data", secrets), "malformed_response"
		end
		local fmt = type(j.output_format) == "string" and string.lower(j.output_format) or nil
		local mime = (fmt and OUTPUT_MIMES[fmt]) or "image/png"
		local images = {}
		for i, item in ipairs(j.data) do
			if type(item) ~= "table" or type(item.b64_json) ~= "string" or item.b64_json == "" then
				return nil, ("OpenAI images response item %d is missing b64_json"):format(i), "malformed_response"
			end
			if #item.b64_json > MAX_IMAGE_B64_BYTES then
				return nil,
					("OpenAI images returned an image exceeding %d bytes"):format(MAX_IMAGE_BYTES),
					"payload_too_large"
			end
			images[#images + 1] = { data = item.b64_json, mime = mime }
		end
		local usage, subscription = parse_usage(j.usage, is_chatgpt)
		return {
			images = images,
			model = model,
			usage = usage,
			subscription = subscription,
		}
	end

	---@param req { op: "generate"|"edit", prompt: string, images?: {data: string, mime: string}[], background?: string, size?: string, quality?: string, model?: string, cancel?: mare.Token }
	local function images(req)
		if is_cancelled(req) then
			return nil, "cancelled", "cancelled"
		end
		local mode = auth_mode()
		local body, model = build_body(req)
		local ep, err_msg, err_kind = resolve_request(req, mode)
		if not ep then
			return nil, err_msg, err_kind
		end
		local secrets = { ep.access }
		local ok, resp
		local used_access = ep.access
		-- Image generation/edits are not idempotent: never retry transport errors, 5xx, 429, or
		-- cancelled calls. The only retry is a single ChatGPT 401 refresh when a newer token is
		-- obtained, because HTTP 401 failed authentication before any generation could start.
		for attempt = 1, 2 do
			if is_cancelled(req) then
				return nil, "cancelled", "cancelled"
			end
			local wire = {
				provider = "openai",
				url = ep.url,
				headers = table.copy(ep.headers),
				model = model,
				images = true,
				proxy = ep.proxy,
				connect_timeout_ms = ep.connect_timeout_ms,
			}
			-- Omit `body` from `provider/request` so edit base64 payloads never enter the event bus.
			wire = ctx.bus:waterfall("provider/request", wire) or wire
			local wire_tok = bearer_secret(wire.headers)
			if wire_tok then
				secrets[#secrets + 1] = wire_tok
			end
			ok, resp = pcall(mare.http.request, {
				method = "POST",
				url = wire.url,
				headers = wire.headers,
				json = body,
				cancel = req.cancel,
				proxy = wire.proxy or ep.proxy,
				connect_timeout_ms = wire.connect_timeout_ms or ep.connect_timeout_ms,
				timeout_ms = IMAGES_TIMEOUT_MS,
				header_timeout_ms = IMAGES_TIMEOUT_MS,
				redirect = "same-origin",
			})
			if not ok then
				break
			end
			if resp.status == 401 and attempt == 1 and ep.codex and not is_cancelled(req) then
				local disk = oauth()
				local next_oauth
				if disk and type(disk.access) == "string" and disk.access ~= "" and disk.access ~= used_access then
					next_oauth = disk
				else
					local ok_r, refreshed = pcall(fresh_oauth, true, req.cancel, {
						proxy = ep.proxy,
						connect_timeout_ms = ep.connect_timeout_ms,
					})
					if ok_r and type(refreshed) == "table" and refreshed.access and refreshed.access ~= used_access then
						next_oauth = refreshed
					end
				end
				if next_oauth and not is_cancelled(req) then
					pcall(resp.close, resp)
					local next_ep = resolve_request(req, mode, next_oauth)
					if next_ep then
						ep = next_ep
						used_access = next_oauth.access
						secrets[#secrets + 1] = used_access
					else
						return nil, "OpenAI authentication refresh failed", "auth"
					end
				else
					break
				end
			else
				break
			end
		end
		if not ok then
			if is_cancelled(req) then
				return nil, "cancelled", "cancelled"
			end
			local e = sanitize_error(resp, secrets)
			local denied = e:find("not allowed", 1, true) or e:find("denied", 1, true)
			return nil, e, denied and "policy" or "transport"
		end
		if is_cancelled(req) then
			pcall(resp.close, resp)
			return nil, "cancelled", "cancelled"
		end
		if not resp.ok then
			return build_http_error(resp, secrets)
		end
		local text, truncated
		do
			local _close <close> = require("mare_lib").guard(function()
				pcall(resp.close, resp)
			end)
			local tok
			tok, text, truncated = pcall(resp.text, resp, { max_bytes = MAX_RESPONSE_BYTES })
			if not tok then
				if is_cancelled(req) then
					return nil, "cancelled", "cancelled"
				end
				return nil, sanitize_error(text, secrets), "transport"
			end
		end
		if truncated then
			return nil,
				("OpenAI images response exceeded maximum size (%d bytes)"):format(MAX_RESPONSE_BYTES),
				"payload_too_large"
		end
		if is_cancelled(req) then
			return nil, "cancelled", "cancelled"
		end
		return parse_response(text, model, ep.codex, secrets)
	end

	return images
end
