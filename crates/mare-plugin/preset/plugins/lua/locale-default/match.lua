-- locale-default.match: language tags to installed languages. Pure: the environment comes in as a
-- getter and the languages as a list of `{ code, label, fallback }` in registration order.
local M = {}

-- a tag, or a locale name such as `zh_CN.UTF-8@pinyin`, in lower case with `-`; nil for "no preference"
local function normalize(value)
	local tag = value:gsub("[.@].*$", ""):gsub("_", "-"):lower()
	if tag == "" or tag == "c" or tag == "posix" then
		return nil
	end
	return tag
end

local function primary(tag)
	local language = tag:match("^[^-]*")
	-- `in` is the old code of Indonesian, still used by some locale names
	return language == "in" and "id" or language
end

-- Traditional Chinese, by script or by region
local function is_hant(tag)
	local subtags = "-" .. tag .. "-"
	if primary(tag) ~= "zh" or subtags:find("-hans-", 1, true) then
		return false
	end
	for _, subtag in ipairs({ "hant", "tw", "hk", "mo" }) do
		if subtags:find("-" .. subtag .. "-", 1, true) then
			return true
		end
	end
	return false
end

local function find(languages, predicate)
	for _, language in ipairs(languages) do
		if predicate(language.code:lower()) then
			return language
		end
	end
end

--- The language with this code, whatever its case.
function M.by_code(code, languages)
	return find(languages, function(installed)
		return installed == code:lower()
	end)
end

--- The language for `value`: the exact tag, then Traditional Chinese for its regions, then the same
--- primary subtag. nil when `value` says nothing or no installed language fits.
function M.match(value, languages)
	local tag = normalize(value)
	if not tag then
		return nil
	end
	return M.by_code(tag, languages)
		or is_hant(tag) and M.by_code("zh-hant", languages)
		or find(languages, function(code)
			return primary(code) == primary(tag)
		end)
end

--- The system's language setting: the first non-empty variable decides, even when it is `C`.
function M.system(getenv)
	for _, name in ipairs({ "LC_ALL", "LC_MESSAGES", "LANG" }) do
		local value = getenv(name)
		if value and value ~= "" then
			return value
		end
	end
	return ""
end

--- The language to use, and what chose it: "option", "system" or "default" (English, because neither
--- says anything). A preference no installed language fits counts as "auto", so it is adopted when
--- resolved again after its language is installed. `languages` always holds English.
--- When LC_ALL, LC_MESSAGES and LANG are all empty, `os_languages()` (if given) supplies the
--- ordered OS UI languages to try.
function M.resolve(preference, getenv, languages, os_languages)
	local language = preference ~= "auto" and M.match(preference, languages)
	if language then
		return language, "option"
	end
	local env_value = M.system(getenv)
	if env_value ~= "" then
		language = M.match(env_value, languages)
		if language then
			return language, "system"
		end
	elseif os_languages then
		for _, tag in ipairs(os_languages()) do
			language = M.match(tag, languages)
			if language then
				return language, "system"
			end
		end
	end
	return M.by_code("en", languages), "default"
end

--- What `mare.i18n.use` takes: the language and its fallbacks, without English.
function M.chain(language, languages)
	local chain = {}
	while language and language.code ~= "en" do
		chain[#chain + 1] = language.code
		language = M.by_code(language.fallback, languages)
	end
	return chain
end

return M
