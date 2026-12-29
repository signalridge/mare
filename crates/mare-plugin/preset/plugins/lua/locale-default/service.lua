-- locale-default.service: the installed languages, and the active one from the `locale` option.
local match = require("locale-default.match")

return function(ctx)
	-- labels are the languages' own names
	local languages = {
		{ code = "en", label = "English" },
		{ code = "zh-CN", label = "简体中文", fallback = "en" },
		{ code = "ja", label = "日本語", fallback = "en" },
	}

	local function resolve()
		local language = match.resolve(mare.o.locale, function(name)
			return mare.env(name)
		end, languages)
		local previous = mare.i18n.locale()
		local chain = match.chain(language, languages)
		mare.i18n.use(chain)
		if language.code ~= previous then
			ctx.bus:emit("locale/changed", { locale = language.code, chain = chain, label = language.label })
		end
	end

	ctx:effect(function()
		return function()
			mare.i18n.use({})
		end
	end, "active locale")
	-- now, not on app/ready: the trust prompt is drawn before that
	resolve()
	ctx:on("option/changed", function(ev)
		if ev.name == "locale" then
			resolve()
		end
	end)
end
