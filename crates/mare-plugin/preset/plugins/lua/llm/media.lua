-- llm.media: provider-neutral audio/video capability checks, placeholders, and spill hydration;
-- part of the `llm` plugin (plugins/llm.lua).
local M = {}

local MEDIA_KINDS = { audio = true, video = true }
local MAX_MEDIA_BYTES = 8 * 1024 * 1024
local MAX_SPILL_PAGES = 16
local SPILL_PREFIX = "spill:v1:"

M.MEDIA_KINDS = MEDIA_KINDS
M.MAX_MEDIA_BYTES = MAX_MEDIA_BYTES

function M.is_media_block(b)
	return type(b) == "table" and MEDIA_KINDS[b.type] == true
end

--- Occurrence key for budget drops and refusal records: `spill_id` when present so a new
--- `read` of the same file gets a fresh occurrence, falling back to `sha256` otherwise.
function M.block_key(b)
	if type(b) ~= "table" then
		return nil
	end
	if type(b.spill_id) == "string" and b.spill_id ~= "" then
		return b.spill_id
	end
	if type(b.sha256) == "string" and b.sha256 ~= "" then
		return b.sha256
	end
	return nil
end

function M.format_size(bytes)
	local n = tonumber(bytes) or 0
	if n >= 1024 * 1024 then
		return ("%.1f MiB"):format(n / (1024 * 1024))
	elseif n >= 1024 then
		return ("%.1f KiB"):format(n / 1024)
	end
	return ("%d B"):format(math.floor(math.max(0, n)))
end

function M.wire_bytes(b)
	if type(b) ~= "table" then
		return 0
	end
	if type(b.size) == "number" and b.size >= 0 then
		return 4 * math.ceil(b.size / 3)
	end
	if type(b.data) == "string" then
		return #b.data
	end
	return 0
end

--- Strict check: unknown/absent/empty `model.input` means no audio/video support.
function M.model_accepts_kind(model, kind)
	if type(model) ~= "table" or not MEDIA_KINDS[kind] then
		return false
	end
	local inp = type(model.input) == "table" and model.input or nil
	if not inp or #inp == 0 then
		return false
	end
	for _, v in ipairs(inp) do
		if v == kind then
			return true
		end
	end
	return false
end

--- Strict check: a wire must explicitly declare `media.<kind> = true`.
function M.wire_accepts_kind(wire_media, kind)
	return MEDIA_KINDS[kind] == true and type(wire_media) == "table" and wire_media[kind] == true
end

local function model_label(model)
	if type(model) ~= "table" then
		return "unknown model"
	end
	return model.ref or ((model.provider or "?") .. "/" .. (model.id or "?"))
end

function M.placeholder(b, reason)
	local kind = (type(b) == "table" and MEDIA_KINDS[b.type]) and b.type or "media"
	local label = type(b) == "table" and (b.path or b.name) or nil
	local meta = {}
	if type(b) == "table" and type(b.mime) == "string" and b.mime ~= "" then
		meta[#meta + 1] = b.mime
	end
	if type(b) == "table" and type(b.size) == "number" and b.size >= 0 then
		meta[#meta + 1] = M.format_size(b.size)
	end
	local head = kind
	if type(label) == "string" and label ~= "" then
		head = head .. " " .. label
	end
	if #meta > 0 then
		head = head .. " (" .. table.concat(meta, ", ") .. ")"
	end
	return { type = "text", text = ("[%s omitted: %s]"):format(head, reason) }
end

local function omit_reason_text(val, b)
	if val == "budget" or val == true then
		if type(b) == "table" and type(b.path) == "string" and b.path ~= "" then
			return "to keep the request within the media size limit; read the file again if you still need it"
		end
		return "to keep the request within the media size limit"
	elseif val == "refused" then
		return "the provider refused it"
	elseif type(val) == "string" and val ~= "" then
		return val
	end
	return "from this request"
end

local function is_sha256_hex(s)
	return type(s) == "string" and #s == 64 and s:match("^%x+$") ~= nil
end

local function read_spill_bytes(spill_id, opts)
	local session_id = opts and opts.session_id
	if type(session_id) ~= "string" or session_id == "" then
		return nil
	end
	local is_service_id = spill_id:sub(1, #SPILL_PREFIX) == SPILL_PREFIX
	local spill_svc = opts and opts.spill
	local raw_spill = mare.spill and mare.spill.read_bytes
	if is_service_id then
		if not spill_svc or type(spill_svc.read_bytes) ~= "function" then
			return nil
		end
	elseif type(raw_spill) ~= "function" then
		return nil
	end
	local chunks = {}
	local total = 0
	local cursor = 0
	local expected_size = nil
	for _ = 1, MAX_SPILL_PAGES do
		local ok, page
		if is_service_id then
			ok, page = pcall(spill_svc.read_bytes, spill_svc, session_id, spill_id, {
				offset = cursor,
				limit = MAX_MEDIA_BYTES,
			})
		else
			ok, page = pcall(raw_spill, spill_id, {
				cursor = cursor,
				limit = MAX_MEDIA_BYTES,
				session_id = session_id,
			})
		end
		if not ok or type(page) ~= "table" or type(page.bytes) ~= "string" then
			return nil
		end
		if expected_size == nil and type(page.size) == "number" then
			if page.size < 0 or page.size > MAX_MEDIA_BYTES then
				return nil
			end
			expected_size = page.size
		end
		local n = #page.bytes
		total = total + n
		if total > MAX_MEDIA_BYTES then
			return nil
		end
		chunks[#chunks + 1] = page.bytes
		local next_pos = is_service_id and page.next_offset or (page.more and page.next_byte or nil)
		if next_pos == nil then
			local bytes = #chunks == 1 and chunks[1] or table.concat(chunks)
			if expected_size ~= nil and #bytes ~= expected_size then
				return nil
			end
			return bytes
		end
		if type(next_pos) ~= "number" or next_pos <= cursor then
			return nil
		end
		cursor = next_pos
	end
	return nil
end

--- Convert one audio/video block for an outgoing request: returns either a hydrated copy
--- (with `data`) or a text placeholder. Never mutates the caller's block.
function M.hydrate_block(b, model, opts)
	local kind = b.type
	if not MEDIA_KINDS[kind] then
		return b
	end
	opts = opts or {}
	if opts.purpose ~= "agent" then
		return M.placeholder(b, "media is only sent on agent turns")
	end
	local omit = opts.media_omit
	if type(omit) == "table" then
		local key = M.block_key(b)
		if key and omit[key] then
			return M.placeholder(b, omit_reason_text(omit[key], b))
		end
	end
	if not M.model_accepts_kind(model, kind) then
		return M.placeholder(b, ("the model (%s) does not take %s input"):format(model_label(model), kind))
	end
	if not M.wire_accepts_kind(opts.wire_media, kind) then
		return M.placeholder(b, ("the provider wire does not support %s input"):format(kind))
	end
	if type(b.data) == "string" and b.data ~= "" then
		return b
	end
	if type(b.spill_id) ~= "string" or b.spill_id == "" or not is_sha256_hex(b.sha256) then
		return M.placeholder(b, "the stored copy is no longer available")
	end
	if b.size ~= nil and (type(b.size) ~= "number" or b.size < 0 or b.size > MAX_MEDIA_BYTES) then
		return M.placeholder(b, ("the stored copy exceeds the %s limit"):format(M.format_size(MAX_MEDIA_BYTES)))
	end
	local bytes = read_spill_bytes(b.spill_id, opts)
	if not bytes then
		return M.placeholder(b, "the stored copy is no longer available")
	end
	if b.size ~= nil and #bytes ~= b.size then
		return M.placeholder(b, "the stored copy is no longer available")
	end
	if mare.crypto.sha256(bytes) ~= b.sha256:lower() then
		return M.placeholder(b, "the stored copy is no longer available")
	end
	local copy = {}
	for k, v in pairs(b) do
		copy[k] = v
	end
	copy.data = mare.crypto.base64_encode(bytes)
	return copy
end

--- Service method `ctx.llm:accepts(kind, ref_or_opts?) -> boolean, string|nil`.
function M.accepts(D, caller, kind, ref_or_opts)
	if kind ~= "image" and not MEDIA_KINDS[kind] then
		return false, ("unknown media kind %q"):format(tostring(kind))
	end
	local model
	if type(ref_or_opts) == "table" then
		if type(ref_or_opts.model) == "table" then
			model = ref_or_opts.model
		elseif type(ref_or_opts.ref) == "string" and ref_or_opts.ref ~= "" then
			model = D.llm:resolve(caller, ref_or_opts.ref)
			if not model then
				return false, ("unknown model: %s"):format(ref_or_opts.ref)
			end
		end
	elseif type(ref_or_opts) == "string" and ref_or_opts ~= "" then
		model = D.llm:resolve(caller, ref_or_opts)
		if not model then
			return false, ("unknown model: %s"):format(ref_or_opts)
		end
	end
	if not model then
		model = D.llm:current(caller)
	end
	if not model then
		return false, "no active model selected"
	end
	if kind == "image" then
		if D.lib.model_images(model) == true then
			return true
		end
		return false, ("model %s does not declare image input"):format(model_label(model))
	end
	if not M.model_accepts_kind(model, kind) then
		return false, ("model %s does not accept %s input"):format(model_label(model), kind)
	end
	local _, _, wire_route, route_error, _, resolved = D.routes.route_of(model)
	if route_error then
		return false, route_error
	end
	local wire_media = D.routes.wire_media_of(model)
	if not M.wire_accepts_kind(wire_media, kind) then
		local p = D.providers and D.providers[model.provider]
		local raw_wire = (resolved and resolved.describe and resolved.describe.media)
			or (D.routes.raw_wire_media_of and D.routes.raw_wire_media_of(model))
		if M.wire_accepts_kind(raw_wire, kind) then
			return false, ("provider %s does not declare media.%s"):format(tostring(model.provider or "unknown"), kind)
		end
		local wire_name = (resolved and resolved.config and resolved.config.wire)
			or (p and p.wire)
			or wire_route
			or "provider"
		return false, ("the %s wire does not support %s input"):format(tostring(wire_name), kind)
	end
	return true
end

return M
