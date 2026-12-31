-- locale-default.service: the `locale` service: the installed languages, and the active one from
-- the `locale` option.
local match = require("locale-default.match")
local mare_lib = require("mare_lib")

local function getenv(name)
	return mare.env(name)
end

local function os_languages()
	return mare.env.languages()
end

--- Provides the service; returns what the /language picker needs besides it.
return function(ctx)
	-- labels are the languages' own names
	local languages = {
		{ code = "en", label = "English", origin = "builtin" },
		{ code = "zh-CN", label = "简体中文", fallback = "en", origin = "builtin" },
		{ code = "ja", label = "日本語", fallback = "en", origin = "builtin" },
	}
	-- the language shown while the picker is open, in place of the option's
	local preview
	local service = {}

	local function current()
		return match.resolve(preview or mare.o.locale, getenv, languages, os_languages)
	end

	local function apply()
		local language = current()
		local previous = mare.i18n.locale()
		local chain = match.chain(language, languages)
		mare.i18n.use(chain)
		if language.code ~= previous then
			ctx.bus:emit("locale/changed", {
				locale = language.code,
				chain = mare.json.array(chain),
				label = language.label,
			})
		end
	end

	function service.get()
		local language, source = current()
		return { locale = language.code, preference = mare.o.locale, source = source }
	end

	function service.list()
		local out = {}
		for i, language in ipairs(languages) do
			out[i] = mare_lib.copy_plain(language)
		end
		return { data = mare.json.array(out) }
	end

	function service.select(_, _, code, opts)
		if code ~= "auto" then
			local language = match.by_code(code, languages)
			if not language then
				mare_lib.fail("locale.unknown_locale", "unknown language: " .. code)
			end
			code = language.code
		end
		if opts and opts.save then
			local set_fn = (coroutine.isyieldable() and mare.state.set_async) or mare.state.set
			set_fn("locale", code ~= "auto" and code or nil)
		end
		preview = nil
		mare.o.locale = code
		apply()
		return service.get()
	end

	function service.add_language(_, caller, def)
		if match.by_code(def.code, languages) then
			mare_lib.fail("invalid_arguments", ("language %s is already installed"):format(def.code))
		end
		-- every language falls back to English in the end; a removed one can leave a gap
		local fallback = def.fallback
		while fallback:lower() ~= "en" do
			if fallback:lower() == def.code:lower() then
				mare_lib.fail("invalid_arguments", ("language %s: fallback cycle"):format(def.code))
			end
			local language = match.by_code(fallback, languages)
			if not language then
				mare_lib.fail(
					"invalid_arguments",
					("language %s: the fallback %s is not installed"):format(def.code, fallback)
				)
			end
			fallback = language.fallback
		end
		local language = {
			code = def.code,
			label = def.label,
			fallback = def.fallback,
			origin = mare_lib.caller_name(caller) or "config",
		}
		return caller:effect(function()
			languages[#languages + 1] = language
			apply()
			return function()
				table.remove(languages, table.find(languages, language))
				apply()
			end
		end, "language " .. language.code)
	end

	-- undone after the service, whose language packs leave with it
	ctx:effect(function()
		return function()
			mare.i18n.use({})
		end
	end, "active locale")
	mare_lib.service(ctx, "locale", service)
	-- now, not on app/ready: the trust prompt is drawn before that
	apply()
	ctx:on("option/changed", function(ev)
		if ev.name == "locale" then
			apply()
		end
	end)

	return {
		--- Show `code` ("auto" or an installed language) without touching the option; nil ends it.
		preview = function(code)
			preview = code
			apply()
		end,
		--- The language "auto" stands for.
		system = function()
			return (match.resolve("auto", getenv, languages, os_languages))
		end,
	}
end
