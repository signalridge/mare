---@meta _
-- The `pkg` service contract. Part of the built-in contracts (see contracts/schema.lua).
local S = ...
local object, string, boolean = S.object, S.string, S.boolean

local content_kind = {
	type = "string",
	enum = { "skills", "extensions", "prompts", "themes", "types" },
	description = "Optional content kind (`skills | extensions | prompts | themes | types`) for `dirs`; omitted returns package roots.",
}

local string_list = { type = "array", items = string }

local package_manifest = object({
	name = string,
	description = string,
	version = string,
	requires = string,
	dependencies = string_list,
	skills = string_list,
	extensions = string_list,
	prompts = string_list,
	themes = string_list,
	category = string,
	conflicts = string_list,
	extras = string_list,
}, { "dependencies", "skills", "extensions", "prompts", "themes", "conflicts", "extras" })

local package_status = object({
	name = string,
	display = string,
	url = string,
	dir = string,
	["local"] = boolean,
	installed = boolean,
	disabled = boolean,
	commit = string,
	locked = string,
	dirty = boolean,
	problem = string,
	constraint = string,
	branch = string,
	manifest = package_manifest,
}, { "name", "display", "url", "dir", "local", "installed", "disabled", "dirty" })

local package_dir = object({ name = string, dir = string }, { "name", "dir" })

local reload_result = object({
	added = string_list,
	removed = string_list,
	replaced = string_list,
	reloaded = string_list,
	notices = string_list,
}, { "added", "removed", "replaced", "reloaded", "notices" })

local action_params = object({
	name = { type = "string", description = "Optional package name; omitted operates on all eligible packages." },
	reload = { type = "boolean", description = "When true and the package operation succeeds, run a full host reload." },
})

local action_result = object({ log = string_list, reload = reload_result }, { "log" })

return {
	["pkg"] = {
		doc = "Declared git packages, resource directories, upgrade news, and optional extras.",
		events = {
			["completed"] = {
				doc = "Package manager action finished.",
				mode = "emit",
				expose = "lua",
				data = object({
					action = string,
					name = string,
					status = { type = "string", enum = { "completed", "failed" } },
				}, { "action", "status" }),
			},
			["extra"] = {
				doc = "An optional package extra was enabled or disabled.",
				mode = "emit",
				expose = "lua",
				data = object({ name = string, enabled = boolean }, { "name", "enabled" }),
			},
		},
		errors = {
			failed = {
				doc = "The package operation did not succeed; `data.log` carries any output lines recorded before failure.",
				data = object({ log = string_list }, { "log" }),
			},
		},
		methods = {
			list = {
				doc = "Declared/installed packages, parsed `mare-pkg.toml` manifests, and resource directories.",
				expose = "both",
				access = "peer",
				params = object({ kind = content_kind }),
				order = { "kind" },
				result = object({
					packages = { type = "array", items = package_status },
					dirs = { type = "array", items = package_dir },
				}, { "packages", "dirs" }),
			},
			install = {
				doc = "Install missing declared git packages (`sync`); raises `pkg.failed` on error.",
				expose = "both",
				access = "primary",
				params = action_params,
				order = { "name", "..." },
				result = action_result,
				errors = { "failed" },
			},
			update = {
				doc = "Update declared git packages to their newest allowed revision (`upgrade`); raises `pkg.failed` on error.",
				expose = "both",
				access = "primary",
				params = action_params,
				order = { "name", "..." },
				result = action_result,
				errors = { "failed" },
			},
			remove = {
				doc = "Remove disabled or undeclared package checkouts (`clean`); raises `pkg.failed` on error.",
				expose = "both",
				access = "primary",
				params = action_params,
				order = { "name", "..." },
				result = action_result,
				errors = { "failed" },
			},
			news = {
				doc = "Show NEWS.md sections for mare / enabled extras whose version changed since last seen.",
			},
			choose_extras = {
				doc = "Offer the optional extras, install selected packages, and return the outcome; nil when the offer is not due.",
				optional = true,
			},
		},
	},
}
