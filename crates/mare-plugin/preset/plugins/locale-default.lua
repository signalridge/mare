-- Default interface language: picks the locale from the `locale` option or the environment, and ships
-- the built-in translations (zh-CN, ja). Everything goes through the public `mare.i18n`.
return {
	name = "locale-default",
	inject = { "bus" },
	apply = function(ctx)
		require("locale-default.catalogs")()
		require("locale-default.service")(ctx)
	end,
}
