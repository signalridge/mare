---@meta _
-- The `locale` service contract. Part of the built-in contracts (see contracts/schema.lua).
local S = ...
local object, string, list_of, boolean = S.object, S.string, S.list_of, S.boolean
local snapshot = object({
	locale = string,
	preference = string,
	source = { type = "string", enum = { "option", "system", "default" } },
}, { "locale", "preference", "source" })
return {
	["locale"] = {
		doc = "The interface language: the installed languages and the active one. Never changes model-facing text.",
		errors = { unknown_locale = { doc = "no installed language has that code" } },
		methods = {
			get = {
				doc = "The active language `locale`, the `locale` option as `preference`, and where the language comes "
					.. 'from: the option, the system\'s locale variables, or neither ("default", English).',
				expose = "both",
				viewer_read = true,
				access = "peer",
				result = snapshot,
			},
			list = {
				doc = "Installed languages: English, then in the order they were added. `label` is the language's own "
					.. "name, `fallback` the language that fills its missing translations.",
				expose = "both",
				viewer_read = true,
				access = "peer",
				result = list_of(object({
					code = string,
					label = string,
					fallback = string,
					origin = string,
				}, { "code", "label", "origin" })),
			},
			select = {
				doc = 'Switch to an installed language, or to "auto" for the system language. save defaults to false '
					.. "(process only); a saved choice is used on the next start unless init.lua sets `locale`.",
				expose = "both",
				access = "peer",
				params = object({ locale = string, save = boolean }, { "locale" }),
				order = { "locale", "..." },
				result = snapshot,
				errors = { "unknown_locale" },
			},
			add_language = {
				doc = 'Add a language owned by the caller; `code` is a tag such as "ko" and its texts come from `mare.i18n.register`. `label` is the '
					.. "language's own name. `fallback` is an installed language, asked for the texts this one lacks. A "
					.. "code already installed, a fallback that is not installed and a fallback cycle fail without "
					.. "changing anything. A `locale` option waiting for this language takes effect at once.",
				params = object({
					code = string,
					label = string,
					fallback = string,
				}, { "code", "label", "fallback" }),
				order = { "..." },
				registration = true,
			},
		},
		events = {
			["changed"] = {
				doc = "The active interface language changed.",
				mode = "emit",
				expose = "both",
				delivery = "required",
				ignorable = false,
				scope = "host",
				retain = "last",
				data = object(
					{ locale = string, chain = { type = "array", items = string }, label = string },
					{ "locale", "chain", "label" }
				),
				example = { locale = "ja", chain = { "ja" }, label = "日本語" },
			},
		},
	},
}
