-- Default interface language: the `locale` service picks the language from the `locale` option or the
-- environment, /language changes it, and the built-in translations (zh-CN, ja) ship here.
-- Translations go through the public `mare.i18n`; language packs add theirs the same way.
return {
	name = "locale-default",
	provide = { "locale" },
	inject = { "bus" },
	apply = function(ctx)
		require("locale-default.catalogs")()
		local picker = require("locale-default.service")(ctx)
		ctx:inject({ "commands" }, function(sub)
			sub.commands:register("language", {
				description = "Pick the interface language (auto / en / zh-CN / ja / installed languages)",
				args = "[auto|<code>]",
				auto_execute = true,
				run = function(args)
					return require("locale-default.command")(ctx, picker.preview, picker.system, args)
				end,
			})
		end)
	end,
}
