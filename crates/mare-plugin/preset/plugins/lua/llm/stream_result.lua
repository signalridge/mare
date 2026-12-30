-- llm.stream_result: the assistant messages a stream attempt ends with (failed / aborted,
-- keeping the attempt's partial text) and its llm/usage events; part of the `llm` plugin
-- (plugins/llm.lua), loaded by llm/stream.lua. Per-call state comes in `st` (see llm/stream.lua).
return function(D)
	local ctx = D.ctx
	local R = {}

	local function err_text(err)
		return D.errors.summarize_error(err)
	end

	local ALLOWED_ERROR_DATA_SCALARS = {
		raw_code = true,
		raw_type = true,
		status = true,
		provider = true,
		request_id = true,
		source = true,
		image_unsupported = true,
		media_unsupported = true,
	}
	local function is_scalar(v)
		local tv = type(v)
		return tv == "string" or tv == "number" or tv == "boolean"
	end
	local VALID_ERROR_KINDS = {
		auth = true,
		quota = true,
		usage_limit = true,
		rate_limit = true,
		overloaded = true,
		server = true,
		transport = true,
		stream_closed = true,
		context_overflow = true,
		image_limit = true,
		payload_too_large = true,
		malformed_response = true,
		model_not_found = true,
		refusal = true,
		invalid = true,
		fatal = true,
		retry_delay_too_long = true,
		aborted = true,
		persist = true,
	}
	local function safe_error_kind(v)
		local canonical = D.errors.canonical_kind(v)
		return canonical and VALID_ERROR_KINDS[canonical] and canonical or nil
	end
	--- The text of `st.partial` (this attempt's streamed text blocks) as message content.
	local function partial_content(st)
		local out = mare.json.array()
		for _, b in ipairs(st.partial) do
			local text = b.buffer and b.buffer:snapshot() or b.text
			if text ~= "" then
				out[#out + 1] = { type = "text", text = text }
			end
		end
		return out
	end
	local function failed(st, res, kind, original_kind)
		local model, mare_code = st.model, st.mare_code
		local content = partial_content(st)
		local t = type(res) == "table" and res or nil
		local err_kind = safe_error_kind(kind) or safe_error_kind(t and t.kind) or "fatal"
		local err_code = mare_code(err_kind)
		local orig_kind = safe_error_kind(original_kind) or safe_error_kind(t and t.original_kind)
		local err_data = {}
		if t and type(t.data) == "table" then
			for k, v in pairs(t.data) do
				if k == "media_unsupported" then
					if v == "audio" or v == "video" then
						err_data[k] = v
					end
				elseif ALLOWED_ERROR_DATA_SCALARS[k] and is_scalar(v) then
					err_data[k] = v
				end
			end
		end
		err_data.kind = err_kind
		err_data.error_code = err_code
		if orig_kind ~= nil then
			err_data.original_error_kind = orig_kind
		end
		if t then
			if err_data.raw_code == nil and is_scalar(t.raw_code) then
				err_data.raw_code = t.raw_code
			elseif err_data.raw_code == nil then
				local vc = t.api_code ~= nil and t.api_code or t.code
				if vc ~= nil and is_scalar(vc) and not (type(vc) == "string" and vc:match("^llm%.")) then
					err_data.raw_code = tostring(vc)
				end
			end
			if err_data.raw_type == nil and is_scalar(t.raw_type) then
				err_data.raw_type = t.raw_type
			elseif err_data.raw_type == nil then
				local vt = t.api_type ~= nil and t.api_type or t.type
				if vt ~= nil and is_scalar(vt) then
					err_data.raw_type = tostring(vt)
				end
			end
			if err_data.status == nil and is_scalar(t.status) then
				err_data.status = t.status
			end
			if err_data.request_id == nil and is_scalar(t.request_id) then
				err_data.request_id = t.request_id
			end
			if err_data.source == nil and is_scalar(t.source) then
				err_data.source = t.source
			end
			if err_data.image_unsupported == nil and t.image_unsupported == true then
				err_data.image_unsupported = true
			end
			if
				err_data.media_unsupported == nil
				and (t.media_unsupported == "audio" or t.media_unsupported == "video")
			then
				err_data.media_unsupported = t.media_unsupported
			end
		end
		err_data.provider = model.provider
		return {
			role = "assistant",
			content = content,
			interrupted = #content > 0 or nil,
			stop_reason = "error",
			error = err_text(res),
			error_kind = err_kind,
			error_code = err_code,
			error_data = next(err_data) and err_data or nil,
			original_error_kind = orig_kind,
			usage = t and t.usage or nil,
			model_id = model.id,
			provider_id = model.provider,
		}
	end
	local function aborted(st)
		local model = st.model
		local content = partial_content(st)
		return {
			role = "assistant",
			content = content,
			interrupted = #content > 0 or nil,
			stop_reason = "aborted",
			model_id = model.id,
			provider_id = model.provider,
		}
	end
	--- `detached`: a conversation attempt whose usage no kept assistant message carries
	local function emit_usage(st, result, detached)
		local model, req = st.model, st.req
		if type(result) == "table" and type(result.usage) == "table" then
			if detached and not st.usage_meta then
				-- conversation requests belong to the session they run in, anchored at its leaf
				local session = D.follow.session()
				local info = session and session.info and session:info() or nil
				st.usage_meta = info and { owner = info.session_id, at = info.leaf_entry_id } or nil
			end
			local usage_meta = st.usage_meta
			ctx.bus:emit("llm/usage", {
				usage = result.usage,
				model_ref = model.ref,
				provider_id = model.provider,
				subscription = result.subscription,
				purpose = req.purpose or "other",
				request_id = req.request_id,
				session_id = usage_meta and usage_meta.owner or nil,
				leaf_entry_id = usage_meta and usage_meta.at or nil,
				detached = detached or nil,
			})
		end
	end

	R.err_text = err_text
	R.is_scalar = is_scalar
	R.safe_error_kind = safe_error_kind
	R.partial_content = partial_content
	R.failed = failed
	R.aborted = aborted
	R.emit_usage = emit_usage
	return R
end
