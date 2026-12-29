-- locale-default.catalogs: the built-in translations, one file per language and namespace, each
-- loaded when its language becomes active. scripts/check_i18n.py keeps them complete.
return function()
	mare.i18n.register("core", "zh-CN", function()
		return require("locale-default.zh_CN.core")
	end)
	mare.i18n.register("core", "ja", function()
		return require("locale-default.ja.core")
	end)
	mare.i18n.register("notify", "zh-CN", function()
		return require("locale-default.zh_CN.notify")
	end)
	mare.i18n.register("notify", "ja", function()
		return require("locale-default.ja.notify")
	end)
end
