-- compact.stages.validate: checks that a summary reply has substantive body content (not empty,
-- headings-only, acknowledgement-only or a bare meta lead-in); pure, used by compact.stages.summarize.

-- Acknowledgement-only replies that models sometimes emit instead of a summary.
local ACK_ONLY = {
	ack = true,
	acknowledged = true,
	ok = true,
	okay = true,
	done = true,
	understood = true,
	["got it"] = true,
	sure = true,
	yes = true,
	yep = true,
	yeah = true,
	noted = true,
	confirmed = true,
	ready = true,
	copy = true,
	["copy that"] = true,
	roger = true,
	["roger that"] = true,
	["will do"] = true,
	["sounds good"] = true,
	["all set"] = true,
	["no problem"] = true,
	thanks = true,
	["thank you"] = true,
	compacted = true,
	["summary complete"] = true,
	["compaction complete"] = true,
	["i understand"] = true,
	["i'll do that"] = true,
	["i will do that"] = true,
	good = true,
	fine = true,
	alright = true,
	["all right"] = true,
	right = true,
	great = true,
	perfect = true,
	cool = true,
	["n/a"] = true,
	none = true,
	["好的"] = true,
	["收到"] = true,
	["明白"] = true,
	["知道了"] = true,
	["了解"] = true,
	["完成"] = true,
	["没问题"] = true,
	["确认"] = true,
	["明白了"] = true,
	["知道了"] = true,
	["好"] = true,
	["行"] = true,
}

local META_STUB = {
	["summary follows"] = true,
	["the summary follows"] = true,
	["summary below"] = true,
	["summary to follow"] = true,
	["here is the summary"] = true,
	["here's the summary"] = true,
	["here is a summary"] = true,
	["here's a summary"] = true,
	["below is the summary"] = true,
	["the summary is below"] = true,
	["sure here is the summary"] = true,
	["certainly here is the summary"] = true,
	["i will summarize"] = true,
	["i'll summarize"] = true,
	["summarizing"] = true,
	["summary pending"] = true,
	["to be summarized"] = true,
	["nothing to summarize"] = true,
	["no summary"] = true,
	["以下是摘要"] = true,
	["以下为摘要"] = true,
	["摘要如下"] = true,
	["总结如下"] = true,
	["以下是总结"] = true,
}

local UNICODE_CLAUSE_SEPS = { "。", "，", "！", "？", "；", "：", "、", "…" }
local UNICODE_TRIM_PUNCT = {
	"“",
	"”",
	"‘",
	"’",
	"（",
	"）",
	"【",
	"】",
	"「",
	"」",
	"『",
	"』",
	"《",
	"》",
	"—",
	"–",
}

local function normalize_unicode_punct(s)
	for _, sep in ipairs(UNICODE_CLAUSE_SEPS) do
		s = s:gsub(sep, ",")
	end
	for _, p in ipairs(UNICODE_TRIM_PUNCT) do
		s = s:gsub(p, " ")
	end
	return s
end

local function normalize_ack_clause(s)
	s = normalize_unicode_punct(s)
	s = s:gsub("^[%s%p]+", ""):gsub("[%s%p]+$", "")
	s = s:gsub("[%s]+", " ")
	return s:lower()
end

local function strip_body_prefix(line)
	local s = line:match("^%s*(.-)%s*$")
	-- Strip markdown bullet/numbered list and task checkbox prefixes.
	s = s:gsub("^[-*+]%s+", "")
	s = s:gsub("^%d+[.)]%s+", "")
	s = s:gsub("^%[[xX%s]%]%s+", "")
	return s:match("^%s*(.-)%s*$")
end

local function is_ack_or_stub_clause(norm)
	if ACK_ONLY[norm] or META_STUB[norm] then
		return true
	end
	-- Strip optional qualifier adjectives while keeping the lead-in phrase so
	-- "Here is the structured summary" -> "here is the summary" and
	-- "Concise summary follows" -> "summary follows", without matching bare "summary".
	local stripped = norm
	for _, word in ipairs({
		"sure",
		"certainly",
		"updated",
		"structured",
		"concise",
		"context",
		"brief",
		"short",
		"requested",
		"conversation",
	}) do
		stripped = stripped:gsub("%f[%w]" .. word .. "%f[%W]", "")
	end
	stripped = stripped:gsub("[%s]+", " "):match("^%s*(.-)%s*$") or ""
	return META_STUB[stripped] == true
end

local function is_ack_only_line(line)
	local stripped = strip_body_prefix(line)
	if stripped == "" then
		return true
	end
	-- Literal template placeholders like "[Completed tasks/changes]" are not substantive.
	if stripped:match("^%[[^%]]+%]$") then
		return true
	end
	local norm = normalize_ack_clause(stripped)
	if norm == "" then
		return true
	end
	if is_ack_or_stub_clause(norm) then
		return true
	end
	-- Handle chained short acknowledgements/lead-ins like "OK, understood." or "好的，收到！"
	local ascii_split = normalize_unicode_punct(stripped)
	local clauses, matched = 0, 0
	for part in ascii_split:gmatch("[^,!.;:]+") do
		local c = normalize_ack_clause(part)
		if c ~= "" then
			clauses = clauses + 1
			if is_ack_or_stub_clause(c) then
				matched = matched + 1
			end
		end
	end
	return clauses > 0 and clauses == matched
end

--- Validate that a summary response contains substantive body content (not empty,
--- headings-only, acknowledgement-only, or bare meta lead-ins such as "ACK\nOK",
--- "## Goal\n好的。", or "## Goal\nSummary follows") against the selected summary prompt.
local function validate_summary(text, instruction)
	if type(text) ~= "string" or not text:find("%S") then
		return false, "summary came back empty"
	end
	local trimmed = text:match("^%s*(.-)%s*$")
	if not trimmed:find("[%w\128-\255]") then
		return false, "summary contained no substantive content"
	end
	local prompt_headings = {}
	local prompt_heading_count = 0
	if type(instruction) == "string" then
		for h in ("\n" .. instruction):gmatch("\n##+%s+([^\r\n]+)") do
			local key = h:match("^%s*(.-)%s*$"):lower()
			if key ~= "" and not prompt_headings[key] then
				prompt_headings[key] = true
				prompt_heading_count = prompt_heading_count + 1
			end
		end
	end
	local has_heading = false
	local matched_prompt_headings = 0
	local body_lines = {}
	for line in trimmed:gmatch("[^\r\n]+") do
		local heading_text = line:match("^%s*#+%s+(%S.-)%s*$")
		if heading_text or line:match("^%s*#+%s*$") then
			has_heading = true
			if heading_text and prompt_headings[heading_text:lower()] then
				matched_prompt_headings = matched_prompt_headings + 1
			end
		elseif line:find("[%w\128-\255]") then
			body_lines[#body_lines + 1] = line
		end
	end
	if #body_lines == 0 then
		return false,
			has_heading and "summary contained headings with no substantive body"
				or "summary contained no substantive content"
	end
	local substantive_lines = {}
	for _, line in ipairs(body_lines) do
		if not is_ack_only_line(line) then
			substantive_lines[#substantive_lines + 1] = line
		end
	end
	if #substantive_lines == 0 then
		return false, "summary was an acknowledgement instead of a substantive summary"
	end
	local expects_sections = prompt_heading_count > 0
	if expects_sections and (not has_heading or matched_prompt_headings > 0) and #substantive_lines == 1 then
		local single = strip_body_prefix(substantive_lines[1])
		local clean = normalize_ack_clause(single)
		local _, words = clean:gsub("%S+", "")
		local chars = utf8.len(clean) or #clean
		if words <= 1 and chars < 8 then
			return false, "summary was too short to satisfy the structured summary prompt"
		end
	end
	return true
end

return { validate_summary = validate_summary }
