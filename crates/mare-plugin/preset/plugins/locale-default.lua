-- Default interface language: picks the locale from the `locale` option or the environment, through
-- the public `mare.i18n`.
return {
	name = "locale-default",
	inject = { "bus" },
	apply = function(ctx)
		require("locale-default.service")(ctx)
	end,
}
