-- Default interface language: the `locale` service picks the language from the `locale` option or the
-- environment, and the built-in translations (zh-CN, ja) ship here.
-- Translations go through the public `mare.i18n`; language packs add theirs the same way.
return {
	name = "locale-default",
	provide = { "locale" },
	inject = { "bus" },
	apply = function(ctx)
		require("locale-default.catalogs")()
		require("locale-default.service")(ctx)
	end,
}
