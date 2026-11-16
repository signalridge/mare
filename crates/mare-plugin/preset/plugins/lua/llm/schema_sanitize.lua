-- Provider-dialect JSON Schema sanitizer for tool declarations and structured output_schema.
-- Behaviorally aligned with official provider validators, magpie gateway schema normalizers,
-- and Vercel AI SDK schema sanitizers; returns a fresh copy when modified without mutating inputs.
local M = {}

local function is_null(v)
	return v == nil or (mare and mare.json and v == mare.json.null)
end

local function contains_ci(haystack, needle)
	if type(haystack) ~= "string" then
		return false
	end
	return haystack:lower():find(needle, 1, true) ~= nil
end

local function host_of(url)
	if type(url) ~= "string" then
		return ""
	end
	local h = url:match("^https?://([^/:?#]+)") or ""
	return h:lower()
end

--- Detect target provider schema dialects from provider id, endpoint base URL, and model id.
function M.detect_dialect(provider_id, base_url, model_id, opts)
	opts = opts or {}
	local host = host_of(base_url)
	local p = type(provider_id) == "string" and provider_id:lower() or ""
	local m = type(model_id) == "string" and model_id:lower() or ""

	return {
		deepseek = p:find("deepseek", 1, true) ~= nil
			or host:find("deepseek", 1, true) ~= nil
			or m:find("deepseek", 1, true) ~= nil,
		kimi = p:find("kimi", 1, true) ~= nil
			or p:find("moonshot", 1, true) ~= nil
			or host:find("kimi", 1, true) ~= nil
			or host:find("moonshot", 1, true) ~= nil
			or m:find("kimi", 1, true) ~= nil
			or m:find("moonshot", 1, true) ~= nil,
		grok = p:find("xai", 1, true) ~= nil or p:find("grok", 1, true) ~= nil or host == "api.x.ai" or host:find(
			"%.x%.ai$"
		) ~= nil or m:find("grok", 1, true) ~= nil,
		openrouter_xgrammar = p:find("openrouter", 1, true) ~= nil
			or p:find("cline", 1, true) ~= nil
			or p:find("kilo", 1, true) ~= nil
			or host:find("openrouter.ai", 1, true) ~= nil
			or host:find("api.cline.bot", 1, true) ~= nil
			or host:find("kilocode", 1, true) ~= nil,
		google_vertex = p == "google"
			or host:find("googleapis.com", 1, true) ~= nil
			or m:find("gemini", 1, true) ~= nil,
		anthropic = p == "anthropic" or host:find("anthropic.com", 1, true) ~= nil or opts.route == "anthropic",
		openai_strict = opts.strict == true,
		output_schema = opts.output_schema == true,
	}
end

--- DeepSeek rejects ECMAScript `\0` escapes in regex patterns; replace unescaped `\0`
--- (not preceded by an odd backslash run and not followed by an ASCII digit) with `\u0000`.
function M.unicode_null_escape(pattern)
	if type(pattern) ~= "string" or not pattern:find("\\0", 1, true) then
		return pattern
	end
	local out, i, n = {}, 1, #pattern
	while i <= n do
		local b = pattern:byte(i)
		if b == 92 then -- '\'
			local run_start = i
			while i <= n and pattern:byte(i) == 92 do
				i = i + 1
			end
			local run_len = i - run_start
			if run_len % 2 == 1 and i <= n and pattern:byte(i) == 48 then -- '0'
				local next_b = i + 1 <= n and pattern:byte(i + 1) or nil
				if not next_b or next_b < 48 or next_b > 57 then
					if run_len > 1 then
						out[#out + 1] = pattern:sub(run_start, run_start + run_len - 2)
					end
					out[#out + 1] = "\\u0000"
					i = i + 1
				else
					out[#out + 1] = pattern:sub(run_start, i - 1)
				end
			else
				out[#out + 1] = pattern:sub(run_start, i - 1)
			end
		else
			out[#out + 1] = string.char(b)
			i = i + 1
		end
	end
	return table.concat(out)
end

--- xAI/Grok uses Rust's `regex` crate, which rejects unescaped `[` and set operators
--- (`&&`, `--`, `~~`) inside character classes `[...]`.
function M.ecma_class_for_rust(pattern)
	if type(pattern) ~= "string" then
		return pattern
	end
	local out, i, n = {}, 1, #pattern
	local in_class = false
	local class_start = 0
	while i <= n do
		local ch = pattern:sub(i, i)
		if ch == "\\" then
			local nxt = i + 1 <= n and pattern:sub(i + 1, i + 1) or ""
			out[#out + 1] = "\\" .. nxt
			i = i + 2
		elseif not in_class then
			out[#out + 1] = ch
			if ch == "[" then
				in_class = true
				class_start = i
				if i + 1 <= n and pattern:sub(i + 1, i + 1) == "^" then
					out[#out + 1] = "^"
					i = i + 2
				else
					i = i + 1
				end
			else
				i = i + 1
			end
		else
			local is_leading_close = (
				ch == "]"
				and (
					i == class_start + 1
					or (i == class_start + 2 and pattern:sub(class_start + 1, class_start + 1) == "^")
				)
			)
			if ch == "]" and not is_leading_close then
				out[#out + 1] = "]"
				in_class = false
				i = i + 1
			elseif ch == "[" then
				out[#out + 1] = "\\["
				i = i + 1
			elseif (ch == "&" or ch == "-" or ch == "~") and i + 1 <= n and pattern:sub(i + 1, i + 1) == ch then
				out[#out + 1] = ch .. "\\" .. ch
				i = i + 2
			else
				out[#out + 1] = ch
				i = i + 1
			end
		end
	end
	return table.concat(out)
end

local function value_json_type(v)
	local tv = type(v)
	if tv == "string" then
		return "string"
	elseif tv == "boolean" then
		return "boolean"
	elseif tv == "number" then
		return (v % 1 == 0) and "integer" or "number"
	elseif tv == "table" then
		return #v > 0 and "array" or "object"
	elseif is_null(v) then
		return "null"
	end
	return nil
end

local function infer_enum_type(values)
	if type(values) ~= "table" or #values == 0 then
		return nil
	end
	local seen_non_null, saw_null = nil, false
	local saw_integer, saw_float = false, false
	for _, v in ipairs(values) do
		local t = value_json_type(v)
		if t == nil then
			return nil
		elseif t == "null" then
			saw_null = true
		else
			if t == "integer" then
				saw_integer = true
				t = "number"
			elseif t == "number" then
				saw_float = true
			end
			if seen_non_null == nil then
				seen_non_null = t
			elseif seen_non_null ~= t then
				return nil
			end
		end
	end
	if seen_non_null == "number" then
		seen_non_null = saw_float and "number" or (saw_integer and "integer" or "number")
	end
	if not seen_non_null then
		return saw_null and "null" or nil
	end
	if saw_null then
		return { seen_non_null, "null" }
	end
	return seen_non_null
end

local function is_array_table(t)
	if type(t) ~= "table" then
		return false
	end
	local n = #t
	if n == 0 then
		return false
	end
	for k in pairs(t) do
		if type(k) ~= "number" or k < 1 or k > n or k % 1 ~= 0 then
			return false
		end
	end
	return true
end

local function infer_branch_common_type(branches)
	if type(branches) ~= "table" or #branches == 0 then
		return nil
	end
	local common = nil
	for _, b in ipairs(branches) do
		if type(b) == "table" and b.type ~= nil and b.type ~= "null" then
			local bt = type(b.type) == "table" and b.type[1] or b.type
			if common == nil then
				common = bt
			elseif common ~= bt then
				return nil
			end
		end
	end
	return common
end

local function infer_vertex_type(s)
	if s.properties ~= nil or s.required ~= nil or s.additionalProperties ~= nil then
		return "object"
	end
	if s.items ~= nil or s.prefixItems ~= nil or s.minItems ~= nil or s.maxItems ~= nil then
		return "array"
	end
	if s.enum ~= nil then
		return infer_enum_type(s.enum) or "string"
	end
	if s.const ~= nil then
		return value_json_type(s.const) or "string"
	end
	if s.pattern ~= nil or s.format ~= nil or s.minLength ~= nil or s.maxLength ~= nil then
		return "string"
	end
	if
		s.minimum ~= nil
		or s.maximum ~= nil
		or s.exclusiveMinimum ~= nil
		or s.exclusiveMaximum ~= nil
		or s.multipleOf ~= nil
	then
		return "number"
	end
	local common = infer_branch_common_type(s.anyOf)
		or infer_branch_common_type(s.oneOf)
		or infer_branch_common_type(s.allOf)
	if common then
		return common
	end
	if s["$ref"] ~= nil then
		return nil
	end
	return "string"
end

local function shallow_copy(t)
	local out = {}
	for k, v in pairs(t) do
		out[k] = v
	end
	return out
end

local ANTHROPIC_NUM_CONSTRAINTS = {
	{ "minimum", "minimum" },
	{ "maximum", "maximum" },
	{ "exclusiveMinimum", "exclusive minimum" },
	{ "exclusiveMaximum", "exclusive maximum" },
	{ "multipleOf", "multiple of" },
}

local ANTHROPIC_STR_CONSTRAINTS = {
	{ "minLength", "min length" },
	{ "maxLength", "max length" },
	{ "pattern", "pattern" },
	{ "format", "format" },
}

local ANTHROPIC_SUPPORTED_FORMATS = {
	["date-time"] = true,
	time = true,
	date = true,
	duration = true,
	email = true,
	["idn-email"] = true,
	hostname = true,
	["idn-hostname"] = true,
	ipv4 = true,
	ipv6 = true,
	uuid = true,
	uri = true,
}

local function append_constraint_notes(s, notes)
	if #notes == 0 then
		return
	end
	local suffix = table.concat(notes, "; ") .. "."
	if type(s.description) == "string" and s.description ~= "" then
		s.description = s.description .. "\n" .. suffix
	else
		s.description = suffix
	end
end

local sanitize_node

local function sanitize_schema_map(map, d)
	if type(map) ~= "table" then
		return map
	end
	local out = {}
	for k, v in pairs(map) do
		out[k] = type(v) == "table" and sanitize_node(v, d) or v
	end
	return out
end

local function sanitize_schema_list(list, d)
	if type(list) ~= "table" then
		return list
	end
	local out = {}
	for i, v in ipairs(list) do
		out[i] = type(v) == "table" and sanitize_node(v, d) or v
	end
	return out
end

sanitize_node = function(node, d)
	if type(node) ~= "table" then
		return node
	end
	local s = shallow_copy(node)

	-- 1. Recurse into schema-valued children only (never into default/const/enum/examples).
	if type(s.properties) == "table" then
		s.properties = sanitize_schema_map(s.properties, d)
	end
	if type(s.patternProperties) == "table" then
		s.patternProperties = sanitize_schema_map(s.patternProperties, d)
	end
	if type(s["$defs"]) == "table" then
		s["$defs"] = sanitize_schema_map(s["$defs"], d)
	end
	if type(s.definitions) == "table" then
		s.definitions = sanitize_schema_map(s.definitions, d)
	end
	if type(s.items) == "table" then
		s.items = is_array_table(s.items) and sanitize_schema_list(s.items, d) or sanitize_node(s.items, d)
	end
	if type(s.prefixItems) == "table" then
		s.prefixItems = sanitize_schema_list(s.prefixItems, d)
	end
	if type(s.additionalProperties) == "table" then
		s.additionalProperties = sanitize_node(s.additionalProperties, d)
	end
	if type(s.allOf) == "table" then
		s.allOf = sanitize_schema_list(s.allOf, d)
	end
	if type(s.anyOf) == "table" then
		s.anyOf = sanitize_schema_list(s.anyOf, d)
	end
	if type(s.oneOf) == "table" then
		s.oneOf = sanitize_schema_list(s.oneOf, d)
	end
	for _, key in ipairs({ "not", "if", "then", "else", "propertyNames", "contains" }) do
		if type(s[key]) == "table" then
			s[key] = sanitize_node(s[key], d)
		end
	end

	-- 2. Apply dialect-specific schema normalizations on this node.
	if d.openrouter_xgrammar and s.oneOf ~= nil and s.anyOf == nil then
		s.anyOf = s.oneOf
		s.oneOf = nil
	end

	if type(s.pattern) == "string" then
		if d.deepseek then
			s.pattern = M.unicode_null_escape(s.pattern)
		end
		if d.grok then
			s.pattern = M.ecma_class_for_rust(s.pattern)
		end
	end

	if d.kimi and s.type == nil then
		if s.enum ~= nil then
			local inferred = infer_enum_type(s.enum)
			if inferred ~= nil then
				s.type = inferred
			end
		elseif s.const ~= nil then
			local inferred = value_json_type(s.const)
			if inferred ~= nil then
				s.type = inferred
			end
		end
	end

	if d.google_vertex then
		if s.type == nil then
			local inferred = infer_vertex_type(s)
			if inferred ~= nil then
				s.type = inferred
			end
		end
		if s.const ~= nil then
			if s.enum == nil then
				s.enum = { s.const }
			end
			s.const = nil
		end
	end

	if d.anthropic and d.output_schema then
		local notes = {}
		if s.type == "number" or s.type == "integer" then
			for _, spec in ipairs(ANTHROPIC_NUM_CONSTRAINTS) do
				local k, label = spec[1], spec[2]
				if s[k] ~= nil then
					notes[#notes + 1] = label .. ": " .. tostring(s[k])
					s[k] = nil
				end
			end
		elseif s.type == "string" then
			for _, spec in ipairs(ANTHROPIC_STR_CONSTRAINTS) do
				local k, label = spec[1], spec[2]
				if s[k] ~= nil and (k ~= "format" or not ANTHROPIC_SUPPORTED_FORMATS[s[k]]) then
					notes[#notes + 1] = label .. ": " .. tostring(s[k])
					s[k] = nil
				end
			end
		elseif s.type == "object" and s.additionalProperties == nil then
			s.additionalProperties = false
		end
		append_constraint_notes(s, notes)
	end

	if d.openai_strict and d.output_schema then
		if s.propertyNames ~= nil then
			s.propertyNames = nil
		end
		if s.type == "object" and s.additionalProperties == nil then
			s.additionalProperties = false
		end
	end

	return s
end

--- Sanitize one JSON schema for the given dialect (or provider/base_url/model descriptor).
--- Returns a fresh sanitized table without mutating `schema`.
function M.sanitize(schema, dialect_or_provider, base_url, model_id, opts)
	if type(schema) ~= "table" then
		return schema
	end
	local d = type(dialect_or_provider) == "table" and dialect_or_provider
		or M.detect_dialect(dialect_or_provider, base_url, model_id, opts)
	local out = sanitize_node(schema, d)
	if mare and mare.json and mare.json.copy_metadata then
		mare.json.copy_metadata(schema, out)
	end
	return out
end

return M
